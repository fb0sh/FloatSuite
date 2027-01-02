//! GFM Markdown parser and Winc-styled renderer for AI assistant messages.
//!
//! Shares the zero-dependency GFM parser in [`parse`] (`views/markdown_parse.rs`) with the full
//! Markdown document viewer (`views/markdown_doc.rs`), and renders prose, GFM tables (with Winc
//! water-filling column sizing + horizontal scroll fallback), nested/mixed/task lists, recursive
//! blockquotes & GitHub alerts, clickable links, and horizontally scrollable syntax-highlighted
//! code blocks with copy feedback and streaming-safe FloatSuite plugin save actions.

#[path = "markdown_parse.rs"]
pub(crate) mod parse;

pub use self::parse::{
    MdAlert, MdInline, MdListItem, MdListKind, ParsedBlock, TableAlign, detect_plugin_file,
    heading_slug, parse_gfm_blocks, parse_inlines, parse_table_delimiter, plain_inline_text,
    split_table_cells,
};

use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{Align, Color, FontWeight, IconName, Rect, Scrollbar, Ui};

use super::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use super::with_chrome_icons;

/// Interactive action emitted from a rendered Markdown block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownAction {
    CopyCode(String),
    SavePlugin { file_name: String, source: String },
    OpenLink(String),
}

/// Legacy flat parsed Markdown block node kept for compatibility with `views/plugin_page.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    BulletList(Vec<String>),
    OrderedList(Vec<(String, String)>),
    Blockquote(Vec<String>),
    Rule,
    CodeBlock {
        lang: String,
        code: String,
        plugin_file: Option<String>,
    },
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
        "html" | "htm" | "xml" | "svg" => SyntaxLang::Html,
        "css" | "scss" | "less" => SyntaxLang::Css,
        _ => SyntaxLang::Plain,
    }
}

/// Parses Markdown text into the legacy flat `MdBlock` list (used by `views/plugin_page.rs`).
pub fn parse_markdown(src: &str) -> Vec<MdBlock> {
    let mut out = Vec::new();
    for blk in parse_gfm_blocks(src) {
        match blk {
            ParsedBlock::Heading { level, text, .. } => {
                out.push(MdBlock::Heading { level, text });
            }
            ParsedBlock::Paragraph { text, .. } => {
                out.push(MdBlock::Paragraph(text));
            }
            ParsedBlock::Table { header, rows, .. } => {
                let mut lines = Vec::with_capacity(rows.len() + 2);
                lines.push(format!("| {} |", header.join(" | ")));
                for (_, row) in rows {
                    lines.push(format!("| {} |", row.join(" | ")));
                }
                out.push(MdBlock::Paragraph(lines.join("\n")));
            }
            ParsedBlock::List { items, .. } => {
                let mut cur_bullets: Vec<String> = Vec::new();
                let mut cur_ordered: Vec<(String, String)> = Vec::new();
                for item in items {
                    match item.kind {
                        MdListKind::Bullet => {
                            if !cur_ordered.is_empty() {
                                out.push(MdBlock::OrderedList(std::mem::take(&mut cur_ordered)));
                            }
                            let text = match item.checked {
                                Some(true) => format!("[x] {}", item.text),
                                Some(false) => format!("[ ] {}", item.text),
                                None => item.text,
                            };
                            cur_bullets.push(text);
                        }
                        MdListKind::Ordered(marker) => {
                            if !cur_bullets.is_empty() {
                                out.push(MdBlock::BulletList(std::mem::take(&mut cur_bullets)));
                            }
                            cur_ordered.push((marker, item.text));
                        }
                    }
                }
                if !cur_bullets.is_empty() {
                    out.push(MdBlock::BulletList(cur_bullets));
                }
                if !cur_ordered.is_empty() {
                    out.push(MdBlock::OrderedList(cur_ordered));
                }
            }
            ParsedBlock::Blockquote { lines, .. } => {
                out.push(MdBlock::Blockquote(lines));
            }
            ParsedBlock::Rule { .. } => {
                out.push(MdBlock::Rule);
            }
            ParsedBlock::CodeBlock {
                lang,
                code,
                plugin_file,
                ..
            } => {
                out.push(MdBlock::CodeBlock {
                    lang,
                    code,
                    plugin_file,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Owned Inline AST (cached once per parse — zero per-frame `parse_inlines`!)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedMdInline {
    Text(String),
    Bold(Vec<OwnedMdInline>),
    Italic(Vec<OwnedMdInline>),
    Strike(Vec<OwnedMdInline>),
    Code(String),
    Link {
        children: Vec<OwnedMdInline>,
        url: String,
    },
    Image {
        alt: String,
        url: String,
    },
}

fn owned_from_borrowed(nodes: Vec<MdInline<'_>>) -> Vec<OwnedMdInline> {
    nodes
        .into_iter()
        .map(|node| match node {
            MdInline::Text(s) => OwnedMdInline::Text(s.into_owned()),
            MdInline::Bold(c) => OwnedMdInline::Bold(owned_from_borrowed(c)),
            MdInline::Italic(c) => OwnedMdInline::Italic(owned_from_borrowed(c)),
            MdInline::Strike(c) => OwnedMdInline::Strike(owned_from_borrowed(c)),
            MdInline::Code(s) => OwnedMdInline::Code(s.to_owned()),
            MdInline::Link { children, url } => OwnedMdInline::Link {
                children: owned_from_borrowed(children),
                url: url.to_owned(),
            },
            MdInline::Image { alt, url } => OwnedMdInline::Image {
                alt: alt.to_owned(),
                url: url.to_owned(),
            },
        })
        .collect()
}

pub(crate) fn parse_owned_inlines(text: &str) -> Vec<OwnedMdInline> {
    owned_from_borrowed(parse_inlines(text))
}

// ---------------------------------------------------------------------------
// Winc Inline Style-Stack Rich Text Renderer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct InlineStyle<'a> {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link_url: Option<&'a str>,
}

fn emit_inline_nodes<'a>(
    rt: &mut cpui::RichTextUi<'_, '_, String>,
    nodes: &'a [OwnedMdInline],
    style: InlineStyle<'a>,
    base_color: Color,
    muted_color: Color,
    accent: Color,
    code_inline_bg: Color,
) {
    for node in nodes {
        match node {
            OwnedMdInline::Text(s) => {
                if s.is_empty() {
                    continue;
                }
                emit_styled_leaf(
                    rt,
                    s.as_str(),
                    style,
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            }
            OwnedMdInline::Bold(children) => {
                let mut next = style;
                next.bold = true;
                emit_inline_nodes(
                    rt,
                    children,
                    next,
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            }
            OwnedMdInline::Italic(children) => {
                let mut next = style;
                next.italic = true;
                emit_inline_nodes(
                    rt,
                    children,
                    next,
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            }
            OwnedMdInline::Strike(children) => {
                let mut next = style;
                next.strike = true;
                emit_inline_nodes(
                    rt,
                    children,
                    next,
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            }
            OwnedMdInline::Code(code) => {
                let mut next = style;
                next.code = true;
                emit_styled_leaf(
                    rt,
                    code.as_str(),
                    next,
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            }
            OwnedMdInline::Link { children, url } => {
                let mut next = style;
                next.link_url = Some(url.as_str());
                if children.is_empty() {
                    emit_styled_leaf(
                        rt,
                        url.as_str(),
                        next,
                        base_color,
                        muted_color,
                        accent,
                        code_inline_bg,
                    );
                } else {
                    emit_inline_nodes(
                        rt,
                        children,
                        next,
                        base_color,
                        muted_color,
                        accent,
                        code_inline_bg,
                    );
                }
            }
            OwnedMdInline::Image { alt, url } => {
                let label = if alt.is_empty() {
                    "[图片]".to_owned()
                } else {
                    format!("[图片: {alt}]")
                };
                if !url.is_empty() {
                    let mut r = rt.link(label, url.clone()).text_color(accent);
                    if style.bold {
                        r = r.font_weight(FontWeight::BOLD);
                    }
                    let _ = r;
                } else {
                    let _ = rt.text(label).text_color(muted_color);
                }
            }
        }
    }
}

fn emit_styled_leaf(
    rt: &mut cpui::RichTextUi<'_, '_, String>,
    text: &str,
    style: InlineStyle<'_>,
    base_color: Color,
    muted_color: Color,
    accent: Color,
    code_inline_bg: Color,
) {
    if let Some(url) = style.link_url {
        let mut r = rt.link(text, url.to_owned()).text_color(accent);
        if style.code {
            r = r.mono().bg(code_inline_bg);
        }
        if style.bold {
            r = r.font_weight(FontWeight::BOLD);
        }
        if style.italic {
            r = r.italic();
        }
        if style.strike {
            r = r.line_through();
        }
        let _ = r;
    } else if style.code {
        let mut r = rt.code(text).mono().text_color(base_color);
        if style.bold {
            r = r.font_weight(FontWeight::BOLD);
        }
        if style.italic {
            r = r.italic();
        }
        if style.strike {
            r = r.line_through();
        }
        let _ = r;
    } else {
        let color = if style.strike {
            muted_color
        } else {
            base_color
        };
        let mut r = rt.text(text).text_color(color);
        if style.bold {
            r = r.font_weight(FontWeight::BOLD);
        }
        if style.italic {
            r = r.italic();
        }
        if style.strike {
            r = r.line_through();
        }
        let _ = r;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_inline_rich_text(
    ui: &mut Ui<'_>,
    nodes: &[OwnedMdInline],
    size: f32,
    line_height: f32,
    bold_default: bool,
    muted: bool,
    align: Option<Align>,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let code_inline_bg = t.foreground.alpha(if is_dark { 0.12 } else { 0.075 });
    let base_color = if muted {
        t.muted_foreground
    } else {
        t.foreground
    };
    let muted_color = t.muted_foreground;
    let accent = t.accent;

    let mut rt_theme = t;
    rt_theme.muted = code_inline_bg;
    rt_theme.accent = accent;

    let clicked = ui.with_theme(rt_theme, |ui| {
        let mut rich = ui
            .rich_text::<String>(|rt| {
                emit_inline_nodes(
                    rt,
                    nodes,
                    InlineStyle {
                        bold: bold_default,
                        italic: false,
                        strike: false,
                        code: false,
                        link_url: None,
                    },
                    base_color,
                    muted_color,
                    accent,
                    code_inline_bg,
                );
            })
            .w_fill()
            .text_size(size)
            .line_height(line_height)
            .selectable();
        if let Some(a) = align {
            rich = rich.text_align(a);
        }
        rich.clicked_key()
    });

    if let Some(url) = clicked {
        *out_action = Some(MarkdownAction::OpenLink(url));
    }
}

// ---------------------------------------------------------------------------
// Winc Water-Filling Table Layout
// ---------------------------------------------------------------------------

const TABLE_CELL_H_PAD: f32 = 8.0;
const TABLE_MIN_COL_FLOOR: f32 = 48.0;
const TABLE_MIN_COL_CAP: f32 = 108.0;
const TABLE_MAX_COL_CAP: f32 = 260.0;
const TABLE_HSCROLL_COL_CAP: f32 = 176.0;

fn estimate_cell_visual_width(cell: &str, is_header: bool) -> f32 {
    let plain = plain_inline_text(cell);
    let ascii_w = if is_header { 7.3 } else { 6.8 };
    let cjk_w = if is_header { 12.2 } else { 11.6 };
    let mut w = 0.0_f32;
    for ch in plain.chars() {
        if ch.is_ascii() {
            w += ascii_w;
        } else {
            w += cjk_w;
        }
    }
    // Slight bonus for inline code pill horizontal padding
    if cell.contains('`') {
        w += 6.0;
    }
    w + TABLE_CELL_H_PAD * 2.0
}

pub(crate) fn estimate_table_col_bounds(header: &[String], rows: &[Vec<String>]) -> (Vec<f32>, Vec<f32>) {
    let cols = header.len().max(1);
    let mut natural = vec![TABLE_MIN_COL_FLOOR; cols];
    for (c, cell) in header.iter().enumerate() {
        natural[c] = natural[c].max(estimate_cell_visual_width(cell, true));
    }
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            if c < cols {
                natural[c] = natural[c].max(estimate_cell_visual_width(cell, false));
            }
        }
    }
    let col_mins = natural
        .iter()
        .map(|&n| n.clamp(TABLE_MIN_COL_FLOOR, TABLE_MIN_COL_CAP))
        .collect();
    let col_maxs = natural
        .iter()
        .map(|&n| n.clamp(TABLE_MIN_COL_FLOOR, TABLE_MAX_COL_CAP))
        .collect();
    (col_mins, col_maxs)
}

/// Winc water-filling table column width solver adapted for narrow AI sidebars.
///
/// Returns `(col_widths, needs_hscroll)`:
/// - If `sum(col_mins) <= avail_w - 2.0`: columns fit 100% inside the sidebar (`needs_hscroll = false`)
///   and extra horizontal space is water-filled up to `col_maxs`, then distributed proportionally
///   if the table is still narrower than the container.
/// - If `sum(col_mins) > avail_w - 2.0`: refuses to crush cells into unreadable vertical strips;
///   returns comfortable readable column widths with `needs_hscroll = true` so the caller wraps
///   the table in a horizontal scroll container.
pub fn compute_table_column_widths(
    col_mins: &[f32],
    col_maxs: &[f32],
    avail_w: f32,
) -> (Vec<f32>, bool) {
    let n = col_mins.len();
    if n == 0 {
        return (Vec::new(), false);
    }
    let budget = (avail_w - 2.0).max(160.0);
    let sum_min: f32 = col_mins.iter().sum();

    if sum_min > budget {
        let widths = col_mins
            .iter()
            .zip(col_maxs.iter())
            .map(|(&lo, &hi)| hi.min(TABLE_HSCROLL_COL_CAP).max(lo).round())
            .collect();
        return (widths, true);
    }

    let mut widths = col_mins.to_vec();
    let mut remaining = budget - sum_min;

    // Water-fill up to each column's natural max width
    for _ in 0..n {
        if remaining <= 0.5 {
            break;
        }
        let mut total_headroom = 0.0_f32;
        for c in 0..n {
            let headroom = (col_maxs[c] - widths[c]).max(0.0);
            total_headroom += headroom;
        }
        if total_headroom <= 0.5 {
            break;
        }
        let mut spent = 0.0_f32;
        for c in 0..n {
            let headroom = (col_maxs[c] - widths[c]).max(0.0);
            if headroom > 0.0 {
                let share = (remaining * (headroom / total_headroom)).min(headroom);
                widths[c] += share;
                spent += share;
            }
        }
        remaining = (remaining - spent).max(0.0);
        if spent <= 0.1 {
            break;
        }
    }

    // If the entire table is still narrower than `budget`, stretch proportionally to fill cleanly
    if remaining > 0.5 {
        let cur_sum: f32 = widths.iter().sum::<f32>().max(1.0);
        for w in &mut widths {
            *w += remaining * (*w / cur_sum);
        }
    }

    (widths, false)
}

// ---------------------------------------------------------------------------
// Cached Parsed AST + Pre-lexed Syntax Spans
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct CachedMdTable {
    aligns: Vec<TableAlign>,
    header: Vec<Vec<OwnedMdInline>>,
    rows: Vec<Vec<Vec<OwnedMdInline>>>,
    col_mins: Vec<f32>,
    col_maxs: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedMdListItem {
    indent_level: u8,
    kind: MdListKind,
    checked: Option<bool>,
    inlines: Vec<OwnedMdInline>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedMdCodeBlock {
    code: String,
    badge_label: String,
    line_count: usize,
    closed: bool,
    plugin_file: Option<String>,
    /// Pre-lexed syntax spans for each line of `code`.
    line_spans: Vec<Vec<HighlightSpan>>,
}

#[derive(Debug, Clone, PartialEq)]
enum CachedMdBlock {
    Heading {
        level: u8,
        inlines: Vec<OwnedMdInline>,
    },
    Paragraph(Vec<OwnedMdInline>),
    Table(CachedMdTable),
    List(Vec<CachedMdListItem>),
    Blockquote {
        alert: Option<MdAlert>,
        blocks: Vec<CachedMdBlock>,
    },
    Rule,
    CodeBlock(CachedMdCodeBlock),
}

#[derive(Debug, Clone)]
struct StreamingOpenCodeState {
    fence_char: u8,
    fence_len: usize,
    lang: String,
    syntax_lang: SyntaxLang,
    /// Byte offset inside `tail` up to which finalized lines have already been lexed.
    lexed_lines_end_in_tail: usize,
    /// Number of finalized (newline-terminated) code lines in `line_spans`.
    finalized_line_count: usize,
    /// Byte length of `cb.code` covering the first `finalized_line_count` lines.
    finalized_code_byte_len: usize,
}

#[derive(Default)]
struct CachedMarkdownState {
    src_len: usize,
    src_hash: u64,
    was_streaming: bool,
    /// Byte offset in `src` up to which `stable_blocks` are permanently frozen (always 0 or right after `\n`).
    stable_byte_end: usize,
    /// Fast sample hash of `&src[..stable_byte_end]` to verify append-only streaming.
    stable_prefix_hash: u64,
    /// Fast sample hash of `&tail[..lexed_lines_end_in_tail]` for open trailing code block verification.
    open_code_prefix_hash: u64,
    stable_blocks: Vec<Arc<CachedMdBlock>>,
    tail_blocks: Vec<Arc<CachedMdBlock>>,
    tail_open_code: Option<StreamingOpenCodeState>,
    blocks: Arc<Vec<Arc<CachedMdBlock>>>,
}

fn fast_md_hash(src: &str) -> u64 {
    let bytes = src.as_bytes();
    let mut h: u64 = 0xcbf29ce484222325 ^ (bytes.len() as u64);
    let mix = |acc: &mut u64, chunk: &[u8]| {
        let mut i = 0;
        while i + 8 <= chunk.len() {
            let v = u64::from_ne_bytes(chunk[i..i + 8].try_into().unwrap());
            *acc = (*acc ^ v).wrapping_mul(0x100000001b3);
            i += 8;
        }
        while i < chunk.len() {
            *acc = (*acc ^ chunk[i] as u64).wrapping_mul(0x100000001b3);
            i += 1;
        }
    };
    if bytes.len() <= 16_384 {
        mix(&mut h, bytes);
    } else {
        mix(&mut h, &bytes[..1024]);
        mix(&mut h, &bytes[bytes.len() - 1024..]);
        let stride = bytes.len() / 32;
        for step in 1..32 {
            let start = step * stride;
            let end = (start + 32).min(bytes.len());
            mix(&mut h, &bytes[start..end]);
        }
    }
    h
}

/// O(1) bounded sample hash (reads at most 768 bytes) for validating append-only streaming prefixes.
fn fast_md_prefix_sample_hash(prefix: &str) -> u64 {
    let bytes = prefix.as_bytes();
    let mut h: u64 = 0xcbf29ce484222325 ^ (bytes.len() as u64);
    let mix = |acc: &mut u64, chunk: &[u8]| {
        let mut i = 0;
        while i + 8 <= chunk.len() {
            let v = u64::from_ne_bytes(chunk[i..i + 8].try_into().unwrap());
            *acc = (*acc ^ v).wrapping_mul(0x100000001b3);
            i += 8;
        }
        while i < chunk.len() {
            *acc = (*acc ^ chunk[i] as u64).wrapping_mul(0x100000001b3);
            i += 1;
        }
    };
    if bytes.len() <= 768 {
        mix(&mut h, bytes);
    } else {
        mix(&mut h, &bytes[..256]);
        mix(&mut h, &bytes[bytes.len() - 256..]);
        let stride = bytes.len() / 16;
        for step in 1..16 {
            let start = step * stride;
            let end = (start + 16).min(bytes.len());
            mix(&mut h, &bytes[start..end]);
        }
    }
    h
}

fn parsed_block_line_range(blk: &ParsedBlock) -> (usize, usize) {
    match blk {
        ParsedBlock::Heading {
            start_line,
            end_line,
            ..
        }
        | ParsedBlock::Paragraph {
            start_line,
            end_line,
            ..
        }
        | ParsedBlock::Table {
            start_line,
            end_line,
            ..
        }
        | ParsedBlock::List {
            start_line,
            end_line,
            ..
        }
        | ParsedBlock::Blockquote {
            start_line,
            end_line,
            ..
        }
        | ParsedBlock::CodeBlock {
            start_line,
            end_line,
            ..
        } => (*start_line, *end_line),
        ParsedBlock::Rule { start_line } => (*start_line, *start_line),
    }
}

fn parse_fence_open_local(trimmed: &str) -> Option<(u8, usize, String)> {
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
    if first == b'`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_owned();
    Some((first, fence_len, lang))
}

fn is_fence_close_local(trimmed: &str, fence_char: u8, fence_len: usize) -> bool {
    let close_len = trimmed.bytes().take_while(|&b| b == fence_char).count();
    close_len >= fence_len && trimmed[close_len..].trim().is_empty()
}

fn code_badge_label(lang: &str, plugin_file: Option<&str>) -> String {
    if let Some(fname) = plugin_file {
        fname.to_owned()
    } else if !lang.trim().is_empty() {
        lang.trim().to_ascii_lowercase()
    } else {
        "code".to_owned()
    }
}

fn collect_line_spans(s: &str) -> Vec<(usize, usize, bool)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    for seg in s.split_inclusive('\n') {
        let ended_nl = seg.ends_with('\n');
        let end = offset + seg.len();
        out.push((offset, end, ended_nl));
        offset = end;
    }
    out
}

impl CachedMarkdownState {
    fn rebuild_combined(&mut self) {
        let mut combined = Vec::with_capacity(self.stable_blocks.len() + self.tail_blocks.len());
        combined.extend(self.stable_blocks.iter().cloned());
        combined.extend(self.tail_blocks.iter().cloned());
        self.blocks = Arc::new(combined);
    }

    fn reset_full(&mut self, src: &str, src_hash: u64, is_streaming: bool) {
        self.src_len = src.len();
        self.src_hash = src_hash;
        self.was_streaming = is_streaming;
        self.stable_byte_end = 0;
        self.stable_prefix_hash = 0;
        self.open_code_prefix_hash = 0;
        self.stable_blocks.clear();
        self.tail_blocks.clear();
        self.tail_open_code = None;
        if is_streaming {
            self.update_streaming_tail(src);
        } else {
            self.tail_blocks = build_cached_md_blocks(src)
                .into_iter()
                .map(Arc::new)
                .collect();
            self.rebuild_combined();
        }
    }

    fn update(&mut self, src: &str, is_streaming: bool) -> Arc<Vec<Arc<CachedMdBlock>>> {
        let src_len = src.len();
        let src_hash = fast_md_hash(src);

        if !is_streaming {
            // Once streaming ends (or for static messages), ensure 100% parity with full parse
            // and keep an O(1) cache hit on all subsequent steady frames.
            if !self.was_streaming
                && self.src_len == src_len
                && self.src_hash == src_hash
                && (!self.blocks.is_empty() || src.trim().is_empty())
            {
                return Arc::clone(&self.blocks);
            }
            self.reset_full(src, src_hash, false);
            return Arc::clone(&self.blocks);
        }

        // Exact streaming cache hit (same text across convergence passes / idle frames)
        if self.was_streaming
            && self.src_len == src_len
            && self.src_hash == src_hash
            && (!self.blocks.is_empty() || src.trim().is_empty())
        {
            return Arc::clone(&self.blocks);
        }

        // Verify append-only prefix integrity before incremental update
        let prefix_valid = self.was_streaming
            && self.stable_byte_end <= src_len
            && src.is_char_boundary(self.stable_byte_end)
            && (self.stable_byte_end == 0 || src.as_bytes()[self.stable_byte_end - 1] == b'\n')
            && fast_md_prefix_sample_hash(&src[..self.stable_byte_end]) == self.stable_prefix_hash;

        if !prefix_valid {
            self.reset_full(src, src_hash, true);
            return Arc::clone(&self.blocks);
        }

        self.src_len = src_len;
        self.src_hash = src_hash;
        self.was_streaming = true;

        // Fast path: incrementally lex newly appended lines of an open trailing CodeBlock!
        if self.try_incremental_open_code_update(src) {
            return Arc::clone(&self.blocks);
        }

        self.tail_open_code = None;
        self.update_streaming_tail(src);
        Arc::clone(&self.blocks)
    }

    fn try_incremental_open_code_update(&mut self, src: &str) -> bool {
        let Some(st) = self.tail_open_code.as_mut() else {
            return false;
        };
        if self.tail_blocks.len() != 1 {
            return false;
        }
        let rel_tail = &src[self.stable_byte_end..];
        if rel_tail.len() < st.lexed_lines_end_in_tail
            || !rel_tail.is_char_boundary(st.lexed_lines_end_in_tail)
            || fast_md_prefix_sample_hash(&rel_tail[..st.lexed_lines_end_in_tail])
                != self.open_code_prefix_hash
        {
            return false;
        }

        let unlexed = &rel_tail[st.lexed_lines_end_in_tail..];
        // If any newly arrived line closes the fence, fall back to full tail parse so the block
        // closes and freezes into `stable_blocks`.
        for seg in unlexed.split_inclusive('\n') {
            let ended_nl = seg.ends_with('\n');
            let raw = seg.strip_suffix('\n').unwrap_or(seg);
            let line = if ended_nl {
                raw.strip_suffix('\r').unwrap_or(raw)
            } else {
                raw
            };
            if is_fence_close_local(line.trim(), st.fence_char, st.fence_len) {
                return false;
            }
        }

        // Release our shared `blocks` Arc so `tail_blocks[0]` has strong_count == 1 (zero clone!).
        self.blocks = Arc::new(Vec::new());
        let CachedMdBlock::CodeBlock(cb) = Arc::make_mut(&mut self.tail_blocks[0]) else {
            return false;
        };

        cb.code.truncate(st.finalized_code_byte_len);
        cb.line_spans.truncate(st.finalized_line_count);

        for seg in unlexed.split_inclusive('\n') {
            let ended_nl = seg.ends_with('\n');
            let raw = seg.strip_suffix('\n').unwrap_or(seg);
            let line = if ended_nl {
                raw.strip_suffix('\r').unwrap_or(raw)
            } else {
                raw
            };
            if !cb.line_spans.is_empty() {
                cb.code.push('\n');
            }
            cb.code.push_str(line);
            let mut spans = Vec::new();
            if !line.is_empty() {
                highlight_line(st.syntax_lang, line, &mut spans);
            }
            cb.line_spans.push(spans);
            if ended_nl {
                st.finalized_line_count = cb.line_spans.len();
                st.finalized_code_byte_len = cb.code.len();
                st.lexed_lines_end_in_tail += seg.len();
            }
        }

        if cb.line_spans.is_empty() {
            cb.line_spans.push(Vec::new());
        }
        cb.line_count = cb.line_spans.len().max(1);
        cb.closed = false;
        cb.plugin_file = detect_plugin_file(&st.lang, &cb.code);
        cb.badge_label = code_badge_label(&st.lang, cb.plugin_file.as_deref());

        let new_prefix_end = st.lexed_lines_end_in_tail;
        self.open_code_prefix_hash = fast_md_prefix_sample_hash(&rel_tail[..new_prefix_end]);
        self.rebuild_combined();
        true
    }

    fn update_streaming_tail(&mut self, src: &str) {
        let tail = &src[self.stable_byte_end..];
        let tail_lines = collect_line_spans(tail);
        let parsed_tail = parse_gfm_blocks(tail);

        // Determine how many leading top-level blocks in `parsed_tail` are permanently finalized
        // (cannot be altered or merged by any future appended streaming tokens).
        let mut freeze_count = 0usize;
        let mut cut_in_tail = 0usize;

        for (k, blk) in parsed_tail.iter().enumerate() {
            let (_start_line, end_line) = parsed_block_line_range(blk);
            if end_line == 0 || end_line > tail_lines.len() || !tail_lines[end_line - 1].2 {
                break;
            }

            let can_freeze_cut: Option<usize> = match blk {
                ParsedBlock::CodeBlock { closed: true, .. }
                | ParsedBlock::Heading { .. }
                | ParsedBlock::Rule { .. } => Some(tail_lines[end_line - 1].1),
                _ => {
                    // Check if a complete blank line follows `end_line`
                    let after_blank = tail_lines.get(end_line).and_then(|&(s, e, nl)| {
                        (nl && tail[s..e].trim().is_empty()).then_some(e)
                    });
                    if let Some(blank_end) = after_blank {
                        Some(blank_end)
                    } else if let Some(next_blk) = parsed_tail.get(k + 1) {
                        let (next_start, _) = parsed_block_line_range(next_blk);
                        let req_line = if matches!(next_blk, ParsedBlock::Table { .. }) {
                            next_start + 1
                        } else {
                            next_start
                        };
                        if req_line > 0
                            && req_line <= tail_lines.len()
                            && tail_lines[req_line - 1].2
                            && next_start > 0
                            && next_start <= tail_lines.len()
                        {
                            Some(tail_lines[next_start - 1].0)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            };

            if let Some(next_cut) = can_freeze_cut {
                freeze_count = k + 1;
                cut_in_tail = next_cut;
            } else {
                break;
            }
        }

        let mut iter = parsed_tail.into_iter();
        let frozen_parsed: Vec<ParsedBlock> = iter.by_ref().take(freeze_count).collect();
        let remaining_parsed: Vec<ParsedBlock> = iter.collect();

        if !frozen_parsed.is_empty() {
            for blk in convert_parsed_blocks(frozen_parsed) {
                self.stable_blocks.push(Arc::new(blk));
            }
            self.stable_byte_end += cut_in_tail;
            self.stable_prefix_hash = fast_md_prefix_sample_hash(&src[..self.stable_byte_end]);
        }

        // Check if the sole remaining tail block is an unclosed fenced CodeBlock whose opening
        // fence line already ended with `\n` — arm incremental per-line lexing for future tokens.
        self.tail_open_code = None;
        if remaining_parsed.len() == 1
            && let ParsedBlock::CodeBlock {
                closed: false,
                start_line,
                ..
            } = &remaining_parsed[0]
            && *start_line >= 1
            && *start_line <= tail_lines.len()
        {
            let (open_s, open_e, open_nl) = tail_lines[*start_line - 1];
            if open_nl && open_s >= cut_in_tail {
                let open_line = tail[open_s..open_e]
                    .strip_suffix('\n')
                    .unwrap_or(&tail[open_s..open_e]);
                let open_line = open_line.strip_suffix('\r').unwrap_or(open_line);
                if let Some((fence_char, fence_len, lang)) =
                    parse_fence_open_local(open_line.trim())
                {
                    let rel_tail = &src[self.stable_byte_end..];
                    let body_start_in_tail = open_e - cut_in_tail;
                    let mut finalized_line_count = 0usize;
                    let mut finalized_code_byte_len = 0usize;
                    let mut lexed_lines_end_in_tail = body_start_in_tail;
                    for seg in rel_tail[body_start_in_tail..].split_inclusive('\n') {
                        if !seg.ends_with('\n') {
                            break;
                        }
                        let raw = seg.strip_suffix('\n').unwrap_or(seg);
                        let line = raw.strip_suffix('\r').unwrap_or(raw);
                        if finalized_line_count > 0 {
                            finalized_code_byte_len += 1;
                        }
                        finalized_code_byte_len += line.len();
                        finalized_line_count += 1;
                        lexed_lines_end_in_tail += seg.len();
                    }
                    let syntax_lang = lang_from_fence(&lang);
                    self.open_code_prefix_hash =
                        fast_md_prefix_sample_hash(&rel_tail[..lexed_lines_end_in_tail]);
                    self.tail_open_code = Some(StreamingOpenCodeState {
                        fence_char,
                        fence_len,
                        lang,
                        syntax_lang,
                        lexed_lines_end_in_tail,
                        finalized_line_count,
                        finalized_code_byte_len,
                    });
                }
            }
        }

        self.tail_blocks = convert_parsed_blocks(remaining_parsed)
            .into_iter()
            .map(Arc::new)
            .collect();
        self.rebuild_combined();
    }
}

/// Verifies that incremental streaming Markdown parsing across `chunks` produces a 100% identical
/// cached AST (including syntax-highlighted code spans) to a full parse of the concatenated source,
/// returning `(final_stable_byte_end, frozen_block_count)` for regression tests.
pub fn debug_verify_streaming_cache_parity(chunks: &[&str]) -> Result<(usize, usize), String> {
    let mut state = CachedMarkdownState::default();
    let mut acc = String::new();
    for (step, chunk) in chunks.iter().enumerate() {
        acc.push_str(chunk);
        let streamed = state.update(&acc, true);
        let full = build_cached_md_blocks(&acc);
        let streamed_plain: Vec<CachedMdBlock> =
            streamed.iter().map(|b| (**b).clone()).collect();
        if streamed_plain != full {
            return Err(format!(
                "streaming mismatch at step {step} (len={}):\nstreamed={streamed_plain:?}\nfull={full:?}",
                acc.len()
            ));
        }
    }
    let stable_end = state.stable_byte_end;
    let frozen_count = state.stable_blocks.len();
    let finished = state.update(&acc, false);
    let full = build_cached_md_blocks(&acc);
    let finished_plain: Vec<CachedMdBlock> = finished.iter().map(|b| (**b).clone()).collect();
    if finished_plain != full {
        return Err(format!(
            "post-stream mismatch:\nfinished={finished_plain:?}\nfull={full:?}"
        ));
    }
    Ok((stable_end, frozen_count))
}

fn convert_parsed_blocks(parsed: Vec<ParsedBlock>) -> Vec<CachedMdBlock> {
    parsed
        .into_iter()
        .map(|blk| match blk {
            ParsedBlock::Heading { level, text, .. } => CachedMdBlock::Heading {
                level,
                inlines: parse_owned_inlines(&text),
            },
            ParsedBlock::Paragraph { text, .. } => {
                CachedMdBlock::Paragraph(parse_owned_inlines(&text))
            }
            ParsedBlock::Table {
                aligns,
                header,
                rows,
                ..
            } => {
                let row_cells: Vec<Vec<String>> = rows.into_iter().map(|(_, c)| c).collect();
                let (col_mins, col_maxs) = estimate_table_col_bounds(&header, &row_cells);
                let header_inlines = header
                    .iter()
                    .map(|c| parse_owned_inlines(c))
                    .collect();
                let row_inlines = row_cells
                    .iter()
                    .map(|r| r.iter().map(|c| parse_owned_inlines(c)).collect())
                    .collect();
                CachedMdBlock::Table(CachedMdTable {
                    aligns,
                    header: header_inlines,
                    rows: row_inlines,
                    col_mins,
                    col_maxs,
                })
            }
            ParsedBlock::List { items, .. } => CachedMdBlock::List(
                items
                    .into_iter()
                    .map(|item| CachedMdListItem {
                        indent_level: item.indent_level,
                        kind: item.kind,
                        checked: item.checked,
                        inlines: parse_owned_inlines(&item.text),
                    })
                    .collect(),
            ),
            ParsedBlock::Blockquote { alert, blocks, .. } => CachedMdBlock::Blockquote {
                alert,
                blocks: convert_parsed_blocks(blocks),
            },
            ParsedBlock::Rule { .. } => CachedMdBlock::Rule,
            ParsedBlock::CodeBlock {
                lang,
                code,
                closed,
                plugin_file,
                ..
            } => {
                let syntax_lang = lang_from_fence(&lang);
                let badge_label = if let Some(fname) = plugin_file.as_deref() {
                    fname.to_owned()
                } else if !lang.trim().is_empty() {
                    lang.trim().to_ascii_lowercase()
                } else {
                    "code".to_owned()
                };
                let line_count = code.split('\n').count().max(1);
                let line_spans: Vec<Vec<HighlightSpan>> = code
                    .split('\n')
                    .map(|line| {
                        let mut spans = Vec::new();
                        if !line.is_empty() {
                            highlight_line(syntax_lang, line, &mut spans);
                        }
                        spans
                    })
                    .collect();
                CachedMdBlock::CodeBlock(CachedMdCodeBlock {
                    code,
                    badge_label,
                    line_count,
                    closed,
                    plugin_file,
                    line_spans,
                })
            }
        })
        .collect()
}

fn build_cached_md_blocks(src: &str) -> Vec<CachedMdBlock> {
    convert_parsed_blocks(parse_gfm_blocks(src))
}

fn alert_color(alert: MdAlert, is_dark: bool) -> Color {
    let (light, night) = match alert {
        MdAlert::Note => (0x0969da, 0x4493f8),
        MdAlert::Tip => (0x1a7f37, 0x3fb950),
        MdAlert::Important => (0x8250df, 0xab7df8),
        MdAlert::Warning => (0x9a6700, 0xd29922),
        MdAlert::Caution => (0xd1242f, 0xf85149),
    };
    Color::hex(if is_dark { night } else { light })
}

fn alert_icon(alert: MdAlert) -> IconName {
    match alert {
        MdAlert::Note => IconName::Info,
        MdAlert::Tip => IconName::Zap,
        MdAlert::Important => IconName::Bell,
        MdAlert::Warning => IconName::Warning,
        MdAlert::Caution => IconName::Alert,
    }
}

fn cpui_align(align: TableAlign) -> Align {
    match align {
        TableAlign::None | TableAlign::Left => Align::Start,
        TableAlign::Center => Align::Center,
        TableAlign::Right => Align::End,
    }
}

// ---------------------------------------------------------------------------
// Public Rendering API
// ---------------------------------------------------------------------------

/// Renders Markdown content inside the AI assistant panel (non-streaming default), returning any
/// user-triggered action (copy code, save FloatSuite plugin, or open link).
pub fn show_markdown(
    ui: &mut Ui<'_>,
    msg_id: u64,
    src: &str,
    out_action: &mut Option<MarkdownAction>,
) {
    show_markdown_streaming(ui, msg_id, src, false, out_action);
}

/// Renders Markdown content inside the AI assistant panel with streaming awareness.
///
/// When `is_streaming` is `true`, unclosed fenced JS plugin code blocks hide the `保存插件`
/// button until either the closing fence arrives or streaming finishes.
pub fn show_markdown_streaming(
    ui: &mut Ui<'_>,
    msg_id: u64,
    src: &str,
    is_streaming: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let blocks = ui.local_mut(
        ("md_parse_cache", msg_id),
        CachedMarkdownState::default,
        |cache| cache.update(src, is_streaming),
    );

    render_top_blocks(
        ui,
        msg_id,
        0,
        &blocks,
        is_dark,
        is_streaming,
        false,
        out_action,
    );
}

/// Returns whether `block` can be merged with adjacent prose blocks into one unified selectable
/// `cpui::RichText` so users can drag-select across arbitrary paragraphs, subheadings (H4–H6),
/// and plain bullet/ordered list items without hitting single-block selection walls.
fn is_mergeable_prose_block(block: &CachedMdBlock) -> bool {
    match block {
        CachedMdBlock::Paragraph(_) => true,
        CachedMdBlock::Heading { level, .. } => *level >= 4,
        CachedMdBlock::List(items) => items.iter().all(|it| it.checked.is_none()),
        _ => false,
    }
}

/// Renders a contiguous slice of prose blocks (`Paragraph`, `H4..=H6`, plain `List`) inside one
/// single `.selectable()` `RichText`, preserving exact inline styling (bold, italic, inline code
/// pills, links, strikethrough, muted list markers) while allowing free multi-paragraph selection.
fn render_merged_prose_blocks<B: std::ops::Deref<Target = CachedMdBlock>>(
    ui: &mut Ui<'_>,
    blocks: &[B],
    in_muted_quote: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let code_inline_bg = t.foreground.alpha(if is_dark { 0.12 } else { 0.075 });
    let base_color = if in_muted_quote {
        t.muted_foreground
    } else {
        t.foreground
    };
    let muted_color = t.muted_foreground;
    let accent = t.accent;
    let (sz, lh) = if in_muted_quote {
        (12.0, 18.0)
    } else {
        (12.5, 19.0)
    };

    let mut rt_theme = t;
    rt_theme.muted = code_inline_bg;
    rt_theme.accent = accent;

    let clicked = ui.with_theme(rt_theme, |ui| {
        ui.rich_text::<String>(|rt| {
            for (i, blk) in blocks.iter().enumerate() {
                if i > 0 {
                    let prev_is_heading =
                        matches!(&*blocks[i - 1], CachedMdBlock::Heading { .. });
                    let sep = if prev_is_heading { "\n" } else { "\n\n" };
                    rt.text(sep);
                }
                match &**blk {
                    CachedMdBlock::Paragraph(inlines) => {
                        emit_inline_nodes(
                            rt,
                            inlines,
                            InlineStyle {
                                bold: false,
                                italic: false,
                                strike: false,
                                code: false,
                                link_url: None,
                            },
                            base_color,
                            muted_color,
                            accent,
                            code_inline_bg,
                        );
                    }
                    CachedMdBlock::Heading { level, inlines } => {
                        let heading_color = if *level >= 5 || in_muted_quote {
                            muted_color
                        } else {
                            base_color
                        };
                        emit_inline_nodes(
                            rt,
                            inlines,
                            InlineStyle {
                                bold: true,
                                italic: false,
                                strike: false,
                                code: false,
                                link_url: None,
                            },
                            heading_color,
                            muted_color,
                            accent,
                            code_inline_bg,
                        );
                    }
                    CachedMdBlock::List(items) => {
                        for (item_i, item) in items.iter().enumerate() {
                            if item_i > 0 {
                                rt.text("\n");
                            }
                            if item.indent_level > 0 {
                                let indent = "  ".repeat(usize::from(item.indent_level));
                                rt.text(indent);
                            }
                            match &item.kind {
                                MdListKind::Bullet => {
                                    let bullet = match item.indent_level {
                                        0 => "• ",
                                        1 => "◦ ",
                                        _ => "▪ ",
                                    };
                                    rt.text(bullet).text_color(if item.indent_level == 0 {
                                        base_color
                                    } else {
                                        muted_color
                                    });
                                }
                                MdListKind::Ordered(marker) => {
                                    rt.text(marker)
                                        .tabular_nums(true)
                                        .text_color(muted_color);
                                    rt.text(" ").text_color(muted_color);
                                }
                            }
                            emit_inline_nodes(
                                rt,
                                &item.inlines,
                                InlineStyle {
                                    bold: false,
                                    italic: false,
                                    strike: false,
                                    code: false,
                                    link_url: None,
                                },
                                base_color,
                                muted_color,
                                accent,
                                code_inline_bg,
                            );
                        }
                    }
                    _ => {}
                }
            }
        })
        .text_size(sz)
        .line_height(lh)
        .w_fill()
        .selectable()
        .clicked_key()
    });
    if let Some(url) = clicked {
        *out_action = Some(MarkdownAction::OpenLink(url));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_top_blocks(
    ui: &mut Ui<'_>,
    msg_id: u64,
    scope_key: u64,
    blocks: &[Arc<CachedMdBlock>],
    is_dark: bool,
    is_streaming: bool,
    in_muted_quote: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    render_blocks_generic(
        ui,
        msg_id,
        scope_key,
        blocks,
        is_dark,
        is_streaming,
        in_muted_quote,
        out_action,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_blocks(
    ui: &mut Ui<'_>,
    msg_id: u64,
    scope_key: u64,
    blocks: &[CachedMdBlock],
    is_dark: bool,
    is_streaming: bool,
    in_muted_quote: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    // Borrow each slice element without cloning by passing a thin Ref wrapper.
    #[repr(transparent)]
    struct BlockRef<'a>(&'a CachedMdBlock);
    impl std::ops::Deref for BlockRef<'_> {
        type Target = CachedMdBlock;
        fn deref(&self) -> &Self::Target {
            self.0
        }
    }
    let refs: Vec<BlockRef<'_>> = blocks.iter().map(BlockRef).collect();
    render_blocks_generic(
        ui,
        msg_id,
        scope_key,
        &refs,
        is_dark,
        is_streaming,
        in_muted_quote,
        out_action,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_blocks_generic<B: std::ops::Deref<Target = CachedMdBlock>>(
    ui: &mut Ui<'_>,
    msg_id: u64,
    scope_key: u64,
    blocks: &[B],
    is_dark: bool,
    is_streaming: bool,
    in_muted_quote: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let gap = if scope_key == 0 { 7 } else { 5 };

    ui.column().w_fill().min_w(0).gap(gap).children(|ui| {
        let mut idx = 0usize;
        while idx < blocks.len() {
            let block_key = scope_key
                .wrapping_mul(31)
                .wrapping_add(idx as u64 + 1);
            if is_mergeable_prose_block(&blocks[idx]) {
                let start = idx;
                while idx < blocks.len() && is_mergeable_prose_block(&blocks[idx]) {
                    idx += 1;
                }
                ui.key(("md_prose", msg_id, block_key), |ui| {
                    render_merged_prose_blocks(ui, &blocks[start..idx], in_muted_quote, out_action);
                });
                continue;
            }
            let block: &CachedMdBlock = &blocks[idx];
            idx += 1;
            ui.key(("md_blk", msg_id, block_key), |ui| match block {
                CachedMdBlock::Heading { level, inlines } => {
                    let (sz, lh, muted) = match level {
                        1 => (15.5, 22.0, false),
                        2 => (14.0, 20.5, false),
                        3 => (13.0, 19.5, false),
                        4 => (12.5, 19.0, false),
                        5 => (12.0, 18.0, true),
                        _ => (11.5, 17.5, true),
                    };
                    ui.column()
                        .w_fill()
                        .min_w(0)
                        .pt(if *level <= 2 { 3 } else { 2 })
                        .gap(if *level == 1 { 4 } else { 0 })
                        .children(|ui| {
                            render_inline_rich_text(
                                ui,
                                inlines,
                                sz,
                                lh,
                                true,
                                muted || in_muted_quote,
                                None,
                                out_action,
                            );
                            if *level == 1 {
                                ui.row()
                                    .w_fill()
                                    .h(1)
                                    .bg(t.border)
                                    .children(|_| {});
                            }
                        });
                }
                CachedMdBlock::Paragraph(inlines) => {
                    let (sz, lh) = if in_muted_quote {
                        (12.0, 18.0)
                    } else {
                        (12.5, 19.0)
                    };
                    render_inline_rich_text(
                        ui,
                        inlines,
                        sz,
                        lh,
                        false,
                        in_muted_quote,
                        None,
                        out_action,
                    );
                }
                CachedMdBlock::Table(tbl) => {
                    show_table_block(ui, msg_id, block_key, tbl, is_dark, out_action);
                }
                CachedMdBlock::List(items) => {
                    show_list_block(
                        ui,
                        msg_id,
                        block_key,
                        items,
                        is_dark,
                        in_muted_quote,
                        out_action,
                    );
                }
                CachedMdBlock::Blockquote { alert, blocks } => {
                    show_blockquote_block(
                        ui,
                        msg_id,
                        block_key,
                        *alert,
                        blocks,
                        is_dark,
                        is_streaming,
                        out_action,
                    );
                }
                CachedMdBlock::Rule => {
                    ui.separator();
                }
                CachedMdBlock::CodeBlock(cb) => {
                    show_code_card(
                        ui,
                        msg_id,
                        block_key,
                        cb,
                        is_dark,
                        is_streaming,
                        out_action,
                    );
                }
            });
        }
    });
}

fn show_table_block(
    ui: &mut Ui<'_>,
    msg_id: u64,
    block_key: u64,
    tbl: &CachedMdTable,
    is_dark: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let avail_w = ui.available_width().max(200.0);
    let (col_widths, needs_hscroll) =
        compute_table_column_widths(&tbl.col_mins, &tbl.col_maxs, avail_w);
    let total_w: f32 = col_widths.iter().sum::<f32>() + 2.0;

    if needs_hscroll {
        ui.key(("md_tbl_scroll", msg_id, block_key), |ui| {
            ui.scroll()
                .flex_row()
                .w_fill()
                .min_w(0)
                .scrollbar(Scrollbar::Auto)
                .scrollbar_gutter()
                .children(|ui| {
                    show_table_card(ui, tbl, &col_widths, Some(total_w), is_dark, out_action);
                });
        });
    } else {
        show_table_card(ui, tbl, &col_widths, None, is_dark, out_action);
    }
}

fn show_table_card(
    ui: &mut Ui<'_>,
    tbl: &CachedMdTable,
    col_widths: &[f32],
    fixed_total_w: Option<f32>,
    is_dark: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let table_bg = if is_dark {
        Color::hex(0x1b1f27)
    } else {
        Color::hex(0xffffff)
    };
    let table_head = t.foreground.alpha(if is_dark { 0.06 } else { 0.04 });
    let table_frame = t.foreground.alpha(if is_dark { 0.14 } else { 0.11 });
    let table_line = t.foreground.alpha(if is_dark { 0.09 } else { 0.07 });
    let col_count = tbl.header.len();
    let stretch_last = fixed_total_w.is_none();

    // Never put `.overflow_hidden()` on auto-height column cards in cpui 0.4.3; use `.rounded_t`
    // on the header row so corners stay clean while height fits content naturally.
    let card = match fixed_total_w {
        Some(w) => ui.column().w(w),
        None => ui.column().w_fill().min_w(0),
    };
    card.rounded(6)
        .border(1.0, table_frame)
        .bg(table_bg)
        .children(|ui| {
            // Header row (Winc shaded top-rounded surface, bold cells, NO vertical lines)
            ui.row()
                .w_fill()
                .rounded_t(5.5)
                .bg(table_head)
                .items_start()
                .children(|ui| {
                    for (c, cell) in tbl.header.iter().enumerate() {
                        let cw = col_widths.get(c).copied().unwrap_or(64.0);
                        let is_last = c + 1 == col_count;
                        let align = cpui_align(
                            tbl.aligns.get(c).copied().unwrap_or(TableAlign::None),
                        );
                        let cell_col = if stretch_last && is_last {
                            ui.column().w_fill().min_w(0)
                        } else {
                            ui.column().w(cw).min_w(0)
                        };
                        cell_col.px(TABLE_CELL_H_PAD).py(6).children(|ui| {
                            render_inline_rich_text(
                                ui,
                                cell,
                                11.5,
                                16.5,
                                true,
                                false,
                                Some(align),
                                out_action,
                            );
                        });
                    }
                });

            // Body rows separated by 1px horizontal dividers ONLY
            for row in &tbl.rows {
                ui.row().w_fill().h(1).bg(table_line).children(|_| {});
                ui.row().w_fill().items_start().children(|ui| {
                    for (c, cell) in row.iter().enumerate() {
                        let cw = col_widths.get(c).copied().unwrap_or(64.0);
                        let is_last = c + 1 == row.len();
                        let align = cpui_align(
                            tbl.aligns.get(c).copied().unwrap_or(TableAlign::None),
                        );
                        let cell_col = if stretch_last && is_last {
                            ui.column().w_fill().min_w(0)
                        } else {
                            ui.column().w(cw).min_w(0)
                        };
                        cell_col.px(TABLE_CELL_H_PAD).py(6).children(|ui| {
                            render_inline_rich_text(
                                ui,
                                cell,
                                11.5,
                                16.5,
                                false,
                                false,
                                Some(align),
                                out_action,
                            );
                        });
                    }
                });
            }
        });
}

fn show_list_block(
    ui: &mut Ui<'_>,
    msg_id: u64,
    block_key: u64,
    items: &[CachedMdListItem],
    is_dark: bool,
    in_muted_quote: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let bullet_color = if in_muted_quote {
        t.muted_foreground
    } else {
        t.foreground
    };
    let check_bg = t.accent;
    let check_border = t.border_strong;
    let check_fg = if is_dark {
        Color::hex(0x0d1117)
    } else {
        t.accent_foreground
    };

    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
        for (item_i, item) in items.iter().enumerate() {
            let indent_px = f32::from(item.indent_level) * 14.0;
            let depth = item.indent_level;
            ui.key(("md_li", msg_id, block_key, item_i), |ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .pl(indent_px)
                    .gap(6)
                    .items_start()
                    .children(|ui| {
                        if let Some(checked) = item.checked {
                            // Crisp geometric read-only task checkbox aligned to first line
                            ui.canvas(14, 19)
                                .pointer_events_none()
                                .paint(move |p| {
                                    let bx = 1.0;
                                    let by = 3.5;
                                    let sz = 12.0;
                                    if checked {
                                        p.rounded(Rect::new(bx, by, sz, sz), 3.0, check_bg);
                                        // Clean checkmark stroke via two tiny rotated bars or segments
                                        p.rounded(Rect::new(bx + 3.0, by + 5.8, 2.6, 1.6), 0.7, check_fg);
                                        p.rounded(Rect::new(bx + 4.8, by + 7.0, 1.8, 1.6), 0.7, check_fg);
                                        p.rounded(Rect::new(bx + 6.0, by + 5.2, 1.8, 1.6), 0.7, check_fg);
                                        p.rounded(Rect::new(bx + 7.2, by + 3.8, 1.8, 1.6), 0.7, check_fg);
                                    } else {
                                        p.rounded(Rect::new(bx, by, sz, sz), 3.0, check_border);
                                        let inner_bg = if is_dark {
                                            Color::hex(0x1b1f27)
                                        } else {
                                            Color::hex(0xfbfbfc)
                                        };
                                        p.rounded(
                                            Rect::new(bx + 1.2, by + 1.2, sz - 2.4, sz - 2.4),
                                            2.0,
                                            inner_bg,
                                        );
                                    }
                                });
                        } else {
                            match &item.kind {
                                MdListKind::Bullet => {
                                    ui.canvas(12, 19)
                                        .pointer_events_none()
                                        .paint(move |p| {
                                            let cx = 6.0;
                                            let cy = 9.5;
                                            match depth {
                                                0 => {
                                                    let r = 2.2;
                                                    p.rounded(
                                                        Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                                                        r,
                                                        bullet_color,
                                                    );
                                                }
                                                1 => {
                                                    let r = 2.2;
                                                    p.rounded(
                                                        Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                                                        r,
                                                        bullet_color.alpha(0.55),
                                                    );
                                                }
                                                _ => {
                                                    let s = 3.8;
                                                    p.rounded(
                                                        Rect::new(
                                                            cx - s / 2.0,
                                                            cy - s / 2.0,
                                                            s,
                                                            s,
                                                        ),
                                                        0.8,
                                                        bullet_color.alpha(0.75),
                                                    );
                                                }
                                            }
                                        });
                                }
                                MdListKind::Ordered(marker) => {
                                    ui.text(marker.as_str())
                                        .text_size(12.0)
                                        .line_height(19.0)
                                        .tabular_nums(true)
                                        .muted();
                                }
                            }
                        }
                        ui.column().w_fill().min_w(0).children(|ui| {
                            let item_muted = in_muted_quote || item.checked == Some(true);
                            render_inline_rich_text(
                                ui,
                                &item.inlines,
                                12.5,
                                19.0,
                                false,
                                item_muted,
                                None,
                                out_action,
                            );
                        });
                    });
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn show_blockquote_block(
    ui: &mut Ui<'_>,
    msg_id: u64,
    block_key: u64,
    alert: Option<MdAlert>,
    blocks: &[CachedMdBlock],
    is_dark: bool,
    is_streaming: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let rail = alert.map_or(t.border_strong, |a| alert_color(a, is_dark));
    let is_plain_quote = alert.is_none();

    ui.row()
        .w_fill()
        .min_w(0)
        .gap(9)
        .items_stretch()
        .children(|ui| {
            ui.column()
                .w(if alert.is_some() { 3 } else { 2 })
                .rounded(1.5)
                .bg(rail)
                .children(|_| {});
            ui.column()
                .w_fill()
                .min_w(0)
                .py(1)
                .gap(4)
                .children(|ui| {
                    if let Some(kind) = alert {
                        ui.row().w_fill().gap(5).items_center().children(|ui| {
                            ui.icon(alert_icon(kind)).size(12).text_color(rail);
                            ui.text(kind.title())
                                .text_size(12.0)
                                .font_bold()
                                .text_color(rail);
                        });
                    }
                    if !blocks.is_empty() {
                        render_blocks(
                            ui,
                            msg_id,
                            block_key,
                            blocks,
                            is_dark,
                            is_streaming,
                            is_plain_quote,
                            out_action,
                        );
                    }
                });
        });
}

fn show_code_card(
    ui: &mut Ui<'_>,
    msg_id: u64,
    block_key: u64,
    cb: &CachedMdCodeBlock,
    is_dark: bool,
    is_streaming: bool,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let header_bg = if is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xf0f2f6)
    };
    let code_bg = if is_dark {
        Color::hex(0x161a22)
    } else {
        Color::hex(0xf7f8fb)
    };
    let now = ui.input().time.unwrap_or_else(Instant::now);
    let copied_at = ui.local(("md_code_copied", msg_id, block_key), || {
        Option::<Instant>::None
    });
    let just_copied =
        copied_at.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2));
    let can_save_plugin = cb.plugin_file.is_some() && (cb.closed || !is_streaming);
    let mut copy_clicked = false;

    // No `.overflow_hidden()` on auto-height cards (cpui 0.4.3 collapse hazard); inner header and
    // footer use `.rounded_t(7)` / `.rounded_b(7)` instead.
    ui.column()
        .w_fill()
        .min_w(0)
        .rounded(8)
        .bg(code_bg)
        .border(1, t.border)
        .children(|ui| {
            // Slim code block top header: file/language badge + line count.
            ui.row()
                .w_fill()
                .h(26)
                .px(9)
                .gap(6)
                .items_center()
                .rounded_t(7)
                .bg(header_bg)
                .children(|ui| {
                    if cb.plugin_file.is_some() {
                        ui.icon(IconName::FileCode).size(13).text_color(t.accent);
                    }
                    ui.row().w_fill().min_w(0).children(|ui| {
                        ui.text(cb.badge_label.as_str())
                            .text_size(11.0)
                            .mono()
                            .muted()
                            .truncate();
                    });
                    if !cb.closed && is_streaming {
                        ui.text("生成中…").text_size(10.5).muted();
                    }
                    ui.text(format_args!("{} 行", cb.line_count))
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                });
            ui.separator();

            // Horizontally scrollable highlighted code body (natural Sizing::Fit width so long
            // JSON/HTTP/curl/stack-trace lines never wrap mid-token in narrow sidebars).
            ui.key(("md_code_scroll", msg_id, block_key), |ui| {
                ui.scroll()
                    .flex_row()
                    .w_fill()
                    .min_w(0)
                    .scrollbar(Scrollbar::Auto)
                    .children(|ui| {
                        ui.column().px(10).py(8).children(|ui| {
                            ui.rich_text::<()>(|rt| {
                                for (line_idx, line) in cb.code.split('\n').enumerate() {
                                    if line_idx > 0 {
                                        rt.text("\n").mono();
                                    }
                                    if line.is_empty() {
                                        // Preserve visual line height for blank lines in code.
                                        rt.text(" ").mono();
                                        continue;
                                    }
                                    let spans = cb
                                        .line_spans
                                        .get(line_idx)
                                        .map(Vec::as_slice)
                                        .unwrap_or(&[]);
                                    let mut cursor = 0usize;
                                    for span in spans {
                                        let start = span.range.start.min(line.len());
                                        let end = span.range.end.min(line.len());
                                        if start > cursor {
                                            rt.text(&line[cursor..start]).mono();
                                        }
                                        if end > start {
                                            let (color, italic) = token_style(span.kind, is_dark);
                                            let run = rt
                                                .text(&line[start..end])
                                                .mono()
                                                .text_color(color);
                                            if italic {
                                                run.italic();
                                            }
                                        }
                                        cursor = cursor.max(end);
                                    }
                                    if cursor < line.len() {
                                        rt.text(&line[cursor..]).mono();
                                    }
                                }
                            })
                            .text_size(11.5)
                            .line_height(17.5)
                            .selectable();
                        });
                    });
            });
            ui.separator();

            // Bottom action footer bar: Copy (with 2s `已复制` feedback) + streaming-gated Save Plugin.
            ui.row()
                .w_fill()
                .h(32)
                .px(9)
                .gap(6)
                .items_center()
                .rounded_b(7)
                .bg(header_bg)
                .children(|ui| {
                    ui.spacer();
                    if just_copied {
                        let ok_color = alert_color(MdAlert::Tip, is_dark);
                        let mut ok_theme = t;
                        ok_theme.foreground = ok_color;
                        ui.with_theme(ok_theme, |ui| {
                            if ui
                                .button("已复制")
                                .icon(IconName::Check)
                                .small()
                                .ghost()
                                .aria_label("已复制代码")
                                .tooltip("已复制到剪贴板")
                                .clicked()
                            {
                                copy_clicked = true;
                            }
                        });
                    } else {
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("复制")
                                .icon(IconName::Copy)
                                .small()
                                .ghost()
                                .aria_label("复制代码")
                                .tooltip("复制代码块")
                                .clicked()
                            {
                                copy_clicked = true;
                            }
                        });
                    }
                    if can_save_plugin
                        && let Some(fname) = cb.plugin_file.as_deref()
                        && ui
                            .button("保存插件")
                            .icon(IconName::Plug)
                            .small()
                            .primary()
                            .aria_label("保存 AI 插件")
                            .tooltip(format_args!(
                                "保存到 .floatsuite/plugins/{fname}/index.js 并热重载"
                            ))
                            .clicked()
                    {
                        *out_action = Some(MarkdownAction::SavePlugin {
                            file_name: fname.to_owned(),
                            source: cb.code.clone(),
                        });
                    }
                });
        });

    if copy_clicked {
        *out_action = Some(MarkdownAction::CopyCode(cb.code.clone()));
        ui.local_mut(
            ("md_code_copied", msg_id, block_key),
            || Option::<Instant>::None,
            |slot| *slot = Some(now),
        );
        ui.request_repaint_after(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::parse::{detect_plugin_file, parse_inlines};
    use super::*;
    use std::borrow::Cow;

    #[test]
    fn parses_headings_lists_quotes_and_streaming_unclosed_code_blocks() {
        let src = "## 排查结论\n\n- 检查 `Authorization` 头\n- 确认 **TLS** 证书\n\n> 来自代理记录\n\n```js\n// plugin: demo.js\nexport const manifest = { id: \"demo\" };";
        let blocks = parse_markdown(src);
        assert_eq!(blocks.len(), 4);
        assert_eq!(
            blocks[0],
            MdBlock::Heading {
                level: 2,
                text: "排查结论".to_owned(),
            }
        );
        assert!(matches!(blocks[1], MdBlock::BulletList(ref v) if v.len() == 2));
        assert!(
            matches!(blocks[2], MdBlock::Blockquote(ref v) if v == &vec!["来自代理记录".to_owned()])
        );
        match &blocks[3] {
            MdBlock::CodeBlock {
                lang,
                code,
                plugin_file,
            } => {
                assert_eq!(lang, "js");
                assert!(code.contains("export const manifest"));
                assert_eq!(plugin_file.as_deref(), Some("demo.plugin"));
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }

    #[test]
    fn detect_plugin_file_normalizes_all_directives_to_dot_plugin_bundle() {
        assert_eq!(
            detect_plugin_file("js", "// plugin: signer.plugin\nexport const manifest = {};"),
            Some("signer.plugin".to_owned())
        );
        assert_eq!(
            detect_plugin_file("plugin", "// plugin: signer\nexport const manifest = {};"),
            Some("signer.plugin".to_owned())
        );
        assert_eq!(
            detect_plugin_file("js", "// plugin: legacy.js\nexport const manifest = {};"),
            Some("legacy.plugin".to_owned())
        );
        assert_eq!(
            detect_plugin_file(
                "js",
                "// plugin: .floatsuite/plugins/shiro.plugin/index.js\nexport const manifest = {};"
            ),
            Some("shiro.plugin".to_owned())
        );
        assert_eq!(
            detect_plugin_file(
                "js",
                "export function render(ctx) { return { children: [] }; }"
            ),
            Some("ai-plugin.plugin".to_owned())
        );
    }

    #[test]
    fn inline_parser_handles_bold_italic_code_and_links() {
        let spans = parse_inlines(
            "使用 **FloatSuite** 的 `onRequest` 查看 [文档](https://example.com) 和 *斜体*",
        );
        assert!(spans.contains(&MdInline::Bold(vec![MdInline::Text(Cow::Borrowed(
            "FloatSuite"
        ))])));
        assert!(spans.contains(&MdInline::Code("onRequest")));
        assert!(spans.contains(&MdInline::Link {
            children: vec![MdInline::Text(Cow::Borrowed("文档"))],
            url: "https://example.com",
        }));
        assert!(spans.contains(&MdInline::Italic(vec![MdInline::Text(Cow::Borrowed(
            "斜体"
        ))])));
    }
}
