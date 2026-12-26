//! Winc-style Markdown document viewer & editor (`Source | Split | Preview`).
//!
//! Styled directly after Winc's `winc-typeset` + `view/preview/markdown`:
//! - Seamless full-bleed editor background (`#FFFFFF` light / `#181C23` dark)
//! - Centered reading column (`max_w = 820px`) with subtle right-aligned 1-based source line
//!   numbers in the left gutter and collapsible heading chevrons (`▾` / `▸`)
//! - Far-left floating TOC indicator bars (current section highlighted in accent blue) that open
//!   an interactive floating outline card on click
//! - Exact Winc typography scale (H1 2x + hairline rule, H2 1.5x + hairline rule, H3 1.25x,
//!   1.5x body line-height, rounded inline code pills, clickable blue monospaced link pills for
//!   `` [`path`](url) ``)
//! - Winc tables: 6px rounded outer frame, shaded rounded header row, subtle horizontal row
//!   dividers with zero vertical column lines, proportional column widths, and per-row line numbers
//! - Double-click any heading/paragraph/blockquote/list block in Preview mode to edit its source
//!   lines inline, or toggle checkboxes directly in place; use `Split` mode for side-by-side live
//!   editing with a draggable splitter.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{Color, CursorIcon, FontWeight, IconName, Key, KeyCode, Rect, Scrollbar, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::clipboard::Clipboard;
use crate::state::{EditorSnapshot, FileTabState, MarkdownViewMode};
use crate::views::file_editor::{ContentFingerprint, EditorCanvasOutcome, show_code_canvas};
use crate::views::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use crate::views::with_chrome_icons;

/// Base reading font size (logical px), matching Winc's 16/13 body scale on 13px editor text.
const BODY_SIZE: f32 = 15.0;
/// Centered reading column max width (logical px).
const READING_MAX_W: f32 = 820.0;
/// Left source line-number / fold chevron gutter width (logical px).
const GUTTER_W: f32 = 34.0;
/// Gap between gutter and reading column.
const GUTTER_GAP: f32 = 14.0;

/// Visual color palette derived directly from Winc's `winc-typeset::Colors::new`.
#[derive(Debug, Clone, Copy)]
struct WincMdColors {
    bg: Color,
    text: Color,
    muted: Color,
    dim: Color,
    accent: Color,
    border: Color,
    code_inline: Color,
    code_block: Color,
    table_head: Color,
    table_frame: Color,
    table_line: Color,
    is_dark: bool,
}

impl WincMdColors {
    fn from_theme(t: &cpui::Theme) -> Self {
        let is_dark = t.is_dark();
        let bg = if is_dark {
            Color::hex(0x181c23)
        } else {
            Color::hex(0xffffff)
        };
        let text = t.foreground;
        let muted = t.muted_foreground;
        let dim = text.alpha(if is_dark { 0.34 } else { 0.36 });
        let accent = t.accent;
        Self {
            bg,
            text,
            muted,
            dim,
            accent,
            border: text.alpha(if is_dark { 0.20 } else { 0.14 }),
            code_inline: text.alpha(if is_dark { 0.12 } else { 0.075 }),
            code_block: text.alpha(if is_dark { 0.055 } else { 0.04 }),
            table_head: text.alpha(if is_dark { 0.06 } else { 0.04 }),
            table_frame: text.alpha(if is_dark { 0.14 } else { 0.11 }),
            table_line: text.alpha(if is_dark { 0.09 } else { 0.07 }),
            is_dark,
        }
    }

    fn alert_color(&self, alert: MdAlert) -> Color {
        let (light, night) = match alert {
            MdAlert::Note => (0x0969da, 0x4493f8),
            MdAlert::Tip => (0x1a7f37, 0x3fb950),
            MdAlert::Important => (0x8250df, 0xab7df8),
            MdAlert::Warning => (0x9a6700, 0xd29922),
            MdAlert::Caution => (0xd1242f, 0xf85149),
        };
        Color::hex(if self.is_dark { night } else { light })
    }
}

/// Column alignment in a GFM table.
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
    fn title(self) -> &'static str {
        match self {
            Self::Note => "Note",
            Self::Tip => "Tip",
            Self::Important => "Important",
            Self::Warning => "Warning",
            Self::Caution => "Caution",
        }
    }
}

/// One unordered list item with exact 1-based source line and optional GFM task checkbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdBulletItem {
    pub start_line: usize,
    pub indent_level: u8,
    pub checked: Option<bool>,
    pub text: String,
}

/// One ordered list item with exact 1-based source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdOrderedItem {
    pub start_line: usize,
    pub indent_level: u8,
    pub marker: String,
    pub text: String,
}

/// One parsed Markdown document block carrying 1-based source line numbers (`start_line..=end_line`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdDocBlock {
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
    BulletList {
        items: Vec<MdBulletItem>,
        start_line: usize,
        end_line: usize,
    },
    OrderedList {
        items: Vec<MdOrderedItem>,
        start_line: usize,
        end_line: usize,
    },
    Blockquote {
        alert: Option<MdAlert>,
        lines: Vec<String>,
        start_line: usize,
        end_line: usize,
    },
    CodeBlock {
        lang: String,
        code: String,
        start_line: usize,
        end_line: usize,
    },
    Rule {
        start_line: usize,
    },
}

impl MdDocBlock {
    pub fn start_line(&self) -> usize {
        match self {
            Self::Heading { start_line, .. }
            | Self::Paragraph { start_line, .. }
            | Self::Table { start_line, .. }
            | Self::BulletList { start_line, .. }
            | Self::OrderedList { start_line, .. }
            | Self::Blockquote { start_line, .. }
            | Self::CodeBlock { start_line, .. }
            | Self::Rule { start_line } => *start_line,
        }
    }

    pub fn end_line(&self) -> usize {
        match self {
            Self::Heading { end_line, .. }
            | Self::Paragraph { end_line, .. }
            | Self::Table { end_line, .. }
            | Self::BulletList { end_line, .. }
            | Self::OrderedList { end_line, .. }
            | Self::Blockquote { end_line, .. }
            | Self::CodeBlock { end_line, .. } => *end_line,
            Self::Rule { start_line } => *start_line,
        }
    }
}

/// Inline span parsed from Markdown prose or table cell text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdInlineSpan<'a> {
    Plain(&'a str),
    Bold(&'a str),
    Italic(&'a str),
    BoldItalic(&'a str),
    Strike(&'a str),
    Code(&'a str),
    Link { label: &'a str, url: &'a str },
    /// Code-formatted link like `` [`path`](url) `` — Winc's signature blue monospaced pill.
    CodeLink { label: &'a str, url: &'a str },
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

fn lang_from_fence(lang: &str) -> SyntaxLang {
    match lang.trim().to_ascii_lowercase().as_str() {
        "js" | "javascript" | "mjs" | "cjs" | "plugin" | "ts" | "typescript" | "jsx" | "tsx" => {
            SyntaxLang::JavaScript
        }
        "json" | "jsonc" => SyntaxLang::Json,
        "toml" => SyntaxLang::Toml,
        "rs" | "rust" => SyntaxLang::Rust,
        "py" | "python" => SyntaxLang::Python,
        "yml" | "yaml" => SyntaxLang::Yaml,
        "sh" | "bash" | "zsh" | "shell" => SyntaxLang::Shell,
        "md" | "markdown" => SyntaxLang::Markdown,
        "http" => SyntaxLang::Http,
        "html" | "xml" => SyntaxLang::Html,
        "css" => SyntaxLang::Css,
        _ => SyntaxLang::Plain,
    }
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
    let text = rest.trim().trim_end_matches('#').trim_end().to_owned();
    Some((hashes as u8, text))
}

/// Splits a GFM table row into trimmed cells, preserving escaped `\|` and backtick-enclosed `|`.
fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = if inner.ends_with('|') && !inner.ends_with("\\|") {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    let mut in_code = false;
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if c == '`' {
            in_code = !in_code;
            cur.push(c);
        } else if c == '|' && !in_code {
            cells.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

/// Parses a GFM table delimiter line like `| --- | :---: | ---: |`.
fn parse_table_delimiter(line: &str) -> Option<Vec<TableAlign>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') && !trimmed.contains('-') {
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
        let left = s.starts_with(':');
        let right = s.ends_with(':');
        let core = s.trim_start_matches(':').trim_end_matches(':');
        if core.len() < 3 || !core.bytes().all(|b| b == b'-') {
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
    if let Some(after) = rest
        .strip_prefix("[x] ")
        .or_else(|| rest.strip_prefix("[X] "))
        .or_else(|| rest.strip_prefix("[x]\t"))
        .or_else(|| rest.strip_prefix("[X]\t"))
    {
        return Some((indent, Some(true), after.trim().to_owned()));
    }
    Some((indent, None, rest.trim().to_owned()))
}

fn parse_ordered_line(line: &str) -> Option<(u8, String, String)> {
    let indent = leading_indent_level(line);
    let trimmed = line.trim_start();
    let dot = trimmed.find(". ")?;
    if dot == 0 || dot > 4 {
        return None;
    }
    let num = &trimmed[..dot];
    if !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((
        indent,
        format!("{num}."),
        trimmed[dot + 2..].trim().to_owned(),
    ))
}

fn parse_alert_marker(line: &str) -> Option<MdAlert> {
    match line.trim() {
        "[!NOTE]" => Some(MdAlert::Note),
        "[!TIP]" => Some(MdAlert::Tip),
        "[!IMPORTANT]" => Some(MdAlert::Important),
        "[!WARNING]" => Some(MdAlert::Warning),
        "[!CAUTION]" => Some(MdAlert::Caution),
        _ => None,
    }
}

/// Parses a Markdown document into structured blocks with exact 1-based source line numbers.
pub fn parse_markdown_doc(src: &str) -> Vec<MdDocBlock> {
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

        // Skip HTML comment blocks (`<!-- ... -->`) cleanly in Preview mode.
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

        // Fenced code block (``` or ~~~)
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence_char = trimmed.as_bytes()[0];
            let fence_len = trimmed.bytes().take_while(|&b| b == fence_char).count();
            let lang = trimmed[fence_len..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_owned();
            let start_line = i + 1;
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                let close_len = t.bytes().take_while(|&b| b == fence_char).count();
                if close_len >= fence_len && t[close_len..].trim().is_empty() {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            let end_line = i;
            blocks.push(MdDocBlock::CodeBlock {
                lang,
                code: code_lines.join("\n"),
                start_line,
                end_line,
            });
            continue;
        }

        // ATX Heading (# .. ######)
        if let Some((level, text)) = parse_atx_heading(trimmed) {
            let slug = heading_slug(&text);
            let start_line = i + 1;
            i += 1;
            blocks.push(MdDocBlock::Heading {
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
            blocks.push(MdDocBlock::Rule { start_line: i + 1 });
            i += 1;
            continue;
        }

        // GFM Table: header row containing `|` followed immediately by delimiter row
        if trimmed.contains('|')
            && i + 1 < lines.len()
            && let Some(aligns) = parse_table_delimiter(lines[i + 1])
        {
            let header_line = i + 1;
            let mut header = split_table_cells(line);
            let cols = header.len().max(aligns.len());
            header.resize(cols, String::new());
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let rt = lines[i].trim();
                if rt.is_empty() || !rt.contains('|') {
                    break;
                }
                let mut cells = split_table_cells(lines[i]);
                cells.resize(cols, String::new());
                rows.push((i + 1, cells));
                i += 1;
            }
            let end_line = i;
            blocks.push(MdDocBlock::Table {
                aligns,
                header_line,
                header,
                rows,
                start_line: header_line,
                end_line,
            });
            continue;
        }

        // Blockquote / GitHub Alert
        if trimmed.starts_with('>') {
            let start_line = i + 1;
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let q = lines[i].trim();
                if let Some(rest) = q.strip_prefix('>') {
                    quote_lines.push(rest.trim_start().to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            let mut alert = None;
            if let Some(first) = quote_lines.first()
                && let Some(kind) = parse_alert_marker(first)
            {
                alert = Some(kind);
                quote_lines.remove(0);
            }
            blocks.push(MdDocBlock::Blockquote {
                alert,
                lines: quote_lines,
                start_line,
                end_line: i,
            });
            continue;
        }

        // Unordered bullet list (with nested indent & task checkboxes)
        if parse_bullet_line(line).is_some() {
            let start_line = i + 1;
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some((indent_level, checked, text)) = parse_bullet_line(lines[i]) {
                    items.push(MdBulletItem {
                        start_line: i + 1,
                        indent_level,
                        checked,
                        text,
                    });
                    i += 1;
                } else if !lines[i].trim().is_empty()
                    && (lines[i].starts_with("  ") || lines[i].starts_with('\t'))
                    && parse_ordered_line(lines[i]).is_none()
                    && !lines[i].trim_start().starts_with("```")
                {
                    if let Some(last) = items.last_mut() {
                        last.text.push(' ');
                        last.text.push_str(lines[i].trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdDocBlock::BulletList {
                items,
                start_line,
                end_line: i,
            });
            continue;
        }

        // Ordered list
        if parse_ordered_line(line).is_some() {
            let start_line = i + 1;
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some((indent_level, marker, text)) = parse_ordered_line(lines[i]) {
                    items.push(MdOrderedItem {
                        start_line: i + 1,
                        indent_level,
                        marker,
                        text,
                    });
                    i += 1;
                } else if !lines[i].trim().is_empty()
                    && (lines[i].starts_with("  ") || lines[i].starts_with('\t'))
                    && parse_bullet_line(lines[i]).is_none()
                {
                    if let Some(last) = items.last_mut() {
                        last.text.push(' ');
                        last.text.push_str(lines[i].trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdDocBlock::OrderedList {
                items,
                start_line,
                end_line: i,
            });
            continue;
        }

        // Paragraph
        let start_line = i + 1;
        let mut para_lines = vec![line.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || nt.starts_with("```")
                || nt.starts_with("~~~")
                || nt.starts_with("<!--")
                || parse_atx_heading(nt).is_some()
                || nt.starts_with('>')
                || parse_bullet_line(next).is_some()
                || parse_ordered_line(next).is_some()
                || is_horizontal_rule(nt)
                || (nt.contains('|')
                    && i + 1 < lines.len()
                    && parse_table_delimiter(lines[i + 1]).is_some())
            {
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        blocks.push(MdDocBlock::Paragraph {
            text: para_lines.join("\n"),
            start_line,
            end_line: i,
        });
    }

    blocks
}

/// Parses inline Markdown spans (links, code-links, inline code, bold/italic, strikethrough).
pub fn parse_inline_spans<'a>(text: &'a str) -> Vec<MdInlineSpan<'a>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;

    fn flush<'a>(out: &mut Vec<MdInlineSpan<'a>>, text: &'a str, start: usize, end: usize) {
        if start < end {
            out.push(MdInlineSpan::Plain(&text[start..end]));
        }
    }

    while i < bytes.len() {
        // Markdown link: [label](url) or [`code`](url)
        if bytes[i] == b'['
            && let Some(close_br) = find_link_label_end(text, i + 1)
            && close_br + 1 < bytes.len()
            && bytes[close_br + 1] == b'('
            && let Some(rel_paren) = text[close_br + 2..].find(')')
        {
            let raw_label = &text[i + 1..close_br];
            let url = text[close_br + 2..close_br + 2 + rel_paren].trim();
            flush(&mut out, text, plain_start, i);
            if raw_label.len() >= 2 && raw_label.starts_with('`') && raw_label.ends_with('`') {
                out.push(MdInlineSpan::CodeLink {
                    label: &raw_label[1..raw_label.len() - 1],
                    url,
                });
            } else {
                out.push(MdInlineSpan::Link {
                    label: raw_label,
                    url,
                });
            }
            i = close_br + 3 + rel_paren;
            plain_start = i;
            continue;
        }

        // Inline code: `...` (also handles double backticks `` ... ``)
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let delim = &text[i..i + ticks];
            if let Some(rel_end) = text[i + ticks..].find(delim)
                && rel_end > 0
            {
                flush(&mut out, text, plain_start, i);
                let inner = &text[i + ticks..i + ticks + rel_end];
                let inner = if ticks > 1 { inner.trim() } else { inner };
                out.push(MdInlineSpan::Code(inner));
                i = i + ticks * 2 + rel_end;
                plain_start = i;
                continue;
            }
        }

        // Bold + italic: ***...***
        if i + 2 < bytes.len()
            && &bytes[i..i + 3] == b"***"
            && let Some(rel_end) = text[i + 3..].find("***")
            && rel_end > 0
        {
            flush(&mut out, text, plain_start, i);
            out.push(MdInlineSpan::BoldItalic(&text[i + 3..i + 3 + rel_end]));
            i = i + 6 + rel_end;
            plain_start = i;
            continue;
        }

        // Bold: **...**
        if i + 1 < bytes.len()
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = text[i + 2..].find("**")
            && rel_end > 0
        {
            flush(&mut out, text, plain_start, i);
            out.push(MdInlineSpan::Bold(&text[i + 2..i + 2 + rel_end]));
            i = i + 4 + rel_end;
            plain_start = i;
            continue;
        }

        // Strikethrough: ~~...~~
        if i + 1 < bytes.len()
            && bytes[i] == b'~'
            && bytes[i + 1] == b'~'
            && let Some(rel_end) = text[i + 2..].find("~~")
            && rel_end > 0
        {
            flush(&mut out, text, plain_start, i);
            out.push(MdInlineSpan::Strike(&text[i + 2..i + 2 + rel_end]));
            i = i + 4 + rel_end;
            plain_start = i;
            continue;
        }

        // Italic: *...*
        if bytes[i] == b'*'
            && (i + 1 >= bytes.len() || bytes[i + 1] != b'*')
            && let Some(rel_end) = text[i + 1..].find('*')
            && rel_end > 0
            && !text[i + 1..i + 1 + rel_end].starts_with(' ')
            && !text[i + 1..i + 1 + rel_end].ends_with(' ')
        {
            flush(&mut out, text, plain_start, i);
            out.push(MdInlineSpan::Italic(&text[i + 1..i + 1 + rel_end]));
            i = i + 2 + rel_end;
            plain_start = i;
            continue;
        }

        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    flush(&mut out, text, plain_start, text.len());
    out
}

fn find_link_label_end(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut in_code = false;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => in_code = !in_code,
            b']' if !in_code => return Some(i),
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Strips inline Markdown syntax for plain TOC labels.
fn plain_heading_text(text: &str) -> String {
    let mut out = String::new();
    for span in parse_inline_spans(text) {
        match span {
            MdInlineSpan::Plain(s)
            | MdInlineSpan::Bold(s)
            | MdInlineSpan::Italic(s)
            | MdInlineSpan::BoldItalic(s)
            | MdInlineSpan::Strike(s)
            | MdInlineSpan::Code(s)
            | MdInlineSpan::Link { label: s, .. }
            | MdInlineSpan::CodeLink { label: s, .. } => out.push_str(s),
        }
    }
    out
}

/// Computes which block indices are hidden because an ancestor heading is folded.
pub fn compute_hidden_blocks(blocks: &[MdDocBlock], folded: &HashSet<usize>) -> Vec<bool> {
    let mut hidden = vec![false; blocks.len()];
    let mut active_fold_level: Option<u8> = None;
    for (idx, block) in blocks.iter().enumerate() {
        if let MdDocBlock::Heading {
            level, start_line, ..
        } = block
        {
            if let Some(fold_lvl) = active_fold_level {
                if *level <= fold_lvl {
                    active_fold_level = None;
                } else {
                    hidden[idx] = true;
                    continue;
                }
            }
            if folded.contains(start_line) {
                active_fold_level = Some(*level);
            }
        } else if active_fold_level.is_some() {
            hidden[idx] = true;
        }
    }
    hidden
}

/// Replaces 1-based inclusive line range `start_line..=end_line` in `content` with `replacement`.
fn replace_source_lines(
    content: &str,
    start_line: usize,
    end_line: usize,
    replacement: &str,
) -> String {
    let had_trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let s = start_line.saturating_sub(1).min(lines.len());
    let e = end_line.min(lines.len()).max(s);
    let rep_lines: Vec<String> = if replacement.is_empty() {
        Vec::new()
    } else {
        replacement.lines().map(ToOwned::to_owned).collect()
    };
    lines.splice(s..e, rep_lines);
    let mut out = lines.join("\n");
    if had_trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Extracts 1-based inclusive line range `start_line..=end_line` from `content`.
fn extract_source_lines(content: &str, start_line: usize, end_line: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let s = start_line.saturating_sub(1).min(lines.len());
    let e = end_line.min(lines.len()).max(s);
    lines[s..e].join("\n")
}

/// Toggles a GFM checkbox (`- [ ]` <-> `- [x]`) on the given 1-based source line.
/// Anchors strictly after leading whitespace and a list marker (`-`/`*`/`+` + space/tab) so prose
/// containing `[ ] ` is never corrupted and tab-separated checkboxes (`- [ ]\t`) toggle properly.
pub fn toggle_checkbox_line(content: &str, line_no: usize) -> Option<String> {
    let had_trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let idx = line_no.checked_sub(1)?;
    let line = lines.get_mut(idx)?;
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let after_indent = &line[indent_len..];
    let marker_len = if after_indent.starts_with("- ")
        || after_indent.starts_with("* ")
        || after_indent.starts_with("+ ")
        || after_indent.starts_with("-\t")
        || after_indent.starts_with("*\t")
        || after_indent.starts_with("+\t")
    {
        2
    } else {
        return None;
    };
    let box_start = indent_len + marker_len;
    let rest = &line[box_start..];
    if rest.starts_with("[ ] ") || rest.starts_with("[ ]\t") {
        line.replace_range(box_start..box_start + 3, "[x]");
    } else if rest.starts_with("[x] ")
        || rest.starts_with("[X] ")
        || rest.starts_with("[x]\t")
        || rest.starts_with("[X]\t")
    {
        line.replace_range(box_start..box_start + 3, "[ ]");
    } else {
        return None;
    }
    let mut out = lines.join("\n");
    if had_trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    Some(out)
}

/// Unfolds any ancestor headings in `folded` that currently cover `target_line`.
pub fn unfold_ancestors_for_line(
    blocks: &[MdDocBlock],
    folded: &mut HashSet<usize>,
    target_line: usize,
) {
    if folded.is_empty() {
        return;
    }
    let Some((target_idx, target_level)) = blocks.iter().enumerate().find_map(|(i, b)| match b {
        MdDocBlock::Heading {
            level, start_line, ..
        } if *start_line == target_line => Some((i, *level)),
        _ => None,
    }) else {
        return;
    };
    let mut min_level = target_level;
    for blk in blocks[..target_idx].iter().rev() {
        if let MdDocBlock::Heading {
            level, start_line, ..
        } = blk
            && *level < min_level
        {
            folded.remove(start_line);
            min_level = *level;
            if min_level <= 1 {
                break;
            }
        }
    }
}

struct CachedMdDoc {
    blocks: Arc<Vec<MdDocBlock>>,
    headings: Arc<Vec<(u8, String, String, usize)>>,
    table_weights: Arc<HashMap<usize, Vec<f32>>>,
    code_spans: Arc<HashMap<usize, Vec<Vec<HighlightSpan>>>>,
}

#[derive(Default)]
struct MdDocCacheSlot {
    fp: ContentFingerprint,
    valid: bool,
    doc: Option<Arc<CachedMdDoc>>,
    fold_hash: u64,
    hidden_valid: bool,
    visible_indices: Arc<Vec<usize>>,
}

fn hash_path(path: &std::path::Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

fn hash_folded_set(folded: &HashSet<usize>) -> u64 {
    let mut acc: u64 = (folded.len() as u64).wrapping_mul(0x9e3779b97f4a7c15);
    for &line in folded {
        // Order-independent XOR+rotate mix so HashSet iteration order does not churn cache.
        acc ^= (line as u64)
            .wrapping_mul(0x517cc1b727220a95)
            .rotate_left(13);
    }
    acc
}

fn build_cached_md_doc(content: &str) -> CachedMdDoc {
    let blocks = parse_markdown_doc(content);
    let mut headings = Vec::new();
    let mut table_weights = HashMap::new();
    let mut code_spans = HashMap::new();

    for (idx, b) in blocks.iter().enumerate() {
        match b {
            MdDocBlock::Heading {
                level,
                text,
                slug,
                start_line,
                ..
            } => {
                headings.push((*level, plain_heading_text(text), slug.clone(), *start_line));
            }
            MdDocBlock::Table { header, rows, .. } => {
                table_weights.insert(idx, table_column_weights(header, rows));
            }
            MdDocBlock::CodeBlock { lang, code, .. } => {
                let syntax_lang = lang_from_fence(lang);
                let lines: Vec<Vec<HighlightSpan>> = code
                    .lines()
                    .map(|code_line| {
                        let mut spans = Vec::new();
                        if !code_line.is_empty() {
                            highlight_line(syntax_lang, code_line, &mut spans);
                        }
                        spans
                    })
                    .collect();
                code_spans.insert(idx, lines);
            }
            _ => {}
        }
    }

    CachedMdDoc {
        blocks: Arc::new(blocks),
        headings: Arc::new(headings),
        table_weights: Arc::new(table_weights),
        code_spans: Arc::new(code_spans),
    }
}

/// Computes proportional column weights for a GFM table, matching Winc's column sizing so narrow
/// columns stay compact and long paths/descriptions get generous width without overlapping.
fn table_column_weights(header: &[String], rows: &[(usize, Vec<String>)]) -> Vec<f32> {
    fn visual_len(s: &str) -> f32 {
        plain_heading_text(s)
            .chars()
            .map(|c| if c.is_ascii() { 1.0 } else { 1.8 })
            .sum()
    }
    let cols = header.len().max(1);
    let mut max_w = vec![6.0_f32; cols];
    for (c, cell) in header.iter().enumerate() {
        max_w[c] = max_w[c].max(visual_len(cell));
    }
    for (_, row) in rows {
        for (c, cell) in row.iter().enumerate() {
            if c < cols {
                max_w[c] = max_w[c].max(visual_len(cell).min(56.0));
            }
        }
    }
    max_w.into_iter().map(|n| n.clamp(8.0, 56.0)).collect()
}

/// Entry point called by `show_file_editor` for `.md` / `.markdown` tabs.
pub fn show_markdown_editor(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    match file.md_mode {
        MarkdownViewMode::Source => {
            show_code_canvas(file, title, clipboard, editor_plugin_actions, ui)
        }
        MarkdownViewMode::Preview => show_markdown_preview(file, clipboard, ui),
        MarkdownViewMode::Split => {
            show_markdown_split(file, title, clipboard, editor_plugin_actions, ui)
        }
    }
}

/// Side-by-side Winc Split view: frameless syntax-highlighted source editor on the left, live
/// Winc Markdown preview on the right, separated by a 6px invisible draggable divider.
fn show_markdown_split(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let mut outcome = EditorCanvasOutcome::default();
    let path_hash = hash_path(&file.path);
    let split_key = ("md_split_drag", path_hash);
    let mut dragging = ui.local(split_key, || Option::<(f32, f32)>::None);
    let container_w = ui.local(("md_split_w", path_hash), || 720.0_f32);

    let ratio = file.md_split_ratio.clamp(0.25, 0.75);
    let max_left = (container_w - 220.0).max(160.0);
    let left_w = (container_w * ratio).round().clamp(160.0, max_left);

    let (_, outer_resp) = ui
        .row()
        .fill()
        .min_w(0)
        .overflow_hidden()
        .children_with_response(|ui| {
            // Left: Winc frameless source editor
            ui.column()
                .w(left_w)
                .h_fill()
                .min_w(0)
                .overflow_hidden()
                .children(|ui| {
                    let src_out =
                        show_code_canvas(file, title, clipboard, editor_plugin_actions, ui);
                    if src_out.dirty_changed.is_some() {
                        outcome.dirty_changed = src_out.dirty_changed;
                    }
                    if src_out.edited {
                        // Editing in the Split source pane invalidates any armed inline preview block range.
                        file.md_editing_block = None;
                        file.md_editing_draft.clear();
                    }
                    outcome.edited |= src_out.edited;
                    outcome.save_clicked |= src_out.save_clicked;
                    if src_out.plugin_action.is_some() {
                        outcome.plugin_action = src_out.plugin_action;
                    }
                });

            // 6px invisible hit target with hairline divider and resize cursor
            let divider_color = if is_dark {
                Color::hex(0x272e3a)
            } else {
                Color::hex(0xe5e7eb)
            };
            let (_, drag_resp) = ui
                .row()
                .w(6)
                .h_fill()
                .justify_center()
                .children_with_response(|ui| {
                    ui.column()
                        .w(1)
                        .h_fill()
                        .bg(divider_color)
                        .children(|_| {});
                });
            if drag_resp.hovered() || dragging.is_some() {
                ui.set_cursor(CursorIcon::ResizeHorizontal);
            }
            let ptr_x = ui.input().pointer.map(|(x, _)| x).unwrap_or(0.0);
            let ptr_down = ui.input().down;
            if drag_resp.double_clicked() {
                file.md_split_ratio = 0.48;
                dragging = None;
            } else if drag_resp.pressed() && dragging.is_none() {
                dragging = Some((ptr_x, file.md_split_ratio));
            }
            if let Some((start_x, start_ratio)) = dragging {
                if ptr_down {
                    let dx = ptr_x - start_x;
                    let denom = container_w.max(300.0);
                    file.md_split_ratio = (start_ratio + dx / denom).clamp(0.25, 0.75);
                } else {
                    dragging = None;
                }
            }

            // Right: Live Winc Markdown preview
            ui.column()
                .fill()
                .min_w(0)
                .overflow_hidden()
                .children(|ui| {
                    let prev_out = show_markdown_preview(file, clipboard, ui);
                    if prev_out.dirty_changed.is_some() {
                        outcome.dirty_changed = prev_out.dirty_changed;
                    }
                    outcome.edited |= prev_out.edited;
                    outcome.save_clicked |= prev_out.save_clicked;
                    if prev_out.markdown_link.is_some() {
                        outcome.markdown_link = prev_out.markdown_link;
                    }
                });
        });

    if outer_resp.rect().w > 100.0 {
        ui.local_mut(("md_split_w", path_hash), || 720.0_f32, |w| {
            *w = outer_resp.rect().w;
        });
    }
    ui.local_mut(split_key, || Option::<(f32, f32)>::None, |slot| {
        *slot = dragging;
    });
    outcome
}

/// Renders the Winc-style Markdown preview surface with floating TOC bars, source line numbers,
/// collapsible headings, rich GFM tables, clickable links, and inline double-click block editing.
fn show_markdown_preview(
    file: &mut FileTabState,
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    let colors = WincMdColors::from_theme(&t);
    let mut outcome = EditorCanvasOutcome::default();
    let path_hash = hash_path(&file.path);
    let content_fp = ContentFingerprint::compute(&file.content, 0, 0);

    // O(1) cached parse of blocks, headings, table column weights, and code highlight spans.
    let cached_doc: Arc<CachedMdDoc> = ui.local_mut(
        ("md_doc_cache", path_hash),
        MdDocCacheSlot::default,
        |slot| {
            if !slot.valid || slot.fp != content_fp || slot.doc.is_none() {
                slot.fp = content_fp;
                slot.valid = true;
                slot.hidden_valid = false;
                slot.doc = Some(Arc::new(build_cached_md_doc(&file.content)));
            }
            Arc::clone(slot.doc.as_ref().expect("md doc cache initialized"))
        },
    );
    let blocks = &cached_doc.blocks;
    let headings = &cached_doc.headings;
    let show_toc = headings.len() >= 2;

    // Guard against stale inline-edit ranges after external disk reloads or source edits.
    if let Some((es, ee)) = file.md_editing_block {
        let origin_fp = ui.local(("md_edit_origin", path_hash), || Option::<ContentFingerprint>::None);
        let range_exists = blocks
            .iter()
            .any(|b| b.start_line() == es && b.end_line() == ee);
        if !range_exists || origin_fp.is_some_and(|ofp| ofp != content_fp) {
            file.md_editing_block = None;
            file.md_editing_draft.clear();
            ui.local_mut(("md_edit_origin", path_hash), || Option::<ContentFingerprint>::None, |s| *s = None);
        }
    }

    let mut jump_heading_line: Option<usize> = file.md_jump_line.take();
    // Unfold any ancestor headings covering `jump_heading_line` BEFORE computing hidden blocks
    // so TOC / `#anchor` jumps to folded subheadings reveal and scroll reliably.
    if let Some(target_line) = jump_heading_line {
        unfold_ancestors_for_line(blocks, &mut file.md_folded_headings, target_line);
    }

    let fold_hash = hash_folded_set(&file.md_folded_headings);
    let visible_indices: Arc<Vec<usize>> = ui.local_mut(
        ("md_doc_cache", path_hash),
        MdDocCacheSlot::default,
        |slot| {
            if !slot.hidden_valid || slot.fold_hash != fold_hash {
                let hidden = compute_hidden_blocks(blocks, &file.md_folded_headings);
                let vis: Vec<usize> = (0..blocks.len()).filter(|&i| !hidden[i]).collect();
                slot.fold_hash = fold_hash;
                slot.hidden_valid = true;
                slot.visible_indices = Arc::new(vis);
            }
            Arc::clone(&slot.visible_indices)
        },
    );

    let mut clicked_link: Option<String> = None;
    let mut toggle_fold: Option<usize> = None;
    let mut toggle_checkbox: Option<usize> = None;
    let mut start_edit: Option<(usize, usize)> = None;
    let mut commit_edit = false;
    let mut cancel_edit = false;
    let mut copied_code: Option<(usize, String)> = None;
    let copied_badge = ui.local(("md_copied_block", path_hash), || {
        Option::<(usize, Instant)>::None
    });
    let active_copied = copied_badge.and_then(|(line, at)| {
        (at.elapsed() < Duration::from_secs(2)).then_some(line)
    });

    // Only intercept Cmd/Ctrl+S when an inline block editor is actively open (so its draft gets
    // committed and persisted); normal Preview/Split saves go strictly through Cmd::SaveActiveTab
    // in dispatch_actions without duplicate disk writes.
    if file.md_editing_block.is_some() {
        let cmd_s = ui.input().shortcuts.iter().any(|sc| {
            let cmd = if cfg!(target_os = "macos") {
                sc.mods.cmd && !sc.mods.ctrl && !sc.mods.alt
            } else {
                sc.mods.ctrl && !sc.mods.cmd && !sc.mods.alt
            };
            cmd && matches!(sc.key, KeyCode::Char('s' | 'S'))
        });
        if cmd_s {
            commit_edit = true;
            outcome.save_clicked = true;
        }
    }

    let outer_w = ui.local(("md_preview_w", path_hash), || 680.0_f32);
    let wide = outer_w >= 640.0;
    let h_pad = if wide { 36.0 } else { 14.0 };
    let show_gutter = outer_w >= 420.0;
    let show_toc_bars = show_toc && outer_w >= 560.0;
    let avail_table_w = (outer_w
        - h_pad * 2.0
        - if show_gutter { GUTTER_W + GUTTER_GAP } else { 0.0 })
    .clamp(220.0, READING_MAX_W);
    let content_max_w = if show_gutter {
        READING_MAX_W + GUTTER_W + GUTTER_GAP
    } else {
        READING_MAX_W
    };
    let use_virtual_list = visible_indices.len() > 80;

    let (_, outer_resp) = ui
        .row()
        .fill()
        .min_w(0)
        .overflow_hidden()
        .bg(colors.bg)
        .children_with_response(|ui| {
            if use_virtual_list {
                let vis_len = visible_indices.len();
                let list_resp = ui
                    .list(vis_len)
                    .estimated_row_height(46.0)
                    .fill()
                    .scrollbar(Scrollbar::Auto)
                    .show(|ui, vis_pos| {
                        let idx = visible_indices[vis_pos];
                        let block = &blocks[idx];
                        let pt = if vis_pos == 0 { 26.0 } else { 7.0 };
                        let pb = if vis_pos + 1 == vis_len { 64.0 } else { 7.0 };
                        ui.column()
                            .w_fill()
                            .px(h_pad)
                            .pt(pt)
                            .pb(pb)
                            .items_center()
                            .children(|ui| {
                                ui.column().w_fill().max_w(content_max_w).children(|ui| {
                                    let _ = render_preview_block(
                                        idx,
                                        block,
                                        file,
                                        &cached_doc,
                                        avail_table_w,
                                        show_gutter,
                                        active_copied,
                                        &colors,
                                        &mut toggle_fold,
                                        &mut toggle_checkbox,
                                        &mut clicked_link,
                                        &mut start_edit,
                                        &mut commit_edit,
                                        &mut cancel_edit,
                                        &mut copied_code,
                                        ui,
                                    );
                                });
                            });
                    });
                if let Some(target_line) = jump_heading_line.take()
                    && let Some(row_pos) = visible_indices
                        .iter()
                        .position(|&b_idx| blocks[b_idx].start_line() == target_line)
                {
                    ui.scroll_to_row(&list_resp, row_pos);
                    file.md_active_heading = Some(target_line);
                }
            } else {
                // Scrollable centered reading surface (standard docs <= 80 visible blocks)
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .scrollbar(Scrollbar::Auto)
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .pt(26)
                            .pb(64)
                            .px(h_pad)
                            .items_center()
                            .children(|ui| {
                                ui.column()
                                    .w_fill()
                                    .max_w(content_max_w)
                                    .gap(14)
                                    .children(|ui| {
                                        for &idx in visible_indices.iter() {
                                            let block = &blocks[idx];
                                            let block_resp_for_jump = render_preview_block(
                                                idx,
                                                block,
                                                file,
                                                &cached_doc,
                                                avail_table_w,
                                                show_gutter,
                                                active_copied,
                                                &colors,
                                                &mut toggle_fold,
                                                &mut toggle_checkbox,
                                                &mut clicked_link,
                                                &mut start_edit,
                                                &mut commit_edit,
                                                &mut cancel_edit,
                                                &mut copied_code,
                                                ui,
                                            );
                                            if let Some((line, resp)) = block_resp_for_jump
                                                && jump_heading_line == Some(line)
                                            {
                                                ui.scroll_into_view(&resp);
                                                file.md_active_heading = Some(line);
                                                jump_heading_line = None;
                                            }
                                        }

                                        if blocks.is_empty() {
                                            ui.text("空白 Markdown 文档（双击或切换顶部源码按钮开始编辑）")
                                                .text_size(14)
                                                .muted();
                                        }
                                    });
                            });
                    });
            }

            // Far-left floating Winc TOC indicator bars & expandable outline card
            if show_toc_bars {
                render_floating_toc(
                    headings,
                    file.md_active_heading.or_else(|| headings.first().map(|h| h.3)),
                    &mut file.md_toc_open,
                    &mut file.md_jump_line,
                    &colors,
                    ui,
                );
            }
        });

    if outer_resp.rect().w > 80.0 {
        ui.local_mut(("md_preview_w", path_hash), || 680.0_f32, |w| {
            *w = outer_resp.rect().w;
        });
    }

    // Apply interactions after UI pass
    if let Some(line) = toggle_fold
        && !file.md_folded_headings.remove(&line)
    {
        file.md_folded_headings.insert(line);
    }

    if let Some(line) = toggle_checkbox
        && let Some(updated) = toggle_checkbox_line(&file.content, line)
    {
        push_undo_and_replace(file, updated, &mut outcome);
        ui.local_mut(("md_doc_cache", path_hash), MdDocCacheSlot::default, |s| {
            s.valid = false;
        });
    }

    if let Some((line, code)) = copied_code {
        clipboard.write_text(ui, &code);
        ui.local_mut(
            ("md_copied_block", path_hash),
            || Option::<(usize, Instant)>::None,
            |slot| *slot = Some((line, Instant::now())),
        );
    }

    if cancel_edit {
        file.md_editing_block = None;
        file.md_editing_draft.clear();
        ui.local_mut(("md_edit_origin", path_hash), || Option::<ContentFingerprint>::None, |s| *s = None);
    } else if commit_edit
        && let Some((s, e)) = file.md_editing_block.take()
    {
        let updated = replace_source_lines(&file.content, s, e, &file.md_editing_draft);
        file.md_editing_draft.clear();
        ui.local_mut(("md_edit_origin", path_hash), || Option::<ContentFingerprint>::None, |slot| *slot = None);
        if updated != file.content {
            push_undo_and_replace(file, updated, &mut outcome);
            ui.local_mut(("md_doc_cache", path_hash), MdDocCacheSlot::default, |slot| {
                slot.valid = false;
            });
        }
    } else if let Some((s, e)) = start_edit {
        // Commit any previous inline edit first
        if let Some((ps, pe)) = file.md_editing_block.take() {
            let updated = replace_source_lines(&file.content, ps, pe, &file.md_editing_draft);
            if updated != file.content {
                push_undo_and_replace(file, updated, &mut outcome);
                ui.local_mut(("md_doc_cache", path_hash), MdDocCacheSlot::default, |slot| {
                    slot.valid = false;
                });
            }
        }
        file.md_editing_draft = extract_source_lines(&file.content, s, e);
        file.md_editing_block = Some((s, e));
        let next_fp = ContentFingerprint::compute(&file.content, 0, 0);
        ui.local_mut(("md_edit_origin", path_hash), || Option::<ContentFingerprint>::None, |slot| {
            *slot = Some(next_fp);
        });
    }

    if let Some(href) = clicked_link {
        if let Some(anchor) = href.strip_prefix('#') {
            let target_slug = heading_slug(anchor);
            if let Some((_, _, _, line)) = headings
                .iter()
                .find(|(_, _, slug, _)| slug == &target_slug || slug == anchor)
            {
                file.md_jump_line = Some(*line);
                file.md_active_heading = Some(*line);
            }
        } else {
            outcome.markdown_link = Some(href);
        }
    }

    outcome
}

#[allow(clippy::too_many_arguments)]
fn render_preview_block(
    idx: usize,
    block: &MdDocBlock,
    file: &mut FileTabState,
    cached_doc: &CachedMdDoc,
    avail_table_w: f32,
    show_gutter: bool,
    active_copied: Option<usize>,
    colors: &WincMdColors,
    toggle_fold: &mut Option<usize>,
    toggle_checkbox: &mut Option<usize>,
    clicked_link: &mut Option<String>,
    start_edit: &mut Option<(usize, usize)>,
    commit_edit: &mut bool,
    cancel_edit: &mut bool,
    copied_code: &mut Option<(usize, String)>,
    ui: &mut Ui<'_>,
) -> Option<(usize, cpui::Response)> {
    let b_start = block.start_line();
    let b_end = block.end_line();
    if file.md_editing_block == Some((b_start, b_end)) {
        render_inline_block_editor(
            file,
            b_start,
            show_gutter,
            colors,
            commit_edit,
            cancel_edit,
            ui,
        );
        return None;
    }

    match block {
        MdDocBlock::Heading {
            level,
            text,
            start_line,
            ..
        } => {
            let folded = file.md_folded_headings.contains(start_line);
            let resp = render_heading_block(
                *level,
                text,
                *start_line,
                folded,
                show_gutter,
                colors,
                toggle_fold,
                clicked_link,
                ui,
            );
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            Some((*start_line, resp))
        }
        MdDocBlock::Paragraph {
            text, start_line, ..
        } => {
            let resp = render_paragraph_block(text, *start_line, show_gutter, colors, clicked_link, ui);
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            None
        }
        MdDocBlock::Table {
            aligns,
            header_line,
            header,
            rows,
            ..
        } => {
            render_table_block(
                aligns,
                *header_line,
                header,
                rows,
                cached_doc.table_weights.get(&idx).map(Vec::as_slice),
                avail_table_w,
                show_gutter,
                colors,
                clicked_link,
                ui,
            );
            None
        }
        MdDocBlock::BulletList { items, .. } => {
            let resp = render_bullet_list_block(
                items,
                show_gutter,
                colors,
                toggle_checkbox,
                clicked_link,
                ui,
            );
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            None
        }
        MdDocBlock::OrderedList { items, .. } => {
            let resp = render_ordered_list_block(items, show_gutter, colors, clicked_link, ui);
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            None
        }
        MdDocBlock::Blockquote {
            alert,
            lines,
            start_line,
            ..
        } => {
            let resp = render_blockquote_block(
                *alert,
                lines,
                *start_line,
                show_gutter,
                colors,
                clicked_link,
                ui,
            );
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            None
        }
        MdDocBlock::CodeBlock {
            lang,
            code,
            start_line,
            ..
        } => {
            render_code_block(
                lang,
                code,
                cached_doc.code_spans.get(&idx).map(Vec::as_slice),
                *start_line,
                show_gutter,
                active_copied == Some(*start_line),
                colors,
                copied_code,
                ui,
            );
            None
        }
        MdDocBlock::Rule { start_line } => {
            render_rule_block(*start_line, show_gutter, colors, ui);
            None
        }
    }
}

fn push_undo_and_replace(
    file: &mut FileTabState,
    updated: String,
    outcome: &mut EditorCanvasOutcome,
) {
    file.undo_stack.push(EditorSnapshot {
        content: file.content.clone(),
        cursor: file.cursor,
        anchor: file.anchor,
    });
    file.redo_stack.clear();
    file.content = updated;
    file.clamp_offsets();
    let now_dirty = file.content != file.saved_content;
    if now_dirty != file.dirty {
        file.dirty = now_dirty;
        outcome.dirty_changed = Some(now_dirty);
    }
    outcome.edited = true;
}

/// Renders one inline block row with optional right-aligned 1-based source line number gutter.
fn gutter_row<R>(
    line_no: Option<usize>,
    top_pad: f32,
    show_gutter: bool,
    colors: &WincMdColors,
    ui: &mut Ui<'_>,
    content: impl FnOnce(&mut Ui<'_>) -> R,
) -> (R, cpui::Response) {
    let mut inner = None;
    let (_, resp) = ui
        .row()
        .w_fill()
        .items_start()
        .gap(if show_gutter { GUTTER_GAP } else { 0.0 })
        .children_with_response(|ui| {
            if show_gutter {
                ui.row()
                    .w(GUTTER_W)
                    .pt(top_pad)
                    .justify_end()
                    .children(|ui| {
                        if let Some(n) = line_no {
                            ui.text(format_args!("{n}"))
                                .mono()
                                .text_size(12)
                                .text_color(colors.dim);
                        }
                    });
            }
            ui.column().w_fill().min_w(0).children(|ui| {
                inner = Some(content(ui));
            });
        });
    (inner.expect("gutter_row content ran"), resp)
}

#[allow(clippy::too_many_arguments)]
fn render_heading_block(
    level: u8,
    text: &str,
    start_line: usize,
    folded: bool,
    show_gutter: bool,
    colors: &WincMdColors,
    toggle_fold: &mut Option<usize>,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let scale = [1.95_f32, 1.45, 1.22, 1.05, 0.92, 0.88][(level as usize).clamp(1, 6) - 1];
    let size = (BODY_SIZE * scale).round();
    let heading_color = if level == 6 { colors.muted } else { colors.text };
    let top_margin = match level {
        1 => 2.0,
        2 => 14.0,
        _ => 8.0,
    };
    let chevron_top = match level {
        1 => 8.0,
        2 => 4.0,
        _ => 1.0,
    };

    let (_, resp) = ui
        .row()
        .w_fill()
        .pt(top_margin)
        .items_start()
        .gap(if show_gutter { GUTTER_GAP } else { 0.0 })
        .children_with_response(|ui| {
            if show_gutter {
                ui.row()
                    .w(GUTTER_W)
                    .pt(chevron_top)
                    .justify_end()
                    .items_center()
                    .children(|ui| {
                        let icon = if folded {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        };
                        let label = if folded {
                            format!("展开标题第 {start_line} 行")
                        } else {
                            format!("折叠标题第 {start_line} 行")
                        };
                        let mut chev_theme = ui.theme();
                        chev_theme.control_height_sm = 20.0;
                        chev_theme.font_size_sm = 12.0;
                        chev_theme.foreground = colors.dim;
                        ui.with_theme(chev_theme, |ui| {
                            let btn = ui
                                .button(label.as_str())
                                .icon(icon)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label(label.as_str())
                                .tooltip(if folded { "展开此节" } else { "折叠此节" });
                            if btn.clicked() {
                                *toggle_fold = Some(start_line);
                            }
                        });
                    });
            }

            ui.column()
                .fill()
                .min_w(0)
                .gap(if level == 1 { 7 } else { 5 })
                .children(|ui| {
                render_rich_inline(
                    text,
                    size,
                    1.25,
                    true,
                    heading_color,
                    colors,
                    clicked_link,
                    ui,
                );
                if level <= 2 {
                    ui.row()
                        .w_fill()
                        .h(1)
                        .bg(colors.border)
                        .children(|_| {});
                }
            });
        });

    resp
}

fn render_paragraph_block(
    text: &str,
    start_line: usize,
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let (_, resp) = gutter_row(Some(start_line), 3.0, show_gutter, colors, ui, |ui| {
        render_rich_inline(
            text,
            BODY_SIZE,
            1.55,
            false,
            colors.text,
            colors,
            clicked_link,
            ui,
        );
    });
    resp
}

#[allow(clippy::too_many_arguments)]
fn render_table_block(
    _aligns: &[TableAlign],
    header_line: usize,
    header: &[String],
    rows: &[(usize, Vec<String>)],
    cached_weights: Option<&[f32]>,
    avail_table_w: f32,
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) {
    let table_size = (BODY_SIZE * 0.88).round();
    let owned_weights;
    let weights: &[f32] = match cached_weights {
        Some(w) => w,
        None => {
            owned_weights = table_column_weights(header, rows);
            &owned_weights
        }
    };
    let total_weight: f32 = weights.iter().sum::<f32>().max(1.0);
    let table_w = avail_table_w.max(200.0);
    let inner_w = (table_w - 24.0 - 12.0 * (header.len().saturating_sub(1) as f32)).max(120.0);

    let (_, outer_resp) = ui
        .row()
        .w_fill()
        .items_start()
        .gap(if show_gutter { GUTTER_GAP } else { 0.0 })
        .children_with_response(|ui| {
            if show_gutter {
                ui.row().w(GUTTER_W).h(1).children(|_| {});
            }

            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(6)
                .border(1.0, colors.table_frame)
                .bg(colors.bg)
                .children(|ui| {
                    // Header row (shaded top-rounded surface, bold text, NO vertical column lines)
                    ui.row()
                        .w_fill()
                        .rounded_t(5.5)
                        .bg(colors.table_head)
                        .px(12)
                        .py(8)
                        .gap(12)
                        .items_start()
                        .children(|ui| {
                            if show_gutter {
                                ui.row()
                                    .absolute()
                                    .left(-(GUTTER_W + GUTTER_GAP + 1.0))
                                    .top(9)
                                    .w(GUTTER_W)
                                    .justify_end()
                                    .children(|ui| {
                                        ui.text(format_args!("{header_line}"))
                                            .mono()
                                            .text_size(12)
                                            .text_color(colors.dim);
                                    });
                            }
                            for (c, cell) in header.iter().enumerate() {
                                let col_w = (inner_w * (weights[c] / total_weight)).max(44.0);
                                let last_col = c + 1 == header.len();
                                let col = if last_col {
                                    ui.column().w_fill().min_w(0)
                                } else {
                                    ui.column().w(col_w).min_w(0)
                                };
                                col.children(|ui| {
                                    render_rich_inline(
                                        cell,
                                        table_size,
                                        1.45,
                                        true,
                                        colors.text,
                                        colors,
                                        clicked_link,
                                        ui,
                                    );
                                });
                            }
                        });

                    // Body rows separated by subtle 1px horizontal rules ONLY
                    for (row_line, cells) in rows {
                        ui.row()
                            .w_fill()
                            .h(1)
                            .bg(colors.table_line)
                            .children(|_| {});

                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .gap(12)
                            .items_start()
                            .children(|ui| {
                                if show_gutter {
                                    ui.row()
                                        .absolute()
                                        .left(-(GUTTER_W + GUTTER_GAP + 1.0))
                                        .top(9)
                                        .w(GUTTER_W)
                                        .justify_end()
                                        .children(|ui| {
                                            ui.text(format_args!("{row_line}"))
                                                .mono()
                                                .text_size(12)
                                                .text_color(colors.dim);
                                        });
                                }
                                for (c, cell) in cells.iter().enumerate() {
                                    let col_w = (inner_w
                                        * (weights.get(c).copied().unwrap_or(10.0) / total_weight))
                                        .max(44.0);
                                    let last_col = c + 1 == cells.len();
                                    let col = if last_col {
                                        ui.column().w_fill().min_w(0)
                                    } else {
                                        ui.column().w(col_w).min_w(0)
                                    };
                                    col.children(|ui| {
                                        render_rich_inline(
                                            cell,
                                            table_size,
                                            1.45,
                                            false,
                                            colors.text,
                                            colors,
                                            clicked_link,
                                            ui,
                                        );
                                    });
                                }
                            });
                    }
                });
        });
    let _ = outer_resp;
}

fn render_bullet_list_block(
    items: &[MdBulletItem],
    show_gutter: bool,
    colors: &WincMdColors,
    toggle_checkbox: &mut Option<usize>,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let (_, resp) = ui
        .column()
        .w_fill()
        .gap(5)
        .children_with_response(|ui| {
            for item in items {
                let indent_px = f32::from(item.indent_level) * 20.0;
                let depth = item.indent_level;
                let bullet_color = colors.text;
                let _ = gutter_row(
                    Some(item.start_line),
                    3.0,
                    show_gutter,
                    colors,
                    ui,
                    |ui| {
                        ui.row()
                            .w_fill()
                            .pl(indent_px)
                            .gap(8)
                            .items_start()
                            .children(|ui| {
                                if let Some(checked) = item.checked {
                                    let mut val = checked;
                                    if ui
                                        .checkbox(&mut val, "")
                                        .aria_label(format_args!(
                                            "待办事项第 {} 行",
                                            item.start_line
                                        ))
                                        .changed()
                                    {
                                        *toggle_checkbox = Some(item.start_line);
                                    }
                                } else {
                                    // Geometric bullet matching Winc `Cx::bullet`
                                    ui.canvas(14, 22)
                                        .pointer_events_none()
                                        .paint(move |p| {
                                            let cx = 7.0;
                                            let cy = 10.0;
                                            match depth {
                                                0 => {
                                                    let r = 2.6;
                                                    p.rounded(
                                                        Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                                                        r,
                                                        bullet_color,
                                                    );
                                                }
                                                1 => {
                                                    let r = 2.6;
                                                    p.rounded(
                                                        Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                                                        r,
                                                        bullet_color.alpha(0.55),
                                                    );
                                                }
                                                _ => {
                                                    let s = 4.4;
                                                    p.rounded(
                                                        Rect::new(
                                                            cx - s / 2.0,
                                                            cy - s / 2.0,
                                                            s,
                                                            s,
                                                        ),
                                                        1.0,
                                                        bullet_color,
                                                    );
                                                }
                                            }
                                        });
                                }
                                ui.column().fill().min_w(0).children(|ui| {
                                    let color = if item.checked == Some(true) {
                                        colors.muted
                                    } else {
                                        colors.text
                                    };
                                    render_rich_inline(
                                        &item.text,
                                        BODY_SIZE,
                                        1.55,
                                        false,
                                        color,
                                        colors,
                                        clicked_link,
                                        ui,
                                    );
                                });
                            });
                    },
                );
            }
        });
    resp
}

fn render_ordered_list_block(
    items: &[MdOrderedItem],
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let (_, resp) = ui
        .column()
        .w_fill()
        .gap(5)
        .children_with_response(|ui| {
            for item in items {
                let indent_px = f32::from(item.indent_level) * 20.0;
                let _ = gutter_row(
                    Some(item.start_line),
                    3.0,
                    show_gutter,
                    colors,
                    ui,
                    |ui| {
                        ui.row()
                            .w_fill()
                            .pl(indent_px)
                            .gap(6)
                            .items_start()
                            .children(|ui| {
                                ui.text(item.marker.as_str())
                                    .text_size(BODY_SIZE)
                                    .text_color(colors.muted)
                                    .w(24);
                                ui.column().fill().min_w(0).children(|ui| {
                                    render_rich_inline(
                                        &item.text,
                                        BODY_SIZE,
                                        1.55,
                                        false,
                                        colors.text,
                                        colors,
                                        clicked_link,
                                        ui,
                                    );
                                });
                            });
                    },
                );
            }
        });
    resp
}

fn render_blockquote_block(
    alert: Option<MdAlert>,
    lines: &[String],
    start_line: usize,
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let bar_color = alert.map_or(colors.border, |a| colors.alert_color(a));
    let body_color = if alert.is_some() {
        colors.text
    } else {
        colors.muted
    };
    let (_, resp) = gutter_row(Some(start_line), 3.0, show_gutter, colors, ui, |ui| {
        ui.row().w_fill().gap(12).items_stretch().children(|ui| {
            ui.column()
                .w(3)
                .h_fill()
                .rounded(1.5)
                .bg(bar_color)
                .children(|_| {});
            ui.column().fill().min_w(0).gap(4).py(1).children(|ui| {
                if let Some(kind) = alert {
                    ui.text(kind.title())
                        .text_size(BODY_SIZE)
                        .font_bold()
                        .text_color(bar_color);
                }
                let joined = lines.join("\n");
                if !joined.is_empty() {
                    render_rich_inline(
                        &joined,
                        BODY_SIZE,
                        1.5,
                        false,
                        body_color,
                        colors,
                        clicked_link,
                        ui,
                    );
                }
            });
        });
    });
    resp
}

#[allow(clippy::too_many_arguments)]
fn render_code_block(
    lang: &str,
    code: &str,
    cached_spans: Option<&[Vec<HighlightSpan>]>,
    start_line: usize,
    show_gutter: bool,
    just_copied: bool,
    colors: &WincMdColors,
    copied_code: &mut Option<(usize, String)>,
    ui: &mut Ui<'_>,
) {
    let syntax_lang = lang_from_fence(lang);
    let _ = gutter_row(Some(start_line), 12.0, show_gutter, colors, ui, |ui| {
        ui.column()
            .w_fill()
            .rounded(6)
            .bg(colors.code_block)
            .px(14)
            .py(12)
            .gap(8)
            .children(|ui| {
                // Top-right language pill + copy button (matching Winc `code_buttons.rs`)
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        let lang_label = if lang.trim().is_empty() {
                            "text"
                        } else {
                            lang.trim()
                        };
                        ui.text(lang_label)
                            .mono()
                            .text_size(11.5)
                            .text_color(colors.muted);

                        if just_copied {
                            let pill_bg = colors.alert_color(MdAlert::Tip);
                            let pill_fg = if colors.is_dark {
                                Color::hex(0x0d1117)
                            } else {
                                ui.theme().accent_foreground
                            };
                            ui.row()
                                .px(8)
                                .py(3)
                                .rounded(5)
                                .bg(pill_bg)
                                .items_center()
                                .gap(4)
                                .children(|ui| {
                                    ui.text("已复制")
                                        .text_size(11.5)
                                        .text_color(pill_fg);
                                });
                        } else {
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button(format_args!("复制代码块 {start_line}"))
                                    .icon(IconName::Copy)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("复制代码块")
                                    .tooltip("复制代码")
                                    .clicked()
                                {
                                    *copied_code = Some((start_line, code.to_owned()));
                                }
                            });
                        }
                    });

                // Syntax-highlighted code lines (O(1) cached spans, comments italic not bold)
                ui.column().w_fill().gap(1).children(|ui| {
                    let mut fallback_spans: Vec<HighlightSpan> = Vec::new();
                    for (line_idx, code_line) in code.lines().enumerate() {
                        let line_spans: &[HighlightSpan] =
                            if let Some(sp) = cached_spans.and_then(|all| all.get(line_idx)) {
                                sp.as_slice()
                            } else {
                                fallback_spans.clear();
                                highlight_line(syntax_lang, code_line, &mut fallback_spans);
                                fallback_spans.as_slice()
                            };
                        ui.rich_text::<()>(|rt| {
                            if code_line.is_empty() {
                                rt.text(" ").mono();
                                return;
                            }
                            for span in line_spans {
                                if let Some(slice) = code_line.get(span.range.clone()) {
                                    let (color, italic) = token_style(span.kind, colors.is_dark);
                                    let run = rt.text(slice).mono().text_color(color);
                                    if italic {
                                        run.italic();
                                    }
                                }
                            }
                        })
                        .text_size(13.0)
                        .line_height((13.0 * 1.45_f32).round())
                        .selectable();
                    }
                });
            });
    });
}

fn render_rule_block(start_line: usize, show_gutter: bool, colors: &WincMdColors, ui: &mut Ui<'_>) {
    let _ = gutter_row(Some(start_line), 0.0, show_gutter, colors, ui, |ui| {
        ui.row().w_fill().py(8).children(|ui| {
            ui.row()
                .w_fill()
                .h(1)
                .bg(colors.border)
                .children(|_| {});
        });
    });
}

/// Seamless inline editor opened when double-clicking a block in Preview mode.
fn render_inline_block_editor(
    file: &mut FileTabState,
    start_line: usize,
    show_gutter: bool,
    colors: &WincMdColors,
    commit_edit: &mut bool,
    cancel_edit: &mut bool,
    ui: &mut Ui<'_>,
) {
    let _ = gutter_row(Some(start_line), 8.0, show_gutter, colors, ui, |ui| {
        ui.column()
            .w_fill()
            .gap(6)
            .p(8)
            .rounded(6)
            .bg(colors.code_block)
            .border(1.0, colors.accent.alpha(0.45))
            .children(|ui| {
                let single_line = !file.md_editing_draft.contains('\n');
                if single_line {
                    let resp = ui
                        .text_input(&mut file.md_editing_draft)
                        .w_fill()
                        .autofocus()
                        .aria_label("Markdown 行内编辑")
                        .response();
                    if resp.submitted() {
                        *commit_edit = true;
                    }
                } else {
                    let rows = (file.md_editing_draft.lines().count() + 1).clamp(3, 12) as u32;
                    ui.textarea(&mut file.md_editing_draft)
                        .w_fill()
                        .max_rows(rows)
                        .autofocus()
                        .aria_label("Markdown 块级编辑");
                }
                if ui.key_pressed(Key::Escape) {
                    *cancel_edit = true;
                }
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        let save_key = cmd_shortcut_label(ui, Cmd::SaveActiveTab);
                        if save_key.is_empty() {
                            ui.text("Esc 取消 · 点击「完成」保存")
                                .text_size(11.5)
                                .text_color(colors.muted);
                        } else {
                            ui.text(format_args!("Esc 取消 · 点击「完成」或 {save_key} 保存"))
                                .text_size(11.5)
                                .text_color(colors.muted);
                        }
                        ui.row().gap(6).children(|ui| {
                            if ui.button("取消").small().ghost().clicked() {
                                *cancel_edit = true;
                            }
                            if ui.button("完成").small().primary().clicked() {
                                *commit_edit = true;
                            }
                        });
                    });
            });
    });
}

/// Renders Winc's far-left floating TOC indicator bars & expandable outline card.
fn render_floating_toc(
    headings: &[(u8, String, String, usize)],
    active_line: Option<usize>,
    toc_open: &mut bool,
    jump_line: &mut Option<usize>,
    colors: &WincMdColors,
    ui: &mut Ui<'_>,
) {
    let top_level = headings.iter().map(|h| h.0).min().unwrap_or(1);
    let active_idx = active_line.and_then(|l| headings.iter().position(|h| h.3 == l));

    if *toc_open {
        let card_bg = if colors.is_dark {
            Color::hex(0x1e232d)
        } else {
            Color::hex(0xffffff)
        };
        ui.column()
            .absolute()
            .left(12)
            .top(18)
            .w(232)
            .max_h(440)
            .rounded(8)
            .bg(card_bg)
            .border(1.0, colors.table_frame)
            .shadow(14, 4, Color::hex(0x000000).alpha(if colors.is_dark { 0.35 } else { 0.10 }))
            .p(8)
            .gap(4)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .px(4)
                    .pb(2)
                    .children(|ui| {
                        ui.text("目录大纲")
                            .text_size(12)
                            .font_bold()
                            .text_color(colors.muted);
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("收起目录")
                                .icon(IconName::Close)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("收起目录")
                                .tooltip("收起目录")
                                .clicked()
                            {
                                *toc_open = false;
                            }
                        });
                    });

                ui.scroll()
                    .w_fill()
                    .max_h(380)
                    .scrollbar(Scrollbar::Auto)
                    .children(|ui| {
                        ui.column().w_fill().gap(1).children(|ui| {
                            for (idx, (level, title, _, line)) in headings.iter().enumerate() {
                                let depth = level.saturating_sub(top_level).min(3);
                                let is_cur = active_idx == Some(idx);
                                let indent = f32::from(depth) * 12.0;
                                let mut btn_theme = ui.theme();
                                btn_theme.foreground = if is_cur {
                                    colors.accent
                                } else {
                                    colors.muted
                                };
                                btn_theme.font_size = 12.5;
                                ui.row().w_fill().pl(indent).children(|ui| {
                                    let clicked = ui.with_theme(btn_theme, |ui| {
                                        ui.button(title.as_str())
                                            .small()
                                            .ghost()
                                            .w_fill()
                                            .clicked()
                                    });
                                    if clicked {
                                        *jump_line = Some(*line);
                                    }
                                });
                            }
                        });
                    });
            });
    } else {
        // Compact Winc TOC dash strip on the far left (exact look from screenshot!)
        let bars: Vec<(f32, Color, f32)> = headings
            .iter()
            .take(28)
            .enumerate()
            .map(|(i, (level, _, _, _))| {
                let depth = level.saturating_sub(top_level).min(2);
                let width = match depth {
                    0 => 14.0,
                    1 => 10.0,
                    _ => 7.0,
                };
                let (color, thick) = match active_idx {
                    Some(c) if i == c => (colors.accent, 2.5),
                    Some(c) if i < c => (colors.muted, 1.8),
                    _ => (colors.dim, 1.8),
                };
                (width, color, thick)
            })
            .collect();
        let height = (bars.len() as f32 * 8.0 + 12.0).max(28.0);
        let mut toc_clicked = false;
        let mut toc_hovered = false;
        ui.row()
            .absolute()
            .left(14)
            .top(26)
            .w(24)
            .h(height)
            .children(|ui| {
                let canvas_resp = ui
                    .canvas(24, height)
                    .aria_label("展开目录大纲")
                    .paint(move |p| {
                        for (i, &(w, color, thick)) in bars.iter().enumerate() {
                            let y = 6.0 + i as f32 * 8.0;
                            p.rounded(Rect::new(4.0, y, w, thick), thick / 2.0, color);
                        }
                    });
                toc_hovered = canvas_resp.hovered();
                toc_clicked = canvas_resp.clicked();
            });
        if toc_hovered {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if toc_clicked {
            *toc_open = true;
        }
    }
}

/// Renders inline Markdown spans using `cpui::Ui::rich_text` with Winc's exact inline code pills
/// and clickable blue monospaced link pills (`` [`path`](url) ``).
#[allow(clippy::too_many_arguments)]
fn render_rich_inline(
    text: &str,
    size: f32,
    line_height: f32,
    bold_all: bool,
    base_color: Color,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) {
    let spans = parse_inline_spans(text);
    let mut rt_theme = ui.theme();
    rt_theme.muted = colors.code_inline;
    rt_theme.accent = colors.accent;

    let clicked = ui.with_theme(rt_theme, |ui| {
        ui.rich_text::<String>(|rt| {
            for span in &spans {
                match span {
                    MdInlineSpan::Plain(s) => {
                        let r = rt.text(*s).text_color(base_color);
                        if bold_all {
                            r.font_weight(FontWeight::BOLD);
                        }
                    }
                    MdInlineSpan::Bold(s) => {
                        rt.bold(*s).text_color(base_color);
                    }
                    MdInlineSpan::Italic(s) => {
                        let r = rt.italic(*s).text_color(base_color);
                        if bold_all {
                            r.font_weight(FontWeight::BOLD);
                        }
                    }
                    MdInlineSpan::BoldItalic(s) => {
                        rt.bold(*s).italic().text_color(base_color);
                    }
                    MdInlineSpan::Strike(s) => {
                        rt.text(*s).line_through().text_color(colors.muted);
                    }
                    MdInlineSpan::Code(s) => {
                        rt.code(*s).text_color(base_color);
                    }
                    MdInlineSpan::Link { label, url } => {
                        let r = rt.link(*label, (*url).to_owned()).text_color(colors.accent);
                        if bold_all {
                            r.font_weight(FontWeight::BOLD);
                        }
                    }
                    MdInlineSpan::CodeLink { label, url } => {
                        // Winc signature blue monospaced rounded pill for `[`path`](url)` that
                        // wraps cleanly inside narrow table cells instead of overflowing columns.
                        rt.link(*label, (*url).to_owned())
                            .mono()
                            .text_color(colors.accent)
                            .bg(colors.code_inline);
                    }
                }
            }
        })
        .text_size(size)
        .line_height((size * line_height).round())
        .selectable()
        .clicked_key()
    });
    if let Some(url) = clicked {
        *clicked_link = Some(url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_tables_with_line_numbers_code_links_alerts_and_checkboxes() {
        let md = r#"<!-- hidden comment -->
# FloatSuite

Rust 桌面 GUI 项目，采用 `cpui`（`0.4.3`）。

## 主题导航（按需读取）

| 主题 | 文档位置 | 何时阅读 |
| --- | --- | --- |
| 架构 | [`.agents/ARCHITECTURE.md`](.agents/ARCHITECTURE.md) | 跨 crate 改动 |
| 规范 | [`.agents/specs/plugins.md`](.agents/specs/plugins.md) | 改动 `floatsuite.*` API |

> [!NOTE]
> 这是一条提示

- [x] **已完成**：查看 [`.mise.toml`](.mise.toml)
- [ ] 待完成 ~~旧内容~~

```rust
fn main() {}
```
"#;

        let blocks = parse_markdown_doc(md);
        assert!(matches!(
            &blocks[0],
            MdDocBlock::Heading {
                level: 1,
                text,
                start_line: 2,
                ..
            } if text == "FloatSuite"
        ));
        assert!(matches!(
            &blocks[1],
            MdDocBlock::Paragraph { start_line: 4, .. }
        ));
        assert!(matches!(
            &blocks[2],
            MdDocBlock::Heading {
                level: 2,
                start_line: 6,
                ..
            }
        ));
        match &blocks[3] {
            MdDocBlock::Table {
                header_line,
                header,
                rows,
                ..
            } => {
                assert_eq!(*header_line, 8);
                assert_eq!(header, &["主题", "文档位置", "何时阅读"]);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].0, 10);
                assert_eq!(rows[1].0, 11);
            }
            other => panic!("expected table, got {other:?}"),
        }
        assert!(matches!(
            &blocks[4],
            MdDocBlock::Blockquote {
                alert: Some(MdAlert::Note),
                lines,
                ..
            } if lines == &["这是一条提示"]
        ));
        match &blocks[5] {
            MdDocBlock::BulletList { items, .. } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].checked, Some(true));
                assert_eq!(items[1].checked, Some(false));
            }
            other => panic!("expected bullet list, got {other:?}"),
        }
        assert!(matches!(
            &blocks[6],
            MdDocBlock::CodeBlock { lang, .. } if lang == "rust"
        ));

        // Inline parser recognizes `[`path`](url)` as CodeLink
        let spans = parse_inline_spans("见 [`.agents/ARCHITECTURE.md`](.agents/ARCHITECTURE.md) 与 `cpui`");
        assert!(spans.contains(&MdInlineSpan::CodeLink {
            label: ".agents/ARCHITECTURE.md",
            url: ".agents/ARCHITECTURE.md",
        }));
        assert!(spans.contains(&MdInlineSpan::Code("cpui")));

        // Folding hides children under H2 until next H1/H2
        let mut folded = HashSet::new();
        folded.insert(6);
        let hidden = compute_hidden_blocks(&blocks, &folded);
        assert!(!hidden[2]); // H2 itself stays visible
        assert!(hidden[3]); // Table under H2 is folded
        assert!(hidden[4]); // Alert under H2 is folded

        // Checkbox toggle mutates exact line cleanly
        let toggled = toggle_checkbox_line(md, 17).expect("toggle line 17");
        assert!(toggled.contains("- [x] 待完成"));
    }
}
