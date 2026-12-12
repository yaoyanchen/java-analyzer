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

/// 合成源里的一段：来自哪个文件、从哪一行开始、首行要不要加列偏移。
///
/// 一段代码在合成源里**原样**复制，且首行之后的每一行都从列 0 开始，
/// 所以只有首行需要 `first_line_col_delta`（`原列 = 合成列 + delta`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// 这段代码在哪个文件里（声明可能来自被包含的文件）
    pub file: PathBuf,
    /// 在合成源里的第一行（0 基）
    pub synth_first_line: u32,
    /// 占几行；空块为 0
    pub lines: u32,
    /// 在原文件里的第一行（0 基）
    pub orig_first_line: u32,
    /// 首行的列偏移：`原列 = 合成列 + delta`
    pub first_line_col_delta: i32,
}

/// 一个页面合成出的 Java 源，以及换算回原文件需要的映射表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageUnit {
    /// 页面自己的 `<%@ page import %>` 里每个名字的区间 → 块下标
    pub import_blocks: Vec<(Range<usize>, usize)>,
    /// 合成源：import、声明、方法体（空白对齐骨架）、表达式语句
    pub source: String,
    /// 按合成行升序；前导行（import / 类声明 / 隐式对象）不在任何块里
    pub blocks: Vec<Block>,
    /// 页面自己的区域（模板文本以外的那些）
    pub regions: Vec<Region>,
    /// (区域下标, 块下标)：页面位置 → 合成位置靠它判断落在哪个块里
    pub region_blocks: Vec<(usize, usize)>,
    /// 闭包里可以看见的 `<%@ page import>`
    pub imports: Vec<String>,
    /// 没找到的静态 include 目标
    pub missing_includes: Vec<String>,
    /// 参与闭包的文件（第一个是页面自己）
    pub files: Vec<PathBuf>,
    /// 页面自己的文本（`to_synthetic` 需要它把行列换成字节偏移）
    page_text: Option<String>,
}

impl PageUnit {
    /// 合成源的位置 → (块下标, 原文件, 原行, 原列)。
    ///
    /// 落在前导行（import、类声明、隐式对象）上的位置没有对应的原文。
    pub fn to_original(&self, line: u32, col: u32) -> Option<(usize, &Path, u32, u32)> {
        let index = self.blocks.iter().position(|block| {
            block.lines > 0
                && (block.synth_first_line..block.synth_first_line + block.lines).contains(&line)
        })?;
        let block = &self.blocks[index];
        let orig_line = block.orig_first_line + (line - block.synth_first_line);
        let orig_col = if line == block.synth_first_line {
            (i64::from(col) + i64::from(block.first_line_col_delta)).max(0) as u32
        } else {
            col
        };
        Some((index, &block.file, orig_line, orig_col))
    }

    /// 页面位置 → 合成源位置：先由 `regions` 判断它落在哪个区域里，再用对应的块换算。
    ///
    /// 模板文本（不在任何区域里）没有合成位置，返回 `None`。
    pub fn to_synthetic(&self, line: u32, col: u32) -> Option<(u32, u32)> {
        let offset = offset_of(self.page_text.as_deref()?, line, col)?;
        if let Some((_, block)) = self
            .import_blocks
            .iter()
            .find(|(range, _)| range.contains(&offset))
        {
            return self.to_synthetic_in_block(*block, line, col);
        }
        let region_index = self
            .regions
            .iter()
            .position(|region| region.inner.contains(&offset))?;
        let block_index = self
            .region_blocks
            .iter()
            .find(|(region, _)| *region == region_index)
            .map(|(_, block)| *block)?;
        self.to_synthetic_in_block(block_index, line, col)
    }

    /// 已知块下标时的换算（调用方自己判断位置属于哪个块）。
    pub fn to_synthetic_in_block(&self, block: usize, line: u32, col: u32) -> Option<(u32, u32)> {
        let block = self.blocks.get(block)?;
        if block.lines == 0 {
            return None;
        }
        let delta = i64::from(line) - i64::from(block.orig_first_line);
        if delta < 0 || delta >= i64::from(block.lines) {
            return None;
        }
        let synth_line = block.synth_first_line + delta as u32;
        let synth_col = if delta == 0 {
            (i64::from(col) - i64::from(block.first_line_col_delta)).max(0) as u32
        } else {
            col
        };
        Some((synth_line, synth_col))
    }
}

/// 页面合成文件的文件名（只需要页面路径，同一页面总是同一个名字）。
pub fn synthetic_file_name(page: &Path) -> String {
    let stem = page.file_stem().map_or_else(
        || "page".to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    format!(
        "{}_{:08x}.java",
        synthetic_name(&stem),
        fnv1a(&canonical_path(page).to_string_lossy())
    )
}

fn synthetic_class_name(page: &Path) -> String {
    let stem = page.file_stem().map_or_else(
        || "page".to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    format!(
        "__JspPage_{}_{:08x}",
        synthetic_name(&stem),
        fnv1a(&page.to_string_lossy())
    )
}

fn fnv1a(text: &str) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 把页面（含静态 include 闭包）合成一个类。
///
/// 结构：
///
/// ```text
/// import ...
/// class __JspPage_xxx {
///     <闭包里每个 <%! %> 声明>            ← 块，可能来自被包含的文件
///     void __jspService() {
///         HttpServletRequest request = null;
///         ...
///         <空白对齐骨架>                  ← 块，页面自己的 scriptlet，行列与 .jsp 一致
///         __out.print(<每个 <%= %> 表达式>);  ← 块，首行带列偏移
///     }
/// }
/// ```
///
/// 表达式放在方法体末尾（而不是原位置）：它是表达式、不是语句，只有放进 `print(...)`
/// 里才能参与类型推断；`<%! %>` 放在类体里是因为它是成员。
pub fn page_unit(page: &Path, text: &str) -> PageUnit {
    let closure = include_closure(page, text);
    let regions = scan(text);
    let skeleton = body_skeleton(text, &regions);
    let canonical_page = canonical_path(page);

    let mut source = String::new();
    let mut line = 0u32;
    let mut blocks: Vec<Block> = Vec::new();
    let mut region_blocks: Vec<(usize, usize)> = Vec::new();

    // import：每个名字一行，并记下页面自己的那些区间，让 `<%@ page import %>` 也能跳转
    let mut import_blocks: Vec<(Range<usize>, usize)> = Vec::new();
    for file in &closure.files {
        let file_regions = scan(&file.text);
        for (import, range) in page_import_ranges(&file.text, &file_regions) {
            let (orig_line, orig_col) = line_col(&file.text, range.start);
            let synth_col = "import ".len() as u32;
            let block_index = blocks.len();
            blocks.push(Block {
                file: file.path.clone(),
                synth_first_line: line,
                lines: 1,
                orig_first_line: orig_line,
                first_line_col_delta: orig_col as i32 - synth_col as i32,
            });
            if file.path == canonical_page {
                import_blocks.push((range, block_index));
            }
            push_line(&mut source, &mut line, &format!("import {import};"));
        }
    }
    push_line(
        &mut source,
        &mut line,
        &format!("class {} {{", synthetic_class_name(page)),
    );

    // 声明：每个区域一段，原样放进类体（可能来自被包含的文件）
    for file in &closure.files {
        let file_regions = scan(&file.text);
        for region in file_regions
            .iter()
            .filter(|region| region.kind == RegionKind::Declaration)
        {
            let inner = &file.text[region.inner.clone()];
            let (orig_line, orig_col) = line_col(&file.text, region.inner.start);
            let synth_col = 4;
            let synth_first_line = line;
            let block_index = blocks.len();
            blocks.push(Block {
                file: file.path.clone(),
                synth_first_line,
                lines: count_lines(inner),
                orig_first_line: orig_line,
                first_line_col_delta: orig_col as i32 - synth_col,
            });
            if file.path == canonical_page {
                if let Some(index) = regions
                    .iter()
                    .position(|page_region| page_region.inner == region.inner)
                {
                    region_blocks.push((index, block_index));
                }
            }
            source.push_str("    ");
            push(&mut source, &mut line, inner);
            push(&mut source, &mut line, "\n");
        }
    }

    push_line(&mut source, &mut line, "    void __jspService() {");
    for (name, ty) in IMPLICIT_OBJECTS {
        push_line(
            &mut source,
            &mut line,
            &format!("        {ty} {name} = null;"),
        );
    }

    // 方法体：空白对齐骨架，行列与页面一致
    if !skeleton.is_empty() {
        let block_index = blocks.len();
        blocks.push(Block {
            file: canonical_page.clone(),
            synth_first_line: line,
            lines: count_lines(&skeleton),
            orig_first_line: 0,
            first_line_col_delta: 0,
        });
        for (index, region) in regions.iter().enumerate() {
            if region.kind == RegionKind::Scriptlet {
                region_blocks.push((index, block_index));
            }
        }
        push(&mut source, &mut line, &skeleton);
        if !skeleton.ends_with('\n') {
            push(&mut source, &mut line, "\n");
        }
    }

    // 表达式：统一放到方法体末尾
    for (index, region) in regions.iter().enumerate() {
        if region.kind != RegionKind::Expression {
            continue;
        }
        let inner = &text[region.inner.clone()];
        let (orig_line, orig_col) = line_col(text, region.inner.start);
        let prefix = "        __out.print(";
        source.push_str(prefix);
        let synth_col: u32 = prefix.chars().map(|c| c.len_utf16() as u32).sum();
        let block_index = blocks.len();
        blocks.push(Block {
            file: canonical_page.clone(),
            synth_first_line: line,
            lines: count_lines(inner),
            orig_first_line: orig_line,
            first_line_col_delta: orig_col as i32 - synth_col as i32,
        });
        region_blocks.push((index, block_index));
        push(&mut source, &mut line, inner);
        push(&mut source, &mut line, ");\n");
    }

    push_line(&mut source, &mut line, "    }");
    push_line(&mut source, &mut line, "}");

    PageUnit {
        source,
        import_blocks,
        blocks,
        regions,
        region_blocks,
        imports: closure.imports,
        missing_includes: closure.missing,
        files: closure.files.iter().map(|file| file.path.clone()).collect(),
        page_text: Some(text.to_owned()),
    }
}

/// `text` 占几行（不含结尾换行造成的空行）：`"a\nb"` → 2，`""` → 0。
fn count_lines(text: &str) -> u32 {
    if text.is_empty() {
        0
    } else {
        text.matches('\n').count() as u32 + u32::from(!text.ends_with('\n'))
    }
}

fn push(source: &mut String, line: &mut u32, text: &str) {
    source.push_str(text);
    *line += text.matches('\n').count() as u32;
}

fn push_line(source: &mut String, line: &mut u32, text: &str) {
    push(source, line, text);
    source.push('\n');
    *line += 1;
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
    directive_attributes_with_ranges(inner)
        .into_iter()
        .map(|(name, range)| (name, inner[range].to_owned()))
        .collect()
}

/// 指令里的属性，带值在 `inner` 里的区间。
fn directive_attributes_with_ranges(inner: &str) -> Vec<(String, Range<usize>)> {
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
            out.push((name.to_owned(), value_start..i));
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

/// 文件里的 `<%@ page import="a.B, c.D" %>`：每个名字和它在原文里的绝对区间。
pub fn page_import_ranges(text: &str, regions: &[Region]) -> Vec<(String, Range<usize>)> {
    let mut out = Vec::new();
    for region in regions.iter().filter(|r| r.kind == RegionKind::Directive) {
        let inner = &text[region.inner.clone()];
        for (name, value) in directive_attributes_with_ranges(inner) {
            if name != "import" {
                continue;
            }
            let mut cursor = value.start;
            for item in inner[value.clone()].split(',') {
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    let start =
                        region.inner.start + cursor + (item.len() - item.trim_start().len());
                    out.push((trimmed.to_owned(), start..start + trimmed.len()));
                }
                cursor += item.len() + 1;
            }
        }
    }
    out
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
///
/// 结果按字面化简（`jsp/../include` → `include`）：`read_dir` 之类的调用不保证能吃下带 `..`
/// 的路径，而 JSP 里的相对路径经常带 `../`。
pub fn resolve_include(page: &Path, target: &str) -> PathBuf {
    let joined = if let Some(rest) = target.strip_prefix('/') {
        match webapp_root(page) {
            Some(root) => root.join(rest),
            None => page.parent().unwrap_or(Path::new(".")).join(target),
        }
    } else {
        page.parent().unwrap_or(Path::new(".")).join(target)
    };
    normalize(&joined)
}

/// 按字面化简路径里的 `.` 和 `..`（不访问文件系统）。
pub fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 模板文本里的一个 URL 字面量（`src="/js/a.js?v=1"`、`${ctx}/x.css`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlLiteral {
    /// 引号里的整个值
    pub value: Range<usize>,
    /// 值里真正是本工程路径的那一段：去掉 `${...}` 前缀和 `?query` / `#frag`
    pub path: Range<usize>,
}

/// 模板文本里的所有 URL 字面量（引号里、以 `/` 开头的路径）。
pub fn url_literals(text: &str, regions: &[Region]) -> Vec<UrlLiteral> {
    let mut out = Vec::new();
    for span in template_spans(text, regions) {
        let chunk = &text[span.clone()];
        let bytes = chunk.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let quote = bytes[i];
            if quote != b'"' && quote != b'\'' {
                i += 1;
                continue;
            }
            // 只认"像属性值/JS 字符串开头"的引号：前面（跳过空白）是 `=`、`(`、`,`、`+`、`:`、`[`。
            // 否则散文里的撇号（`don't`）会让整段引号配对错位，把 `/>` 之类当成 URL。
            let open_at = span.start + i;
            let prev = text[span.start..open_at]
                .chars()
                .rev()
                .find(|c| !c.is_whitespace());
            if !matches!(prev, Some('=' | '(' | ',' | '+' | ':' | '[')) {
                i += 1;
                continue;
            }
            let value_start = span.start + i + 1;
            let Some(close) = text[value_start..span.end].find(quote as char) else {
                break;
            };
            let value_end = value_start + close;
            if let Some(path) = url_path_in(text, value_start..value_end, regions) {
                out.push(UrlLiteral {
                    value: value_start..value_end,
                    path,
                });
            }
            i += close + 2;
        }
    }
    out
}

/// 光标在某个 URL 字面量里时返回它。
pub fn url_literal_at(text: &str, regions: &[Region], offset: usize) -> Option<UrlLiteral> {
    url_literals(text, regions)
        .into_iter()
        .find(|literal| literal.path.start <= offset && offset <= literal.path.end)
}

/// 引号里的值 → 本工程路径：按 EL 把值切成字面段，取第一个以 `/` 开头的段，
/// 并截掉 `?query` / `#frag`。
fn url_path_in(text: &str, value: Range<usize>, regions: &[Region]) -> Option<Range<usize>> {
    let mut parts = Vec::new();
    let mut pos = value.start;
    for region in regions.iter().filter(|region| {
        region.kind == RegionKind::El
            && value.start <= region.range.start
            && region.range.end <= value.end
    }) {
        if region.range.start > pos {
            parts.push(pos..region.range.start);
        }
        pos = pos.max(region.range.end);
    }
    if pos < value.end {
        parts.push(pos..value.end);
    }
    for part in parts {
        // 截到第一个不可能出现在路径里的字符：`?query`、`#frag`，以及嵌在 JS 调用里时
        // 尾随的 `')`、`'; return false;` 之类
        let end = text[part.clone()]
            .find(|c: char| {
                matches!(
                    c,
                    '?' | '#'
                        | '\''
                        | '"'
                        | '('
                        | ')'
                        | ','
                        | ';'
                        | '<'
                        | '>'
                        | '{'
                        | '}'
                        | '|'
                        | '`'
                        | '\\'
                ) || c.is_whitespace()
            })
            .map_or(part.end, |index| part.start + index);
        let path = part.start..end;
        if text[path.clone()].starts_with('/') && path.len() > 1 {
            return Some(path);
        }
    }
    None
}

/// include 的两种写法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncludeKind {
    /// `<%@ include file="..." %>`：文本级拼接
    Static,
    /// `<jsp:include page="..." />`：运行时包含
    Runtime,
}

/// 光标的 include 目标：哪种 include、路径在原文里的字节范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeTarget {
    pub kind: IncludeKind,
    pub value: Range<usize>,
}

/// 光标落在 include 路径上时返回它（两种写法都认）。
pub fn include_target_at(text: &str, regions: &[Region], offset: usize) -> Option<IncludeTarget> {
    if let Some(value) = include_page_value_at(text, regions, offset) {
        return Some(IncludeTarget {
            kind: IncludeKind::Runtime,
            value,
        });
    }
    for region in regions
        .iter()
        .filter(|region| region.kind == RegionKind::Directive)
    {
        if !region.inner.contains(&offset) {
            continue;
        }
        let inner = &text[region.inner.clone()];
        // `<%@ page ... %>` 也有 `file` 之类的属性，先确认这是 include 指令
        if !inner.trim_start().starts_with("include") {
            continue;
        }
        let Some((start, end)) = attribute_value(inner, "file") else {
            continue;
        };
        let value = region.inner.start + start..region.inner.start + end;
        if value.start <= offset && offset <= value.end {
            return Some(IncludeTarget {
                kind: IncludeKind::Static,
                value,
            });
        }
    }
    None
}

/// 页面里所有 include 目标（`documentLink` 用）。
pub fn include_targets(text: &str, regions: &[Region]) -> Vec<IncludeTarget> {
    let mut out = Vec::new();
    // 静态 include：指令区域里的 `file` 属性（指令区域不在模板文本里）
    for region in regions
        .iter()
        .filter(|region| region.kind == RegionKind::Directive)
    {
        let inner = &text[region.inner.clone()];
        if !inner.trim_start().starts_with("include") {
            continue;
        }
        if let Some((start, end)) = attribute_value(inner, "file") {
            out.push(IncludeTarget {
                kind: IncludeKind::Static,
                value: region.inner.start + start..region.inner.start + end,
            });
        }
    }
    // 运行时 include：模板文本里的 `<jsp:include ... page="...">`
    for span in template_spans(text, regions) {
        let chunk = &text[span.clone()];
        let mut search = 0;
        while let Some(pos) = chunk[search..].find("<jsp:include") {
            let tag_start = span.start + search + pos;
            let Some(tag_len) = text[tag_start..].find('>') else {
                break;
            };
            let tag = &text[tag_start..tag_start + tag_len];
            if let Some((start, end)) = attribute_value(tag, "page") {
                out.push(IncludeTarget {
                    kind: IncludeKind::Runtime,
                    value: tag_start + start..tag_start + end,
                });
            }
            search += pos + tag_len.max(1);
            if search >= chunk.len() {
                break;
            }
        }
    }
    out
}

/// 光标落在 `<jsp:include page="...">` 的 `page` 属性值里时，返回这个值的字节范围。
///
/// 只看模板文本（Java 区域里的字符串不参与），这样补全只在这种上下文里触发。
pub fn include_page_value_at(
    text: &str,
    regions: &[Region],
    offset: usize,
) -> Option<Range<usize>> {
    for span in template_spans(text, regions) {
        if !(span.start..=span.end).contains(&offset) {
            continue;
        }
        let mut search_end = offset;
        while let Some(pos) = text[span.start..search_end].rfind("<jsp:include") {
            let tag_start = span.start + pos;
            let tag_end = tag_start + text[tag_start..].find('>')?;
            if tag_end >= offset {
                if let Some((start, end)) = attribute_value(&text[tag_start..tag_end], "page") {
                    let value = tag_start + start..tag_start + end;
                    if value.start <= offset && offset <= value.end {
                        return Some(value);
                    }
                }
            }
            search_end = tag_start;
        }
    }
    None
}

/// 标签里 `name="value"` 的 value 在 `tag` 内的字节范围。
fn attribute_value(tag: &str, name: &str) -> Option<(usize, usize)> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let name_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
        {
            i += 1;
        }
        if name_start == i {
            i += 1;
            continue;
        }
        let found = &tag[name_start..i];
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(quote) if *quote == b'"' || *quote == b'\'' => *quote,
            _ => continue,
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if found == name {
            return Some((value_start, i));
        }
        i += 1;
    }
    None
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
///
/// EL 区域算模板文本：`src="${ctx}/js/a.js"` 的引号必须能跨过 `${...}` 找到闭合引号，
/// `<jsp:include page="${ctx}/a.jsp">` 的属性值也一样。EL 只用于把 URL 切成字面段。
fn template_spans(text: &str, regions: &[Region]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut pos = 0;
    for region in regions
        .iter()
        .filter(|region| region.kind != RegionKind::El)
    {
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

/// 静态 include 闭包里的一个文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeFile {
    /// 规范化后的路径
    pub path: PathBuf,
    /// 文件内容（页面自己用的是编辑器里的文本）
    pub text: String,
}

/// 一个页面连同它的静态 include 闭包：可以看见的 import 和声明。
#[derive(Debug, Default, Clone)]
pub struct IncludeClosure {
    /// 参与闭包的文件（第一个是页面自己），按展开顺序
    pub files: Vec<IncludeFile>,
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
        text.to_owned(),
        0,
        MAX_INCLUDE_DEPTH,
        &mut visited,
        &mut closure,
    );
    closure
}

fn visit(
    path: PathBuf,
    text: String,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<PathBuf>,
    closure: &mut IncludeClosure,
) {
    let canonical = canonical_path(&path);
    if !visited.insert(canonical.clone()) {
        return;
    }
    let regions = scan(&text);
    for import in page_imports(&text, &regions) {
        if !closure.imports.contains(&import) {
            closure.imports.push(import);
        }
    }
    closure.declarations += regions
        .iter()
        .filter(|region| region.kind == RegionKind::Declaration)
        .count();
    closure.files.push(IncludeFile {
        path: canonical,
        text,
    });
    if depth >= max_depth {
        return;
    }
    let text = &closure.files.last().expect("pushed above").text;
    for target in static_includes(text, &regions) {
        let target = resolve_include(&path, &target);
        match read_page(&target) {
            Ok(included) => visit(target, included, depth + 1, max_depth, visited, closure),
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

/// 页面声明的编码标签：`<%@ page pageEncoding="GBK" %>`，或
/// `contentType="text/html;charset=GBK"`。只看开头的一小段（指令都在文件头）。
fn declared_encoding(bytes: &[u8]) -> Option<&str> {
    let head = &bytes[..bytes.len().min(4096)];
    let head = std::str::from_utf8(head).ok().or_else(|| {
        // 编码标签本身是 ASCII：非法字节处截断后再找一次
        let end = head.iter().position(|byte| *byte >= 0x80).unwrap_or(head.len());
        std::str::from_utf8(&head[..end]).ok()
    })?;
    let value_after = |needle: &str| -> Option<&str> {
        let start = head.find(needle)? + needle.len();
        let rest = &head[start..];
        // `pageEncoding="GBK"` 带引号，`charset=GBK` 不带：都从值本身开始读
        let rest = rest.trim_start_matches([' ', '"', '\'']);
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let label = &rest[..end];
        (!label.is_empty()).then_some(label)
    };
    value_after("pageEncoding=").or_else(|| value_after("charset="))
}

/// 按页面声明的编码解码。没有声明时按 UTF-8，非法字节替换而不是报错。
///
/// 用的是工作区里 `vfs` 已经在用的 `encoding_rs`：中文工程里 GBK 页面很常见，
/// 按 UTF-8 硬读会把整页变成替换字符，路径和位置就全错了。
pub fn decode_page(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    if let Some(encoding) = declared_encoding(bytes)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
    {
        if encoding != encoding_rs::UTF_8 {
            return encoding.decode(bytes).0.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// 读一个页面：按它自己声明的编码解码。
pub fn read_page(path: &Path) -> std::io::Result<String> {
    std::fs::read(path).map(|bytes| decode_page(&bytes))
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
    fn page_unit_parses_and_round_trips_positions() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("WEB-INF/jsp")).unwrap();
        let page = dir.join("WEB-INF/jsp/page.jsp");
        let text = "<%@ page import=\"a.B\" %>\n<% if (true) { %>\n<%= 1 + 1 %>\n<% } %>\n<script src=\"<%= Helper.src() %>\"></script>\n";
        std::fs::write(&page, text).unwrap();
        let unit = page_unit(&page, text);
        assert_eq!(unit.imports, ["a.B"]);
        let parse = syntax::ast::CompilationUnit::parse(&unit.source);
        assert!(
            parse.errors().is_empty(),
            "{:?}\n{}",
            parse.errors(),
            unit.source
        );

        // 每个 scriptlet / 表达式都能双向换算，并且合成源里原样复制了它的文本
        for region in scan(text)
            .iter()
            .filter(|region| matches!(region.kind, RegionKind::Scriptlet | RegionKind::Expression))
        {
            let inner = &text[region.inner.clone()];
            let (orig_line, orig_col) = line_col(text, region.inner.start);
            let (synth_line, synth_col) = unit
                .to_synthetic(orig_line, orig_col)
                .unwrap_or_else(|| panic!("无法换算 {orig_line}:{orig_col}"));
            let (_, file, back_line, back_col) = unit.to_original(synth_line, synth_col).unwrap();
            assert_eq!(file, canonical_path(&page));
            assert_eq!((back_line, back_col), (orig_line, orig_col));
            let offset = offset_of(&unit.source, synth_line, synth_col).unwrap();
            assert!(
                unit.source[offset..].starts_with(inner),
                "在 {synth_line}:{synth_col} 读不到 {inner:?}\n{}",
                unit.source
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_imports_map_to_their_import_lines() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-imports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page = dir.join("page.jsp");
        let text = "<%@ page contentType=\"text/html\" import=\"app.Helper, app.Other\" %>\n<% Helper.help(); %>\n";
        std::fs::write(&page, text).unwrap();
        let unit = page_unit(&page, text);
        assert!(
            unit.source.contains("import app.Helper;") && unit.source.contains("import app.Other;"),
            "{}",
            unit.source
        );
        // 指令里每个名字都能映射到它自己的 import 行，并能反算回来
        for name in ["app.Helper", "app.Other"] {
            let offset = text.find(name).unwrap();
            let (line, col) = line_col(text, offset);
            let (synth_line, synth_col) = unit.to_synthetic(line, col).expect("映射不到 import");
            assert!(
                unit.source[offset_of(&unit.source, synth_line, synth_col).unwrap()..]
                    .starts_with(name),
                "{}",
                unit.source
            );
            let (_, file, back_line, back_col) = unit.to_original(synth_line, synth_col).unwrap();
            assert_eq!(file, canonical_path(&page));
            assert_eq!((back_line, back_col), (line, col));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_unit_includes_declarations_from_included_files() {
        let dir = std::env::temp_dir().join(format!("ja-jsp-decls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("WEB-INF/jsp")).unwrap();
        std::fs::write(
            dir.join("WEB-INF/jsp/head.jsp"),
            "<%@ page import=\"a.B\" %>\n<%! int count = 1; %>\n",
        )
        .unwrap();
        let page = dir.join("WEB-INF/jsp/page.jsp");
        let text = "<%@ include file=\"head.jsp\" %>\n<% count++; %>\n";
        std::fs::write(&page, text).unwrap();
        let unit = page_unit(&page, text);
        assert_eq!(unit.imports, ["a.B"]);
        let decl = unit
            .blocks
            .iter()
            .find(|block| block.file.ends_with("head.jsp") && block.orig_first_line == 1)
            .expect("声明块");
        assert_eq!(decl.orig_first_line, 1);
        assert_eq!(decl.lines, 1);
        let parse = syntax::ast::CompilationUnit::parse(&unit.source);
        assert!(
            parse.errors().is_empty(),
            "{:?}\n{}",
            parse.errors(),
            unit.source
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_page_follows_the_declared_encoding() {
        // GBK 页面按 UTF-8 硬读会整页变成替换字符
        let page = "<%@ page pageEncoding=\"GBK\" %>\n<p>证书持有人</p>\n";
        let (encoded, _, _) = encoding_rs::GBK.encode(page);
        assert_eq!(decode_page(&encoded), page);
        // contentType 里声明 charset 也一样
        let page = "<%@ page contentType=\"text/html; charset=GBK\" %>\n<p>证书</p>\n";
        let (encoded, _, _) = encoding_rs::GBK.encode(page);
        assert_eq!(decode_page(&encoded), page);
        // 没有声明：按 UTF-8 读；非法字节替换而不是报错
        let plain = "<p>证书</p>\n";
        assert_eq!(decode_page(plain.as_bytes()), plain);
        assert_eq!(decode_page(&[0xff, 0xfe, b'a']), "\u{fffd}\u{fffd}a");
    }
}
