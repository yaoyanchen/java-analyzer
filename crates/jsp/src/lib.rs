//! JSP 页面的切分与「空白对齐骨架」生成，供后面的集成层把 scriptlet 交给 Java 分析器。
//!
//! 这里还没有任何 LSP 集成：给定一个 `.jsp` 的文本，产出
//!
//! - [`Region`]：模板文本里每一段 Java 区域（scriptlet / 声明 / 表达式 / 指令 / EL）的位置；
//! - [`body_skeleton`]：把模板文本替换成等宽空格的合成 Java 源，**Java 区域的行列与原文件完全一致**
//!   （按 LSP 的口径：行 + UTF-16 列），所以 scriptlet 的位置映射是恒等的；
//! - [`Unit`]：声明和表达式各自需要的、带常量行偏移的合成源，偏移量记录在 [`Unit`] 里；
//! - [`include_closure`]：`<%@ include file="...">` 的传递闭包（静态 include 是文本级拼接，
//!   被包含文件的 `<%@ page import>` 和 `<%! %>` 声明对包含者可见）。
//!
//! ## 为什么是「空白对齐」而不是通用的 source map
//!
//! 逐个字符替换成等量 UTF-16 宽度的空格、保留换行，于是同一个 Java 片段在合成源里的 (行, UTF-16 列)
//! 与原文件一致。这样所有请求/结果的位置换算都退化成「加上一个常量行偏移」，不需要为每个 token
//! 维护区间表。非 ASCII 的模板文本（中文标签等）按 UTF-16 宽度补空格，不是在字节层面替换，
//! 所以列号仍然对齐。
//!
//! ## 已知边界（P0）
//!
//! - EL（`${}` / `#{}`）只切出来，不参与合成源（类型推断留到 P1）；
//! - 静态 include 只合并「指令（import）」和「声明」，不合并脚本语句的作用域：
//!   跨文件写一半的 `if` 之类不处理；
//! - Java 区域内的 `%>` 判定参照 Jasper 的 `skipUntil`：字符串字面量和块注释里的 `%>` 不算结束，
//!   行注释里的算结束。

use std::{
    collections::HashSet,
    ops::Range,
    path::{Path, PathBuf},
};

/// 一段区域在原文里的字节区间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// `<%-- ... --%>`
    Comment,
    /// `<%@ ... %>`（page / taglib / include / tag）
    Directive,
    /// `<%! ... %>`：类成员，不属于方法体
    Declaration,
    /// `<%= ... %>`：表达式，值是页面输出的一部分
    Expression,
    /// `<% ... %>`：语句，属于 `_jspService` 的方法体
    Scriptlet,
    /// `${...}` / `#{...}`
    El,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    /// 含定界符的整段
    pub range: Range<usize>,
    /// 定界符之间的内容
    pub inner: Range<usize>,
}

/// 扫描出所有区域；结果按 `range.start` 递增。
pub fn scan(text: &str) -> Vec<Region> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // `<\%` 是模板文本里的转义，不开启区域
        if bytes[i..].starts_with(b"<\\%") {
            i += 3;
            continue;
        }
        if (bytes[i] == b'$' || bytes[i] == b'#') && bytes.get(i + 1) == Some(&b'{') {
            if let Some(end) = scan_el(text, i + 2) {
                out.push(Region {
                    kind: RegionKind::El,
                    range: i..end,
                    inner: i + 2..end - 1,
                });
                i = end;
                continue;
            }
        }
        if bytes[i..].starts_with(b"<%") {
            let after = i + 2;
            let rest = &bytes[after..];
            if rest.starts_with(b"--") {
                let end = text[after + 2..]
                    .find("--%>")
                    .map_or(bytes.len(), |pos| after + 2 + pos + 4);
                out.push(Region {
                    kind: RegionKind::Comment,
                    range: i..end,
                    inner: i..end,
                });
                i = end;
                continue;
            }
            let (kind, open_len) = if rest.starts_with(b"=") {
                (RegionKind::Expression, 3)
            } else if rest.starts_with(b"!") {
                (RegionKind::Declaration, 3)
            } else if rest.starts_with(b"@") {
                (RegionKind::Directive, 3)
            } else {
                (RegionKind::Scriptlet, 2)
            };
            let open = i + open_len;
            let close = scan_java_close(text, open);
            let (inner, end) = match close {
                Some(pos) => (open..pos, pos + 2),
                None => (open..bytes.len(), bytes.len()),
            };
            out.push(Region {
                kind,
                range: i..end,
                inner,
            });
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

/// 从 `from` 起找结束 Java 区域的 `%>`：字符串字面量和块注释里的不算，行注释里的算。
fn scan_java_close(text: &str, from: usize) -> Option<usize> {
    #[derive(PartialEq)]
    enum State {
        Code,
        Str(u8),
        Block,
        Line,
    }
    let bytes = text.as_bytes();
    let mut state = State::Code;
    let mut i = from;
    while i < bytes.len() {
        let c = bytes[i];
        match state {
            State::Code => {
                if c == b'%' && bytes.get(i + 1) == Some(&b'>') {
                    return Some(i);
                }
                if c == b'"' || c == b'\'' {
                    state = State::Str(c);
                    i += 1;
                    continue;
                }
                if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = State::Block;
                    i += 2;
                    continue;
                }
                if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    state = State::Line;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            State::Str(quote) => {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == quote {
                    state = State::Code;
                }
                i += 1;
            }
            State::Block => {
                if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = State::Code;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            State::Line => {
                if c == b'%' && bytes.get(i + 1) == Some(&b'>') {
                    return Some(i);
                }
                if c == b'\n' {
                    state = State::Code;
                }
                i += 1;
            }
        }
    }
    None
}

/// 从 `from` 起找 EL 的结束 `}`（支持嵌套和引号里的花括号）；返回结束位置（已越过 `}`）。
fn scan_el(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            quote @ (b'\'' | b'"') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 模板文本替换成空格，Java 区域原样保留；scriptlet 落在原位置，其他区域整段抹掉。
///
/// 结果与被扫描文本**行数相同**、每个区域的起始 (行, UTF-16 列) 相同。
pub fn body_skeleton(text: &str, regions: &[Region]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for region in regions {
        if region.range.start > pos {
            push_blank(&mut out, &text[pos..region.range.start]);
        }
        match region.kind {
            RegionKind::Scriptlet => {
                push_blank(&mut out, &text[region.range.start..region.inner.start]);
                out.push_str(&text[region.inner.clone()]);
                push_blank(&mut out, &text[region.inner.end..region.range.end]);
            }
            _ => push_blank(&mut out, &text[region.range.clone()]),
        }
        pos = region.range.end;
    }
    if pos < text.len() {
        push_blank(&mut out, &text[pos..]);
    }
    out
}

/// 按字符替换成等量 UTF-16 宽度的空格，保留换行符。
fn push_blank(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\n' | '\r' => out.push(ch),
            _ => out.extend(std::iter::repeat_n(' ', ch.len_utf16())),
        }
    }
}

/// 文件名 → 合法的 Java 标识符（`address-after-two` → `address_after_two`）。
pub fn synthetic_name(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len());
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// 一段 Java 代码合成出的源文件，以及换算回原文件需要的常量偏移。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub source: String,
    /// 合成源的前导行数：`原行 = 合成行 - line_offset`
    pub line_offset: u32,
    /// 区域首行在原文件里的起始列（首行之后的列不变）
    pub first_line_col: u32,
    /// 区域首行在原文件里的 0 基行号
    pub first_line: u32,
}

/// `<%! %>` 声明合成为一个类：声明原样放在类体里，行偏移等于前导行数。
pub fn declaration_unit(name: &str, text: &str, region: &Region) -> Option<Unit> {
    let start = line_col(text, region.inner.start);
    let mut source = String::new();
    source.push_str(&format!("class __JspDecls_{name} {{\n"));
    let line_offset = 1;
    source.push_str(&text[region.inner.clone()]);
    source.push_str("\n}\n");
    Some(Unit {
        source,
        line_offset,
        first_line_col: start.1,
        first_line: start.0,
    })
}

/// `<%= %>` 表达式合成为一个方法体里的表达式语句。
pub fn expression_unit(name: &str, text: &str, region: &Region) -> Unit {
    let start = line_col(text, region.inner.start);
    let mut source = String::new();
    source.push_str("class __JspExpr_");
    source.push_str(name);
    source.push_str(" {\n    void __print() {\n        __out.print(");
    // 表达式从合成源的第 3 行开始（0 基），首行的列由 `first_line_col` 记录
    let prefix = source.clone();
    let line_offset = prefix.matches('\n').count() as u32;
    let mut body = source;
    body.push_str(&text[region.inner.clone()]);
    body.push_str(");\n    }\n}\n");
    Unit {
        source: body,
        line_offset,
        first_line_col: start.1,
        first_line: start.0,
    }
}

/// 0 基的 (行, UTF-16 列)。
pub fn line_col(text: &str, offset: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut col = 0u32;
    for (idx, ch) in text.char_indices() {
        if idx >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 0;
        } else {
            col += ch.len_utf16() as u32;
        }
    }
    (line, col)
}

/// 反方向：0 基的 (行, UTF-16 列) → 字节偏移。
pub fn offset_of(text: &str, line: u32, col: u32) -> Option<usize> {
    let mut cur_line = 0u32;
    let mut cur_col = 0u32;
    for (idx, ch) in text.char_indices() {
        if cur_line == line && cur_col == col {
            return Some(idx);
        }
        if ch == '\n' {
            if cur_line == line {
                // 列超出这一行的长度
                return None;
            }
            cur_line += 1;
            cur_col = 0;
        } else if cur_line == line {
            cur_col += ch.len_utf16() as u32;
        }
    }
    (cur_line == line && cur_col == col).then_some(text.len())
}

/// 指令里的属性：`page import="a.b.C, d.E"` → `("import", "a.b.C, d.E")`。
fn directive_attributes(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // 跳过名字前的空白和指令名（page / include / taglib …）
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            if i >= bytes.len() {
                break;
            }
            if name.is_empty() {
                // 不是标识符的字符（引号、斜杠等）：往前挪一格，避免原地打转
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(b) if *b == b'"' || *b == b'\'' => *b,
            _ => continue,
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if !name.is_empty() {
            out.push((name.to_owned(), inner[value_start..i].to_owned()));
        }
        i += 1;
    }
    out
}

/// 页面自己声明的 import（`<%@ page import="a, b" %>`，可出现多条）。
pub fn page_imports(text: &str, regions: &[Region]) -> Vec<String> {
    let mut out = Vec::new();
    for region in regions {
        if region.kind == RegionKind::Directive {
            push_imports(&mut out, &text[region.inner.clone()]);
        }
    }
    out
}

fn push_imports(out: &mut Vec<String>, directive: &str) {
    for (name, value) in directive_attributes(directive) {
        if name != "import" {
            continue;
        }
        for item in value.split(',') {
            let item = item.trim();
            if !item.is_empty() && !out.iter().any(|existing| existing == item) {
                out.push(item.to_owned());
            }
        }
    }
}

/// 静态 include 的目标（`<%@ include file="x.jsp" %>`），按出现顺序去重。
pub fn static_includes(text: &str, regions: &[Region]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for region in regions {
        if region.kind != RegionKind::Directive {
            continue;
        }
        let inner = &text[region.inner.clone()];
        let is_include = directive_attributes(inner)
            .iter()
            .any(|(name, _)| name == "include" || name == "file");
        if !is_include {
            continue;
        }
        for (name, value) in directive_attributes(inner) {
            if name == "file" && !value.is_empty() && !out.contains(&value) {
                out.push(value);
            }
        }
    }
    out
}

/// 规范化路径：Windows 上去掉 `\\?\` 前缀，好和普通路径比较（和 `project-model` 的处理一致）。
pub fn canonical_path(path: &Path) -> PathBuf {
    let Ok(path) = std::fs::canonicalize(path) else {
        return path.to_path_buf();
    };
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                if rest.as_bytes().get(1) == Some(&b':') {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

/// 页面对应的 webapp 根：从页面所在目录往上找第一个含 `WEB-INF` 的目录。
pub fn webapp_root(page: &Path) -> Option<PathBuf> {
    let mut dir = page.parent()?;
    loop {
        if dir.join("WEB-INF").is_dir() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// include 目标 → 文件路径。以 `/` 开头的是**上下文相对**路径（相对 webapp 根），其余相对当前页面。
pub fn resolve_include(page: &Path, target: &str) -> PathBuf {
    if let Some(rest) = target.strip_prefix('/') {
        if let Some(root) = webapp_root(page) {
            return root.join(rest);
        }
    }
    page.parent().unwrap_or(Path::new(".")).join(target)
}

/// `<jsp:include page="...">`（运行时 include）：只用来检查路径，不参与静态闭包。
pub fn runtime_includes(text: &str, regions: &[Region]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for span in template_spans(text, regions) {
        let chunk = &text[span];
        let mut rest = chunk;
        while let Some(idx) = rest.find("<jsp:include") {
            rest = &rest[idx + "<jsp:include".len()..];
            let end = rest.find('>').unwrap_or(rest.len());
            let tag = &rest[..end];
            for (name, value) in directive_attributes(tag) {
                if name == "page" && !out.contains(&value) {
                    out.push(value);
                }
            }
            rest = &rest[end..];
        }
    }
    out
}

/// 模板文本（Java 区域之外的区间）。
fn template_spans(text: &str, regions: &[Region]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut pos = 0;
    for region in regions {
        if region.range.start > pos {
            out.push(pos..region.range.start);
        }
        pos = region.range.end;
    }
    if pos < text.len() {
        out.push(pos..text.len());
    }
    out
}

/// 一个页面连同它的静态 include 闭包：可以看见的 import 和声明。
#[derive(Debug, Default, Clone)]
pub struct IncludeClosure {
    /// 参与闭包的文件（第一个是页面自己），已规范化
    pub files: Vec<PathBuf>,
    /// 闭包里所有 `<%@ page import>`（去重，页面自己的在前）
    pub imports: Vec<String>,
    /// 闭包里 `<%! %>` 的个数
    pub declarations: usize,
    /// 没找到的 include 目标
    pub missing: Vec<String>,
}

/// 递归展开 `<%@ include file="...">`（最多 [`MAX_INCLUDE_DEPTH`] 层，防止互相包含）。
pub fn include_closure(path: &Path, text: &str) -> IncludeClosure {
    const MAX_INCLUDE_DEPTH: usize = 16;
    let mut closure = IncludeClosure::default();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    visit(
        path.to_path_buf(),
        text,
        0,
        MAX_INCLUDE_DEPTH,
        &mut visited,
        &mut closure,
    );
    closure
}

fn visit(
    path: PathBuf,
    text: &str,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<PathBuf>,
    closure: &mut IncludeClosure,
) {
    let canonical = canonical_path(&path);
    if !visited.insert(canonical.clone()) {
        return;
    }
    closure.files.push(canonical);
    let regions = scan(text);
    for import in page_imports(text, &regions) {
        if !closure.imports.contains(&import) {
            closure.imports.push(import);
        }
    }
    closure.declarations += regions
        .iter()
        .filter(|region| region.kind == RegionKind::Declaration)
        .count();
    if depth >= max_depth {
        return;
    }
    for target in static_includes(text, &regions) {
        let target = resolve_include(&path, &target);
        match std::fs::read_to_string(&target) {
            Ok(included) => visit(target, &included, depth + 1, max_depth, visited, closure),
            Err(_) => closure.missing.push(target.display().to_string()),
        }
    }
}

/// 合成方法体需要的隐式对象声明（JSP 2.x 的 9 个）。
///
/// 这里只给出类型，供分析器解析 scriptlet；`javax.servlet` 的类型由工程的 servlet-api 提供。
pub const IMPLICIT_OBJECTS: &[(&str, &str)] = &[
    ("request", "javax.servlet.http.HttpServletRequest"),
    ("response", "javax.servlet.http.HttpServletResponse"),
    ("session", "javax.servlet.http.HttpSession"),
    ("application", "javax.servlet.ServletContext"),
    ("config", "javax.servlet.ServletConfig"),
    ("page", "java.lang.Object"),
    ("pageContext", "javax.servlet.jsp.PageContext"),
    ("out", "javax.servlet.jsp.JspWriter"),
    ("exception", "java.lang.Throwable"),
];

/// 把页面合成一个方法体，供语法检查（也示意了真实集成时前导行的形状）。
///
/// 前导行的行数记在返回值里：`原行 = 合成行 - line_offset`。
pub fn body_unit(name: &str, imports: &[String], skeleton: &str) -> Unit {
    let mut source = String::new();
    for import in imports {
        source.push_str("import ");
        source.push_str(import);
        source.push_str(";\n");
    }
    source.push_str("class __JspPage_");
    source.push_str(name);
    source.push_str(" {\n    void __jspService() {\n");
    for (name, ty) in IMPLICIT_OBJECTS {
        source.push_str("        ");
        source.push_str(ty);
        source.push(' ');
        source.push_str(name);
        source.push_str(" = null;\n");
    }
    let line_offset = source.matches('\n').count() as u32;
    source.push_str(skeleton);
    source.push_str("\n    }\n}\n");
    Unit {
        source,
        line_offset,
        first_line_col: 0,
        first_line: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(RegionKind, &str)> {
        let regions = scan(text);
        regions
            .iter()
            .map(|region| (region.kind, &text[region.inner.clone()]))
            .collect()
    }

    #[test]
    fn scans_every_region_kind() {
        let text = "<%@page import=\"a.B\"%>\n<%-- c --%>\n<%! int n; %>\n<% if (n > 0) { %>\n<%= n %>\n${x.y}\n";
        assert_eq!(
            kinds(text),
            [
                (RegionKind::Directive, "page import=\"a.B\""),
                (RegionKind::Comment, "<%-- c --%>"),
                (RegionKind::Declaration, " int n; "),
                (RegionKind::Scriptlet, " if (n > 0) { "),
                (RegionKind::Expression, " n "),
                (RegionKind::El, "x.y"),
            ]
        );
    }

    #[test]
    fn percent_inside_strings_and_comments() {
        let text = "<% String s = \"%>\"; /* %> */ int a = 1; %>\n<% // tail %>";
        let regions = scan(text);
        assert_eq!(regions.len(), 2);
        assert_eq!(
            &text[regions[0].inner.clone()],
            " String s = \"%>\"; /* %> */ int a = 1; "
        );
        // 行注释里的 `%>` 仍然结束 scriptlet（和 Jasper 一致）
        assert_eq!(&text[regions[1].inner.clone()], " // tail ");
    }

    #[test]
    fn escaped_open_is_not_a_region() {
        let text = "literal <\\% here";
        assert!(scan(text).is_empty());
    }

    #[test]
    fn el_handles_nesting_and_quotes() {
        let text = "${a ? {'{'} : b}";
        let regions = scan(text);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].range, 0..text.len());
    }

    #[test]
    fn skeleton_keeps_lines_and_columns_for_wide_characters() {
        let text = "中文标签<% int a = 1; %>尾巴\n第二行<%= a %>\n";
        let regions = scan(text);
        let skeleton = body_skeleton(text, &regions);
        assert_eq!(skeleton.lines().count(), text.lines().count());
        let start = line_col(text, regions[0].inner.start);
        let offset = offset_of(&skeleton, start.0, start.1).unwrap();
        assert!(
            skeleton[offset..].starts_with(" int a = 1; "),
            "{skeleton:?}"
        );
        // 区域之后的位置也仍然对齐
        let tail = line_col(text, regions[0].range.end);
        assert_eq!(
            skeleton
                .lines()
                .nth(tail.0 as usize)
                .unwrap()
                .chars()
                .count(),
            text.lines().nth(tail.0 as usize).unwrap().chars().count()
        );
    }

    #[test]
    fn directives_and_includes() {
        let text = "<%@ page import=\"a.B, c.D\" %>\n<%@ page import='c.D' %>\n<%@ include file=\"../common/head.jsp\" %>\n";
        let regions = scan(text);
        assert_eq!(page_imports(text, &regions), ["a.B", "c.D"]);
        assert_eq!(static_includes(text, &regions), ["../common/head.jsp"]);
    }

    #[test]
    fn include_closure_follows_static_includes() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-closure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("common")).unwrap();
        let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
        write(
            "common/head.jsp",
            "<%@ page import=\"a.B\" %>\n<%! int n; %>\n",
        );
        write(
            "common/head2.jsp",
            "<%@ page import=\"c.D\" %>\n<%@ include file=\"head.jsp\" %>\n",
        );
        write(
            "page.jsp",
            "<%@ include file=\"common/head2.jsp\" %>\n<%! int m; %>\n<% if (n > 0) { %><% } %>\n",
        );
        let page = dir.join("page.jsp");
        let text = std::fs::read_to_string(&page).unwrap();
        let closure = include_closure(&page, &text);
        assert_eq!(closure.files.len(), 3);
        // 静态 include 是文本级拼接：先本文件自己的指令，再按 include 出现顺序展开
        assert_eq!(closure.imports, ["c.D", "a.B"]);
        assert_eq!(closure.declarations, 2);
        assert!(closure.missing.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_relative_includes_resolve_against_the_webapp_root() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-webapp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("WEB-INF/jsp/common")).unwrap();
        std::fs::write(
            dir.join("WEB-INF/jsp/common/head.jsp"),
            "<%@ page import=\"a.B\" %>",
        )
        .unwrap();
        let page = dir.join("WEB-INF/jsp/common/page.jsp");
        std::fs::write(&page, "").unwrap();
        let text = "<%@ include file=\"/WEB-INF/jsp/common/head.jsp\" %>\n<%@ include file=\"head.jsp\" %>\n";
        let regions = scan(text);
        assert_eq!(
            static_includes(text, &regions),
            ["/WEB-INF/jsp/common/head.jsp", "head.jsp"]
        );
        // 以 `/` 开头的相对 webapp 根，其余相对当前页面：两种写法指向同一个文件
        assert_eq!(
            std::fs::canonicalize(resolve_include(&page, "/WEB-INF/jsp/common/head.jsp")).unwrap(),
            std::fs::canonicalize(resolve_include(&page, "head.jsp")).unwrap()
        );
        let closure = include_closure(&page, text);
        assert_eq!(closure.imports, ["a.B"]);
        assert!(closure.missing.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_includes_are_collected_from_template_text_only() {
        let text = "<jsp:include page=\"/inc/a.jsp\"/>\n<% String s = \"<jsp:include page=\\\"x\\\">\"; %>\n<jsp:include page='b.jsp'></jsp:include>";
        let regions = scan(text);
        assert_eq!(runtime_includes(text, &regions), ["/inc/a.jsp", "b.jsp"]);
    }

    #[test]
    fn body_unit_parses_cleanly() {
        let text = "<%@ page import=\"a.B\" %>\n<% if (true) { %>\n<%= 1 + 1 %>\n<% } %>\n";
        let regions = scan(text);
        let imports = page_imports(text, &regions);
        let skeleton = body_skeleton(text, &regions);
        let unit = body_unit("p", &imports, &skeleton);
        let parse = syntax::ast::CompilationUnit::parse(&unit.source);
        assert!(
            parse.errors().is_empty(),
            "{:?}\n{}",
            parse.errors(),
            unit.source
        );
    }
}
