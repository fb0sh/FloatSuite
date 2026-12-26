//! Shared zero-dependency GFM Markdown parser used by both the AI sidebar (`views/markdown.rs`)
//! and the Markdown document viewer/editor (`views/markdown_doc.rs`).
//!
//! Preserves 1-based inclusive source line ranges (`start_line..=end_line`) on every block so the
//! document viewer can render gutter line numbers, fold headings, toggle checkboxes, and open
//! inline block editors, while providing full GFM tables, recursive blockquotes/alerts, unified
//! nested/mixed lists, streaming-safe fences, and a recursive inline AST (`MdInline`).

use std::borrow::Cow;

/// Maximum nesting depth for recursive blockquotes and inline formatting spans.
const MAX_PARSE_DEPTH: u8 = 8;

/// Column alignment in a GFM pipe table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    None,
    Left,
    Center,
    Right,
}

/// GitHub-style blockquote alert kind (`> [!NOTE]` etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdAlert {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl MdAlert {
    pub fn title(self) -> &'static str {
        match self {
            Self::Note => "Note",
            Self::Tip => "Tip",
            Self::Important => "Important",
            Self::Warning => "Warning",
            Self::Caution => "Caution",
        }
    }
}

/// Marker kind for an item in a unified nested/mixed list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdListKind {
    Bullet,
    Ordered(String),
}

/// One list item carrying its 1-based source line, indentation level, marker kind, and optional
/// GFM task checkbox state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdListItem {
    pub start_line: usize,
    pub indent_level: u8,
    pub kind: MdListKind,
    pub checked: Option<bool>,
    pub text: String,
}

/// Parsed GFM Markdown block node with 1-based inclusive source line numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedBlock {
    Heading {
        level: u8,
        text: String,
        slug: String,
        start_line: usize,
        end_line: usize,
    },
    Paragraph {
        text: String,
        start_line: usize,
        end_line: usize,
    },
    Table {
        aligns: Vec<TableAlign>,
        header_line: usize,
        header: Vec<String>,
        rows: Vec<(usize, Vec<String>)>,
        start_line: usize,
        end_line: usize,
    },
    List {
        items: Vec<MdListItem>,
        start_line: usize,
        end_line: usize,
    },
    Blockquote {
        alert: Option<MdAlert>,
        lines: Vec<String>,
        blocks: Vec<ParsedBlock>,
        start_line: usize,
        end_line: usize,
    },
    CodeBlock {
        lang: String,
        code: String,
        closed: bool,
        plugin_file: Option<String>,
        start_line: usize,
        end_line: usize,
    },
    Rule {
        start_line: usize,
    },
}

/// Recursive inline Markdown AST node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdInline<'a> {
    Text(Cow<'a, str>),
    Bold(Vec<MdInline<'a>>),
    Italic(Vec<MdInline<'a>>),
    Strike(Vec<MdInline<'a>>),
    Code(&'a str),
    Link {
        children: Vec<MdInline<'a>>,
        url: &'a str,
    },
    Image {
        alt: &'a str,
        url: &'a str,
    },
}

/// Generates a GitHub/Winc-compatible anchor slug for a heading.
pub fn heading_slug(text: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Detects whether a fenced code block represents a saveable FloatSuite `.plugin/` bundle entry
/// and returns its normalized `<name>.plugin` bundle name.
pub fn detect_plugin_file(lang: &str, code: &str) -> Option<String> {
    let l = lang.trim().to_ascii_lowercase();
    let is_js = matches!(l.as_str(), "js" | "javascript" | "mjs" | "plugin" | "");
    if !is_js {
        return None;
    }
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    if let Some(rest) = first_line
        .strip_prefix("// plugin:")
        .or_else(|| first_line.strip_prefix("//plugin:"))
    {
        let raw = rest
            .trim()
            .trim_end_matches("/index.js")
            .trim_end_matches("\\index.js")
            .trim_end_matches("/plugin.js")
            .trim_end_matches("\\plugin.js");
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        if !base.is_empty() {
            let stem = base
                .strip_suffix(".plugin")
                .or_else(|| base.strip_suffix(".PLUGIN"))
                .or_else(|| base.strip_suffix(".js"))
                .or_else(|| base.strip_suffix(".JS"))
                .unwrap_or(base)
                .trim();
            if !stem.is_empty() {
                return Some(format!("{stem}.plugin"));
            }
        }
    }
    if trimmed.contains("export const manifest") || trimmed.contains("export function render(") {
        return Some("ai-plugin.plugin".to_owned());
    }
    None
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let stripped: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if stripped.len() < 3 {
        return false;
    }
    let first = stripped.as_bytes()[0];
    matches!(first, b'-' | b'*' | b'_') && stripped.bytes().all(|b| b == first)
}

fn parse_atx_heading(trimmed: &str) -> Option<(u8, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let body = rest.trim();
    // Strip optional closing `#` run only when preceded by whitespace (keeps `# C#` intact).
    let stripped = if let Some(no_hashes) = body.strip_suffix('#') {
        let without_run = no_hashes.trim_end_matches('#');
        if without_run.is_empty() || without_run.ends_with([' ', '\t']) {
            without_run.trim_end()
        } else {
            body
        }
    } else {
        body
    };
    Some((hashes as u8, stripped.to_owned()))
}

fn parse_fence_open(trimmed: &str) -> Option<(u8, usize, String)> {
    let bytes = trimmed.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let fence_len = bytes.iter().take_while(|&&b| b == first).count();
    if fence_len < 3 {
        return None;
    }
    let info = &trimmed[fence_len..];
    // Backtick fence info strings cannot contain backticks (CommonMark §4.5); prevents inline
    // triple-backtick code spans from opening a fenced block.
    if first == b'`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_owned();
    Some((first, fence_len, lang))
}

fn is_fence_close(trimmed: &str, fence_char: u8, fence_len: usize) -> bool {
    let close_len = trimmed.bytes().take_while(|&b| b == fence_char).count();
    close_len >= fence_len && trimmed[close_len..].trim().is_empty()
}

/// Finds the end byte index (exclusive) of a multi-backtick code span starting at `start`
/// (where `text.as_bytes()[start] == b'`'`). Returns `(ticks, close_tick_start)` if closed.
fn find_code_span_close(text: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let ticks = bytes[start..].iter().take_while(|&&b| b == b'`').count();
    if ticks == 0 {
        return None;
    }
    let mut pos = start + ticks;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let run = bytes[pos..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return Some((ticks, pos));
            }
            pos += run;
        } else {
            pos += 1;
        }
    }
    None
}

/// Splits a GFM pipe-table row into trimmed cells.
///
/// Correctly handles:
/// - Escaped pipes (`\|`) vs escaped backslashes before a pipe (`\\|`)
/// - Trailing escaped pipes (`| a \|`) vs trailing unescaped pipes (`| a \\|`)
/// - Multi-backtick inline code spans containing pipes (`` ``a|b`` ``, `` `a|b` ``)
pub fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = if let Some(before_pipe) = inner.strip_suffix('|') {
        let trailing_backslashes = before_pipe
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if trailing_backslashes % 2 == 0 {
            before_pipe
        } else {
            inner
        }
    } else {
        inner
    };

    let bytes = inner.as_bytes();
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some((ticks, close)) = find_code_span_close(inner, i) {
                let end = close + ticks;
                cur.push_str(&inner[i..end]);
                i = end;
                continue;
            }
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            cur.push_str(&inner[i..i + ticks]);
            i += ticks;
            continue;
        }

        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'|' => {
                    cur.push('|');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    // Keep `\\` intact for inline escape processing, and advance past both so a
                    // following `|` acts as an unescaped cell separator.
                    cur.push_str("\\\\");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        if bytes[i] == b'|' {
            cells.push(cur.trim().to_owned());
            cur.clear();
            i += 1;
            continue;
        }

        let ch_len = inner[i..].chars().next().map_or(1, char::len_utf8);
        cur.push_str(&inner[i..i + ch_len]);
        i += ch_len;
    }

    cells.push(cur.trim().to_owned());
    cells
}

/// Parses a GFM table delimiter row (`| - | :-- | :---: | --: |`), accepting 1+ dashes per cell.
pub fn parse_table_delimiter(line: &str) -> Option<Vec<TableAlign>> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('-') {
        return None;
    }
    let cells = split_table_cells(trimmed);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let s = cell.trim();
        if s.is_empty() {
            return None;
        }
        let (left, rest) = match s.strip_prefix(':') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (right, core) = match rest.strip_suffix(':') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left, right) {
            (true, true) => TableAlign::Center,
            (true, false) => TableAlign::Left,
            (false, true) => TableAlign::Right,
            (false, false) => TableAlign::None,
        };
        aligns.push(align);
    }
    Some(aligns)
}

/// Checks whether `(header_line, delim_line)` starts a valid GFM pipe table with matching column
/// counts. Rejects non-tables like `foo | bar\n---` (header has 2 columns, delimiter has 1).
fn match_table_header(header_line: &str, delim_line: &str) -> Option<(Vec<String>, Vec<TableAlign>)> {
    let ht = header_line.trim();
    let dt = delim_line.trim();
    if !ht.contains('|') {
        return None;
    }
    let aligns = parse_table_delimiter(dt)?;
    let header = split_table_cells(header_line);
    if header.is_empty() || header.len() != aligns.len() {
        return None;
    }
    // Single-column tables must have a pipe in the delimiter row too (so `| foo |\n---` stays a
    // thematic rule / paragraph unless written `| foo |\n| - |`).
    if header.len() == 1 && !dt.contains('|') {
        return None;
    }
    Some((header, aligns))
}

fn leading_indent_level(line: &str) -> u8 {
    let mut spaces = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => spaces += 1,
            '\t' => spaces += 2,
            _ => break,
        }
    }
    (spaces / 2).min(4) as u8
}

fn parse_bullet_line(line: &str) -> Option<(u8, Option<bool>, String)> {
    let indent = leading_indent_level(line);
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| trimmed.strip_prefix("-\t"))
        .or_else(|| trimmed.strip_prefix("*\t"))
        .or_else(|| trimmed.strip_prefix("+\t"))?;
    if let Some(after) = rest
        .strip_prefix("[ ] ")
        .or_else(|| rest.strip_prefix("[ ]\t"))
    {
        return Some((indent, Some(false), after.trim().to_owned()));
    }
    if rest == "[ ]" {
        return Some((indent, Some(false), String::new()));
    }
    if let Some(after) = rest
        .strip_prefix("[x] ")
        .or_else(|| rest.strip_prefix("[X] "))
        .or_else(|| rest.strip_prefix("[x]\t"))
        .or_else(|| rest.strip_prefix("[X]\t"))
    {
        return Some((indent, Some(true), after.trim().to_owned()));
    }
    if rest == "[x]" || rest == "[X]" {
        return Some((indent, Some(true), String::new()));
    }
    Some((indent, None, rest.trim().to_owned()))
}

fn parse_ordered_line(line: &str) -> Option<(u8, String, String)> {
    let indent = leading_indent_level(line);
    let trimmed = line.trim_start();
    let bytes = trimmed.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 9 || digits + 1 >= bytes.len() {
        return None;
    }
    let sep = bytes[digits];
    if sep != b'.' && sep != b')' {
        return None;
    }
    let after = bytes[digits + 1];
    if after != b' ' && after != b'\t' {
        return None;
    }
    let marker = &trimmed[..=digits];
    let text = trimmed[digits + 2..].trim().to_owned();
    Some((indent, marker.to_owned(), text))
}

fn parse_list_item(line: &str, line_no: usize) -> Option<MdListItem> {
    if let Some((indent_level, checked, text)) = parse_bullet_line(line) {
        return Some(MdListItem {
            start_line: line_no,
            indent_level,
            kind: MdListKind::Bullet,
            checked,
            text,
        });
    }
    if let Some((indent_level, marker, text)) = parse_ordered_line(line) {
        return Some(MdListItem {
            start_line: line_no,
            indent_level,
            kind: MdListKind::Ordered(marker),
            checked: None,
            text,
        });
    }
    None
}

fn parse_alert_marker(line: &str) -> Option<MdAlert> {
    match line.trim().to_ascii_uppercase().as_str() {
        "[!NOTE]" => Some(MdAlert::Note),
        "[!TIP]" => Some(MdAlert::Tip),
        "[!IMPORTANT]" => Some(MdAlert::Important),
        "[!WARNING]" => Some(MdAlert::Warning),
        "[!CAUTION]" => Some(MdAlert::Caution),
        _ => None,
    }
}

/// Parses a Markdown source string into structured GFM blocks with 1-based source line numbers.
pub fn parse_gfm_blocks(src: &str) -> Vec<ParsedBlock> {
    parse_gfm_blocks_inner(src, 1, 0)
}

fn parse_gfm_blocks_inner(src: &str, line_offset: usize, depth: u8) -> Vec<ParsedBlock> {
    let lines: Vec<&str> = src.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Skip HTML comment blocks (`<!-- ... -->`) cleanly.
        if trimmed.starts_with("<!--") {
            while i < lines.len() {
                if lines[i].contains("-->") {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Fenced code block (``` / ~~~ / 4+ ticks; streaming unclosed fences set `closed = false`)
        if let Some((fence_char, fence_len, lang)) = parse_fence_open(trimmed) {
            let start_line = line_offset + i;
            i += 1;
            let mut code_lines = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                if is_fence_close(lines[i].trim(), fence_char, fence_len) {
                    i += 1;
                    closed = true;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            let end_line = line_offset + i.saturating_sub(1);
            let code = code_lines.join("\n");
            let plugin_file = detect_plugin_file(&lang, &code);
            blocks.push(ParsedBlock::CodeBlock {
                lang,
                code,
                closed,
                plugin_file,
                start_line,
                end_line: end_line.max(start_line),
            });
            continue;
        }

        // ATX Heading (H1..H6)
        if let Some((level, text)) = parse_atx_heading(trimmed) {
            let slug = heading_slug(&text);
            let start_line = line_offset + i;
            i += 1;
            blocks.push(ParsedBlock::Heading {
                level,
                text,
                slug,
                start_line,
                end_line: start_line,
            });
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            blocks.push(ParsedBlock::Rule {
                start_line: line_offset + i,
            });
            i += 1;
            continue;
        }

        // GFM Pipe Table: header row + matching delimiter row
        if i + 1 < lines.len()
            && let Some((header, aligns)) = match_table_header(line, lines[i + 1])
        {
            let header_line = line_offset + i;
            let cols = header.len();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let rt = lines[i].trim();
                if rt.is_empty()
                    || !rt.contains('|')
                    || parse_fence_open(rt).is_some()
                    || parse_atx_heading(rt).is_some()
                    || rt.starts_with('>')
                    || rt.starts_with("<!--")
                    || is_horizontal_rule(rt)
                {
                    break;
                }
                let mut cells = split_table_cells(lines[i]);
                cells.resize(cols, String::new());
                rows.push((line_offset + i, cells));
                i += 1;
            }
            let end_line = line_offset + i.saturating_sub(1);
            blocks.push(ParsedBlock::Table {
                aligns,
                header_line,
                header,
                rows,
                start_line: header_line,
                end_line: end_line.max(header_line),
            });
            continue;
        }

        // Blockquote / GitHub Alert (recursive)
        if trimmed.starts_with('>') {
            let start_line = line_offset + i;
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let q = lines[i].trim_start();
                if let Some(rest) = q.strip_prefix('>') {
                    // Strip at most one leading space after `>` so nested list/code indentation
                    // inside the blockquote is preserved!
                    let stripped = rest.strip_prefix(' ').unwrap_or(rest);
                    quote_lines.push(stripped.to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            let end_line = line_offset + i.saturating_sub(1);
            let mut alert = None;
            let mut inner_offset = start_line;
            if let Some(first) = quote_lines.first()
                && let Some(kind) = parse_alert_marker(first)
            {
                alert = Some(kind);
                quote_lines.remove(0);
                inner_offset += 1;
            }
            let inner_blocks = if depth < MAX_PARSE_DEPTH && !quote_lines.is_empty() {
                let joined = quote_lines.join("\n");
                parse_gfm_blocks_inner(&joined, inner_offset, depth + 1)
            } else if !quote_lines.is_empty() {
                vec![ParsedBlock::Paragraph {
                    text: quote_lines.join("\n"),
                    start_line: inner_offset,
                    end_line: end_line.max(inner_offset),
                }]
            } else {
                Vec::new()
            };
            blocks.push(ParsedBlock::Blockquote {
                alert,
                lines: quote_lines,
                blocks: inner_blocks,
                start_line,
                end_line: end_line.max(start_line),
            });
            continue;
        }

        // Unified nested/mixed list (`-`/`*`/`+`, `1.`/`1)`, task checkboxes, continuations)
        if parse_list_item(line, line_offset + i).is_some() {
            let start_line = line_offset + i;
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(item) = parse_list_item(lines[i], line_offset + i) {
                    items.push(item);
                    i += 1;
                } else if !lines[i].trim().is_empty()
                    && (lines[i].starts_with("  ") || lines[i].starts_with('\t'))
                    && parse_fence_open(lines[i].trim()).is_none()
                    && parse_atx_heading(lines[i].trim()).is_none()
                    && !lines[i].trim_start().starts_with('>')
                    && !is_horizontal_rule(lines[i].trim())
                {
                    if let Some(last) = items.last_mut() {
                        if !last.text.is_empty() {
                            last.text.push(' ');
                        }
                        last.text.push_str(lines[i].trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let end_line = line_offset + i.saturating_sub(1);
            blocks.push(ParsedBlock::List {
                items,
                start_line,
                end_line: end_line.max(start_line),
            });
            continue;
        }

        // Paragraph: collect contiguous lines until a block boundary
        let start_line = line_offset + i;
        let mut para_lines = vec![line.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || nt.starts_with("<!--")
                || parse_fence_open(nt).is_some()
                || parse_atx_heading(nt).is_some()
                || nt.starts_with('>')
                || parse_list_item(next, line_offset + i).is_some()
                || is_horizontal_rule(nt)
                || (i + 1 < lines.len() && match_table_header(next, lines[i + 1]).is_some())
            {
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        let end_line = line_offset + i.saturating_sub(1);
        blocks.push(ParsedBlock::Paragraph {
            text: para_lines.join("\n"),
            start_line,
            end_line: end_line.max(start_line),
        });
    }

    blocks
}

// ---------------------------------------------------------------------------
// Recursive Inline Markdown Parser
// ---------------------------------------------------------------------------

fn is_escapable_ascii_punct(b: u8) -> bool {
    matches!(
        b,
        b'\\' | b'`' | b'*' | b'_' | b'{' | b'}' | b'[' | b']' | b'(' | b')' | b'#' | b'+'
            | b'-' | b'.' | b'!' | b'|' | b'~' | b'>' | b'<'
    )
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn push_text<'a>(out: &mut Vec<MdInline<'a>>, slice: &'a str) {
    if !slice.is_empty() {
        out.push(MdInline::Text(Cow::Borrowed(slice)));
    }
}

fn find_balanced_bracket_end(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            b'`' => {
                if let Some((ticks, close)) = find_code_span_close(text, i) {
                    i = close + ticks;
                    continue;
                }
                let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += ticks;
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Finds the closing `)` of a Markdown link destination starting right after `(`.
/// Supports balanced nested parentheses (`HTTP_(protocol)`) and `<angle-bracketed>` URLs.
fn find_balanced_url_end(text: &str, from: usize) -> Option<(usize, &'static str, bool)> {
    let bytes = text.as_bytes();
    if from < bytes.len() && bytes[from] == b'<' {
        // Angle-bracketed destination `<...>` followed by `)`
        if let Some(rel_gt) = text[from + 1..].find('>') {
            let gt = from + 1 + rel_gt;
            if gt + 1 < bytes.len() && bytes[gt + 1] == b')' {
                return Some((gt + 1, "", true));
            }
        }
    }
    let mut i = from;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return Some((i, "", false));
                }
                depth -= 1;
            }
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn has_valid_inner_edges(inner: &str) -> bool {
    !inner.is_empty()
        && !inner.starts_with([' ', '\t'])
        && !inner.ends_with([' ', '\t'])
}

/// Counts unescaped standalone single `*` tokens inside `slice` (ignoring code spans and `**`).
fn count_standalone_stars(slice: &str) -> usize {
    let bytes = slice.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            if let Some((ticks, close)) = find_code_span_close(slice, i) {
                i = close + ticks;
                continue;
            }
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            continue;
        }
        if bytes[i] == b'*' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'*').count();
            if run == 1 {
                count += 1;
            }
            i += run;
            continue;
        }
        i += 1;
    }
    count
}

/// Finds closing `delim` (`***`, `**`, `__`, `~~`) skipping escapes and inline code spans.
fn find_closing_multi_delim(
    text: &str,
    from: usize,
    ch: u8,
    len: usize,
    word_boundary_after: bool,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            if let Some((ticks, close)) = find_code_span_close(text, i) {
                i = close + ticks;
                continue;
            }
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            continue;
        }
        if bytes[i] == ch {
            let run = bytes[i..].iter().take_while(|&&b| b == ch).count();
            if run >= len {
                // For `**bold *italic***`, a trailing `***` closes inner `*` first and then `**`.
                let close_pos = if ch == b'*'
                    && len == 2
                    && run == 3
                    && count_standalone_stars(&text[from..i]) % 2 == 1
                {
                    i + 1
                } else {
                    i
                };
                let after_idx = close_pos + len;
                let boundary_ok = !word_boundary_after
                    || after_idx >= bytes.len()
                    || !is_ascii_word_byte(bytes[after_idx]);
                if boundary_ok && has_valid_inner_edges(&text[from..close_pos]) {
                    return Some(close_pos);
                }
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

/// Finds closing single-char emphasis delimiter (`*` or `_`), skipping code spans, escapes, and
/// nested double-delimiters (`*italic **bold***`).
fn find_closing_single_delim(
    text: &str,
    from: usize,
    ch: u8,
    word_boundary_after: bool,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut in_double = false;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            if let Some((ticks, close)) = find_code_span_close(text, i) {
                i = close + ticks;
                continue;
            }
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            continue;
        }
        if bytes[i] == ch {
            let run = bytes[i..].iter().take_while(|&&b| b == ch).count();
            if run == 1 && !in_double {
                let after_idx = i + 1;
                let boundary_ok = !word_boundary_after
                    || after_idx >= bytes.len()
                    || !is_ascii_word_byte(bytes[after_idx]);
                if boundary_ok && has_valid_inner_edges(&text[from..i]) {
                    return Some(i);
                }
            } else if run == 2 {
                in_double = !in_double;
            } else if run == 3 && in_double {
                // `*italic **bold***`: first 2 close `**`, 3rd closes `*`.
                let close_pos = i + 2;
                let after_idx = close_pos + 1;
                let boundary_ok = !word_boundary_after
                    || after_idx >= bytes.len()
                    || !is_ascii_word_byte(bytes[after_idx]);
                if boundary_ok && has_valid_inner_edges(&text[from..close_pos]) {
                    return Some(close_pos);
                }
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

fn scan_bare_autolink(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let scheme_len = if rest.starts_with("https://") {
        8
    } else if rest.starts_with("http://") {
        7
    } else {
        return None;
    };
    if start > 0 {
        let prev = text.as_bytes()[start - 1];
        if prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'/' | b'(' | b'=') {
            return None;
        }
    }
    let mut end = start + scheme_len;
    for (rel, ch) in text[end..].char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>'
                    | '"'
                    | '\''
                    | '，'
                    | '。'
                    | '）'
                    | '（'
                    | '】'
                    | '【'
                    | '」'
                    | '「'
                    | '；'
                    | '：'
                    | '、'
                    | '？'
                    | '！'
            )
        {
            end = start + scheme_len + rel;
            break;
        }
        end = start + scheme_len + rel + ch.len_utf8();
    }

    // Trim trailing sentence punctuation and unmatched closing brackets/parens.
    while end > start + scheme_len {
        let url = &text[start..end];
        let last = url.as_bytes()[url.len() - 1];
        let strip = match last {
            b'.' | b',' | b';' | b':' | b'!' | b'?' => true,
            b')' => {
                let opens = url.bytes().filter(|&b| b == b'(').count();
                let closes = url.bytes().filter(|&b| b == b')').count();
                closes > opens
            }
            b']' => {
                let opens = url.bytes().filter(|&b| b == b'[').count();
                let closes = url.bytes().filter(|&b| b == b']').count();
                closes > opens
            }
            b'}' => {
                let opens = url.bytes().filter(|&b| b == b'{').count();
                let closes = url.bytes().filter(|&b| b == b'}').count();
                closes > opens
            }
            _ => false,
        };
        if strip {
            end -= 1;
        } else {
            break;
        }
    }

    if end <= start + scheme_len {
        return None;
    }
    Some(end)
}

/// Parses inline Markdown into a recursive `MdInline` AST.
pub fn parse_inlines<'a>(text: &'a str) -> Vec<MdInline<'a>> {
    parse_inlines_depth(text, 0)
}

fn parse_inlines_depth<'a>(text: &'a str, depth: u8) -> Vec<MdInline<'a>> {
    if text.is_empty() {
        return Vec::new();
    }
    if depth >= MAX_PARSE_DEPTH {
        return vec![MdInline::Text(Cow::Borrowed(text))];
    }

    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut plain_start = 0;

    while i < bytes.len() {
        // 1) Backslash escape of ASCII punctuation (`\*`, `` \` ``, `\|`, `\\`, ...)
        if bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && is_escapable_ascii_punct(bytes[i + 1])
        {
            push_text(&mut out, &text[plain_start..i]);
            push_text(&mut out, &text[i + 1..i + 2]);
            i += 2;
            plain_start = i;
            continue;
        }

        // 2) Multi-backtick inline code span (`...`, ``a `b` c``)
        if bytes[i] == b'`' {
            if let Some((ticks, close)) = find_code_span_close(text, i) {
                let mut inner = &text[i + ticks..close];
                if inner.len() >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.bytes().any(|b| b != b' ')
                {
                    inner = &inner[1..inner.len() - 1];
                }
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Code(inner));
                i = close + ticks;
                plain_start = i;
                continue;
            }
            // Unclosed backtick run (e.g. streaming): emit verbatim and advance past run
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            continue;
        }

        // 3) Image: `![alt](url)`
        if bytes[i] == b'!'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'['
            && let Some(close_br) = find_balanced_bracket_end(text, i + 2)
            && close_br + 1 < bytes.len()
            && bytes[close_br + 1] == b'('
            && let Some((close_paren, _, angle)) = find_balanced_url_end(text, close_br + 2)
        {
            let alt = &text[i + 2..close_br];
            let raw_url = &text[close_br + 2..close_paren];
            let url = if angle && raw_url.len() >= 2 {
                &raw_url[1..raw_url.len() - 1]
            } else {
                raw_url.trim()
            };
            push_text(&mut out, &text[plain_start..i]);
            out.push(MdInline::Image { alt, url });
            i = close_paren + 1;
            plain_start = i;
            continue;
        }

        // 4) Link: `[label](url)` with recursive inline parsing inside `label`
        if bytes[i] == b'['
            && let Some(close_br) = find_balanced_bracket_end(text, i + 1)
            && close_br + 1 < bytes.len()
            && bytes[close_br + 1] == b'('
            && let Some((close_paren, _, angle)) = find_balanced_url_end(text, close_br + 2)
        {
            let raw_label = &text[i + 1..close_br];
            let raw_url = &text[close_br + 2..close_paren];
            let url = if angle && raw_url.len() >= 2 {
                &raw_url[1..raw_url.len() - 1]
            } else {
                raw_url.trim()
            };
            push_text(&mut out, &text[plain_start..i]);
            let children = parse_inlines_depth(raw_label, depth + 1);
            out.push(MdInline::Link { children, url });
            i = close_paren + 1;
            plain_start = i;
            continue;
        }

        // 5) Angle-bracket autolink `<https://...>` / `<http://...>`
        if bytes[i] == b'<'
            && (text[i + 1..].starts_with("https://") || text[i + 1..].starts_with("http://"))
            && let Some(rel_gt) = text[i + 1..].find('>')
        {
            let url = &text[i + 1..i + 1 + rel_gt];
            if !url.chars().any(char::is_whitespace) {
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Link {
                    children: vec![MdInline::Text(Cow::Borrowed(url))],
                    url,
                });
                i = i + 2 + rel_gt;
                plain_start = i;
                continue;
            }
        }

        // 6) Bare `https://` / `http://` autolink
        if bytes[i] == b'h'
            && let Some(end) = scan_bare_autolink(text, i)
        {
            let url = &text[i..end];
            push_text(&mut out, &text[plain_start..i]);
            out.push(MdInline::Link {
                children: vec![MdInline::Text(Cow::Borrowed(url))],
                url,
            });
            i = end;
            plain_start = i;
            continue;
        }

        // 7) Asterisk emphasis (`***`, `**`, `*`) — CJK-friendly!
        if bytes[i] == b'*' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'*').count();
            if run >= 3
                && let Some(close) = find_closing_multi_delim(text, i + 3, b'*', 3, false)
            {
                let inner = &text[i + 3..close];
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Bold(vec![MdInline::Italic(
                    parse_inlines_depth(inner, depth + 1),
                )]));
                i = close + 3;
                plain_start = i;
                continue;
            }
            if run >= 2
                && let Some(close) = find_closing_multi_delim(text, i + 2, b'*', 2, false)
            {
                let inner = &text[i + 2..close];
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Bold(parse_inlines_depth(inner, depth + 1)));
                i = close + 2;
                plain_start = i;
                continue;
            }
            if run == 1
                && let Some(close) = find_closing_single_delim(text, i + 1, b'*', false)
            {
                let inner = &text[i + 1..close];
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Italic(parse_inlines_depth(inner, depth + 1)));
                i = close + 1;
                plain_start = i;
                continue;
            }
            // Unclosed run of `*`: treat as literal text and skip whole run
            i += run;
            continue;
        }

        // 8) Underscore emphasis (`___`, `__`, `_`) with ASCII word-boundary guard
        //    so `foo_bar_baz` and `my__var__name` remain plain text!
        if bytes[i] == b'_' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'_').count();
            let prev_is_word = i > 0 && is_ascii_word_byte(bytes[i - 1]);
            if !prev_is_word {
                if run >= 3
                    && let Some(close) = find_closing_multi_delim(text, i + 3, b'_', 3, true)
                {
                    let inner = &text[i + 3..close];
                    push_text(&mut out, &text[plain_start..i]);
                    out.push(MdInline::Bold(vec![MdInline::Italic(
                        parse_inlines_depth(inner, depth + 1),
                    )]));
                    i = close + 3;
                    plain_start = i;
                    continue;
                }
                if run >= 2
                    && let Some(close) = find_closing_multi_delim(text, i + 2, b'_', 2, true)
                {
                    let inner = &text[i + 2..close];
                    push_text(&mut out, &text[plain_start..i]);
                    out.push(MdInline::Bold(parse_inlines_depth(inner, depth + 1)));
                    i = close + 2;
                    plain_start = i;
                    continue;
                }
                if run == 1
                    && let Some(close) = find_closing_single_delim(text, i + 1, b'_', true)
                {
                    let inner = &text[i + 1..close];
                    push_text(&mut out, &text[plain_start..i]);
                    out.push(MdInline::Italic(parse_inlines_depth(inner, depth + 1)));
                    i = close + 1;
                    plain_start = i;
                    continue;
                }
            }
            i += run;
            continue;
        }

        // 9) Strikethrough (`~~...~~`) — CJK-friendly
        if bytes[i] == b'~' && i + 1 < bytes.len() && bytes[i + 1] == b'~' {
            if let Some(close) = find_closing_multi_delim(text, i + 2, b'~', 2, false) {
                let inner = &text[i + 2..close];
                push_text(&mut out, &text[plain_start..i]);
                out.push(MdInline::Strike(parse_inlines_depth(inner, depth + 1)));
                i = close + 2;
                plain_start = i;
                continue;
            }
            let run = bytes[i..].iter().take_while(|&&b| b == b'~').count();
            i += run;
            continue;
        }

        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    push_text(&mut out, &text[plain_start..bytes.len()]);
    out
}

/// Flattens an inline Markdown string to plain visible text (for TOC labels & column width
/// estimation).
pub fn plain_inline_text(text: &str) -> String {
    fn collect(nodes: &[MdInline<'_>], out: &mut String) {
        for node in nodes {
            match node {
                MdInline::Text(s) => out.push_str(s),
                MdInline::Code(s) => out.push_str(s),
                MdInline::Bold(children)
                | MdInline::Italic(children)
                | MdInline::Strike(children)
                | MdInline::Link { children, .. } => collect(children, out),
                MdInline::Image { alt, url } => {
                    if !alt.is_empty() {
                        out.push_str(alt);
                    } else {
                        out.push_str(url);
                    }
                }
            }
        }
    }
    let nodes = parse_inlines(text);
    let mut out = String::new();
    collect(&nodes, &mut out);
    out
}
