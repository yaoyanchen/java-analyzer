//! `jsp-probe`：在真实 JSP 上验证「切分 + 空白对齐骨架 + include 闭包」的假设。
//!
//! ```sh
//! cargo run -p jsp --bin jsp-probe -- path/to/page.jsp
//! cargo run -p jsp --bin jsp-probe -- --dir src/main/webapp
//! cargo run -p jsp --bin jsp-probe -- --dump /tmp/jsp-units path/to/page.jsp
//! ```
//!
//! 单文件模式打印区域、import、include 闭包，并把合成的方法体交给语法分析器；
//! 任何语法错误都换算回 `.jsp` 的行列打印出来。目录模式只输出聚合统计和最差的文件。

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use jsp::{
    body_skeleton, body_unit, canonical_path, declaration_unit, expression_unit, include_closure,
    line_col, offset_of, resolve_include, runtime_includes, scan, synthetic_name, Region,
    RegionKind,
};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut dir_mode = false;
    let mut dump: Option<PathBuf> = None;
    let mut target: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => dir_mode = true,
            "--dump" => dump = args.next().map(PathBuf::from),
            other => target = Some(PathBuf::from(other)),
        }
    }
    let Some(target) = target else {
        eprintln!("用法: jsp-probe [--dir] [--dump <目录>] <jsp 文件或目录>");
        return ExitCode::from(2);
    };
    if dir_mode || target.is_dir() {
        return match probe_dir(&target) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
            }
        };
    }
    match probe_file(&target, dump.as_deref()) {
        Ok(errors) => {
            if errors == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Report {
    scriptlets: usize,
    declarations: usize,
    expressions: usize,
    directives: usize,
    els: usize,
    scriptlet_lines: usize,
    imports: usize,
    includes: usize,
    runtime_includes: usize,
    missing: usize,
    syntax_errors: Vec<(u32, u32, String)>,
    mapping_mismatches: usize,
}

fn probe_file(path: &Path, dump: Option<&Path>) -> anyhow::Result<usize> {
    let text = std::fs::read_to_string(path)?;
    let name = path
        .file_stem()
        .map_or_else(|| "page".to_owned(), |s| s.to_string_lossy().into_owned());
    let name = synthetic_name(&name);
    let report = analyze(&text, path, &name, dump)?;

    println!("文件: {}", path.display());
    println!(
        "区域: scriptlet {}（{} 行 Java）· 声明 {} · 表达式 {} · 指令 {} · EL {}",
        report.scriptlets,
        report.scriptlet_lines,
        report.declarations,
        report.expressions,
        report.directives,
        report.els
    );
    println!(
        "include: 静态闭包 {} 个文件 · 运行时 <jsp:include> {} 处 · 缺失 {} 处 · import {} 个",
        report.includes, report.runtime_includes, report.missing, report.imports
    );
    println!("位置映射不一致: {}", report.mapping_mismatches);
    if report.syntax_errors.is_empty() {
        println!("语法错误: 0");
    } else {
        println!("语法错误: {}", report.syntax_errors.len());
        for (line, col, message) in report.syntax_errors.iter().take(20) {
            let where_ = if *line == u32::MAX {
                format!("{}:前导行:{}", path.display(), col + 1)
            } else {
                format!("{}:{}:{}", path.display(), line + 1, col + 1)
            };
            println!("  {where_}: {message}");
        }
    }
    Ok(report.syntax_errors.len() + report.mapping_mismatches)
}

fn analyze(text: &str, path: &Path, name: &str, dump: Option<&Path>) -> anyhow::Result<Report> {
    let regions = scan(text);
    let mut report = Report {
        scriptlets: 0,
        declarations: 0,
        expressions: 0,
        directives: 0,
        els: 0,
        scriptlet_lines: 0,
        imports: 0,
        includes: 0,
        runtime_includes: 0,
        missing: 0,
        syntax_errors: Vec::new(),
        mapping_mismatches: 0,
    };
    for region in &regions {
        match region.kind {
            RegionKind::Scriptlet => {
                report.scriptlets += 1;
                report.scriptlet_lines += text[region.inner.clone()].lines().count();
            }
            RegionKind::Declaration => report.declarations += 1,
            RegionKind::Expression => report.expressions += 1,
            RegionKind::Directive => report.directives += 1,
            RegionKind::El => report.els += 1,
            RegionKind::Comment => {}
        }
    }

    let closure = include_closure(path, text);
    report.imports = closure.imports.len();
    report.includes = closure.files.len().saturating_sub(1);
    report.runtime_includes = runtime_includes(text, &regions).len();
    report.missing = closure.missing.len();
    report.mapping_mismatches = check_mapping(text, &regions);

    let skeleton = body_skeleton(text, &regions);
    let unit = body_unit(name, &closure.imports, &skeleton);
    // 合成源里的行 → 原文件的行
    let line_delta = unit.line_offset;
    let parse = syntax::ast::CompilationUnit::parse(&unit.source);
    for error in parse.errors() {
        let (line, col) = line_col(&unit.source, error.range.start().into());
        if line < line_delta as u32 {
            report
                .syntax_errors
                .push((u32::MAX, col, format!("（合成前导行）{}", error.message)));
            continue;
        }
        let original_line = line - line_delta as u32;
        report
            .syntax_errors
            .push((original_line, col, error.message.clone()));
    }

    for region in regions
        .iter()
        .filter(|region| region.kind == RegionKind::Expression)
    {
        let unit = expression_unit(&format!("{name}_expr"), text, region);
        let parse = syntax::ast::CompilationUnit::parse(&unit.source);
        for error in parse.errors() {
            let (line, col) = line_col(&unit.source, error.range.start().into());
            report.syntax_errors.push((
                region_line(text, region),
                unit.first_line_col + col,
                format!("（{}）{}", line, error.message),
            ));
            let _ = line;
        }
    }

    if let Some(dir) = dump {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(format!("{name}.body.java")), &unit.source)?;
        for (index, region) in regions.iter().enumerate() {
            if region.kind == RegionKind::Expression {
                let unit = expression_unit(&format!("{name}_{index}"), text, region);
                std::fs::write(dir.join(format!("{name}.expr{index}.java")), &unit.source)?;
            }
            if region.kind == RegionKind::Declaration {
                if let Some(unit) = declaration_unit(&format!("{name}_{index}"), text, region) {
                    std::fs::write(dir.join(format!("{name}.decl{index}.java")), &unit.source)?;
                }
            }
        }
        std::fs::write(dir.join(format!("{name}.skeleton.txt")), &skeleton)?;
    }
    Ok(report)
}

fn region_line(text: &str, region: &Region) -> u32 {
    line_col(text, region.inner.start).0
}

/// 每个 Java 区域在合成源里的 (行, 列) 必须能读到同样的文本。
fn check_mapping(text: &str, regions: &[Region]) -> usize {
    let skeleton = body_skeleton(text, regions);
    let mut mismatches = 0;
    for region in regions.iter().filter(|r| r.kind == RegionKind::Scriptlet) {
        let inner = &text[region.inner.clone()];
        let (line, col) = line_col(text, region.inner.start);
        let Some(offset) = offset_of(&skeleton, line, col) else {
            mismatches += 1;
            continue;
        };
        if !skeleton[offset..].starts_with(inner) {
            mismatches += 1;
        }
    }
    mismatches
}

fn probe_dir(root: &Path) -> anyhow::Result<ExitCode> {
    let started = std::time::Instant::now();
    let mut files = Vec::new();
    collect(root, &mut files);
    files.sort();
    if files.is_empty() {
        anyhow::bail!("{} 下没有 JSP 文件", root.display());
    }
    // 键用规范化路径：`include_closure` 返回的就是规范化后的路径
    let mut texts = std::collections::HashMap::new();
    for file in &files {
        texts.insert(canonical_path(file), std::fs::read_to_string(file)?);
    }

    let mut total = Report::default();
    let mut pages_with_errors = 0;
    let mut worst: Vec<(usize, &Path, Vec<(u32, u32, String)>)> = Vec::new();

    for file in &files {
        let text = &texts[&canonical_path(file)];
        let name = synthetic_name(
            &file
                .file_stem()
                .map_or_else(|| "page".to_owned(), |s| s.to_string_lossy().into_owned()),
        );
        let report = analyze(text, file, &name, None)?;
        total.scriptlets += report.scriptlets;
        total.declarations += report.declarations;
        total.expressions += report.expressions;
        total.directives += report.directives;
        total.els += report.els;
        total.scriptlet_lines += report.scriptlet_lines;
        total.imports += report.imports;
        total.includes += report.includes;
        total.mapping_mismatches += report.mapping_mismatches;
        total
            .syntax_errors
            .extend(report.syntax_errors.iter().cloned());
        if !report.syntax_errors.is_empty() {
            pages_with_errors += 1;
            worst.push((report.syntax_errors.len(), file, report.syntax_errors));
        }
    }

    // 运行时 include 的相对基准是「最终编译的顶层页面」：静态 include 是文本拼接，
    // 被包含文件里的 `<jsp:include page="x">` 相对包含它的那个页面解析。
    let mut statically_included: std::collections::HashSet<PathBuf> = Default::default();
    for file in &files {
        let text = &texts[&canonical_path(file)];
        let regions = scan(text);
        for target in jsp::static_includes(text, &regions) {
            let resolved = resolve_include(file, &target);
            if resolved.is_file() {
                statically_included.insert(canonical_path(&resolved));
            }
        }
    }
    let mut missing_runtime: Vec<String> = Vec::new();
    let mut checked_sites = 0usize;
    let mut top_level_pages = 0usize;
    for page in &files {
        if statically_included.contains(&canonical_path(page)) {
            continue;
        }
        top_level_pages += 1;
        let closure = include_closure(page, &texts[&canonical_path(page)]);
        for file in &closure.files {
            let Some(text) = texts.get(file) else {
                continue;
            };
            let regions = scan(text);
            let mut targets = runtime_includes(text, &regions);
            targets.sort();
            targets.dedup();
            for target in targets {
                checked_sites += 1;
                let resolved = resolve_include(page, &target);
                if !resolved.is_file() {
                    let shown = format!("{}（在 {} 里）", resolved.display(), file.display());
                    if !missing_runtime.contains(&shown) {
                        missing_runtime.push(shown);
                    }
                }
            }
        }
    }
    total.runtime_includes = checked_sites;

    let elapsed = started.elapsed();
    println!("目录: {}", root.display());
    println!(
        "JSP {} 个（其中顶层页面 {} 个，{:.0?}）· scriptlet {} 段（{} 行 Java）· 声明 {} · 表达式 {} · EL {}",
        files.len(),
        top_level_pages,
        elapsed,
        total.scriptlets,
        total.scriptlet_lines,
        total.declarations,
        total.expressions,
        total.els
    );
    println!("位置映射不一致: {}（应为 0）", total.mapping_mismatches);
    println!(
        "有语法错误的页面: {}/{} · 语法错误 {} 条",
        pages_with_errors,
        files.len(),
        total.syntax_errors.len()
    );
    println!(
        "运行时 <jsp:include> 路径: 检查 {} 处 · 找不到 {} 个",
        checked_sites,
        missing_runtime.len()
    );
    for missing in missing_runtime.iter().take(10) {
        println!("  缺失: {missing}");
    }
    worst.sort_by(|a, b| b.0.cmp(&a.0));
    for (count, file, errors) in worst.iter().take(10) {
        println!("  {count:>3} 条  {}", file.display());
        for (line, col, message) in errors.iter().take(3) {
            println!("        {}:{}: {message}", line + 1, col + 1);
        }
    }
    Ok(
        if total.mapping_mismatches == 0 && total.syntax_errors.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    )
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect(&path, out);
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.ends_with(".jsp") || name.ends_with(".jspf") || name.ends_with(".tag") {
            out.push(path);
        }
    }
}
