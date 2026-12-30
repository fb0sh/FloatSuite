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

use cpui::{Align, Color, CursorIcon, FontWeight, IconName, Key, KeyCode, Rect, Scrollbar, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::clipboard::Clipboard;
use crate::state::{EditorSnapshot, FileTabState, MarkdownViewMode};
use crate::views::file_editor::{ContentFingerprint, EditorCanvasOutcome, show_code_canvas};
pub use crate::views::markdown::parse::{MdAlert, TableAlign, heading_slug};
use crate::views::markdown::parse::{
    MdInline, MdListKind, ParsedBlock, parse_gfm_blocks, parse_inlines, plain_inline_text,
};
use crate::views::markdown::{
    OwnedMdInline, compute_table_column_widths, estimate_table_col_bounds, parse_owned_inlines,
};
use crate::views::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use crate::views::{responsive_split_bounds, with_chrome_icons};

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

/// Parses a Markdown document into structured blocks with exact 1-based source line numbers,
/// backed by the shared GFM parser (`views/markdown_parse.rs`).
pub fn parse_markdown_doc(src: &str) -> Vec<MdDocBlock> {
    let mut blocks = Vec::new();
    for blk in parse_gfm_blocks(src) {
        match blk {
            ParsedBlock::Heading {
                level,
                text,
                slug,
                start_line,
                end_line,
            } => blocks.push(MdDocBlock::Heading {
                level,
                text,
                slug,
                start_line,
                end_line,
            }),
            ParsedBlock::Paragraph {
                text,
                start_line,
                end_line,
            } => blocks.push(MdDocBlock::Paragraph {
                text,
                start_line,
                end_line,
            }),
            ParsedBlock::Table {
                aligns,
                header_line,
                header,
                rows,
                start_line,
                end_line,
            } => blocks.push(MdDocBlock::Table {
                aligns,
                header_line,
                header,
                rows,
                start_line,
                end_line,
            }),
            ParsedBlock::List { items, .. } => {
                let mut bullets: Vec<MdBulletItem> = Vec::new();
                let mut ordered: Vec<MdOrderedItem> = Vec::new();
                for item in items {
                    match item.kind {
                        MdListKind::Bullet => {
                            if !ordered.is_empty() {
                                let sl = ordered.first().map_or(1, |i| i.start_line);
                                let el = ordered.last().map_or(sl, |i| i.start_line);
                                blocks.push(MdDocBlock::OrderedList {
                                    items: std::mem::take(&mut ordered),
                                    start_line: sl,
                                    end_line: el,
                                });
                            }
                            bullets.push(MdBulletItem {
                                start_line: item.start_line,
                                indent_level: item.indent_level,
                                checked: item.checked,
                                text: item.text,
                            });
                        }
                        MdListKind::Ordered(marker) => {
                            if !bullets.is_empty() {
                                let sl = bullets.first().map_or(1, |i| i.start_line);
                                let el = bullets.last().map_or(sl, |i| i.start_line);
                                blocks.push(MdDocBlock::BulletList {
                                    items: std::mem::take(&mut bullets),
                                    start_line: sl,
                                    end_line: el,
                                });
                            }
                            ordered.push(MdOrderedItem {
                                start_line: item.start_line,
                                indent_level: item.indent_level,
                                marker,
                                text: item.text,
                            });
                        }
                    }
                }
                if !bullets.is_empty() {
                    let sl = bullets.first().map_or(1, |i| i.start_line);
                    let el = bullets.last().map_or(sl, |i| i.start_line);
                    blocks.push(MdDocBlock::BulletList {
                        items: bullets,
                        start_line: sl,
                        end_line: el,
                    });
                }
                if !ordered.is_empty() {
                    let sl = ordered.first().map_or(1, |i| i.start_line);
                    let el = ordered.last().map_or(sl, |i| i.start_line);
                    blocks.push(MdDocBlock::OrderedList {
                        items: ordered,
                        start_line: sl,
                        end_line: el,
                    });
                }
            }
            ParsedBlock::Blockquote {
                alert,
                lines,
                start_line,
                end_line,
                ..
            } => blocks.push(MdDocBlock::Blockquote {
                alert,
                lines,
                start_line,
                end_line,
            }),
            ParsedBlock::CodeBlock {
                lang,
                code,
                start_line,
                end_line,
                ..
            } => blocks.push(MdDocBlock::CodeBlock {
                lang,
                code,
                start_line,
                end_line,
            }),
            ParsedBlock::Rule { start_line } => blocks.push(MdDocBlock::Rule { start_line }),
        }
    }
    blocks
}

/// Parses inline Markdown spans (links, code-links, inline code, bold/italic, strikethrough)
/// by projecting the shared recursive inline AST from `views/markdown_parse.rs`.
pub fn parse_inline_spans<'a>(text: &'a str) -> Vec<MdInlineSpan<'a>> {
    fn flatten<'a>(nodes: &[MdInline<'a>], out: &mut Vec<MdInlineSpan<'a>>) {
        for node in nodes {
            match node {
                MdInline::Text(std::borrow::Cow::Borrowed(s)) => {
                    if !s.is_empty() {
                        out.push(MdInlineSpan::Plain(s));
                    }
                }
                MdInline::Text(std::borrow::Cow::Owned(_)) => {}
                MdInline::Code(s) => out.push(MdInlineSpan::Code(s)),
                MdInline::Bold(children) => match children.as_slice() {
                    [MdInline::Italic(inner)] => match inner.as_slice() {
                        [MdInline::Text(std::borrow::Cow::Borrowed(s))] => {
                            out.push(MdInlineSpan::BoldItalic(s));
                        }
                        _ => flatten(inner, out),
                    },
                    [MdInline::Text(std::borrow::Cow::Borrowed(s))] => {
                        out.push(MdInlineSpan::Bold(s));
                    }
                    _ => flatten(children, out),
                },
                MdInline::Italic(children) => match children.as_slice() {
                    [MdInline::Text(std::borrow::Cow::Borrowed(s))] => {
                        out.push(MdInlineSpan::Italic(s));
                    }
                    _ => flatten(children, out),
                },
                MdInline::Strike(children) => match children.as_slice() {
                    [MdInline::Text(std::borrow::Cow::Borrowed(s))] => {
                        out.push(MdInlineSpan::Strike(s));
                    }
                    _ => flatten(children, out),
                },
                MdInline::Link { children, url } => match children.as_slice() {
                    [MdInline::Code(label)] => out.push(MdInlineSpan::CodeLink { label, url }),
                    [MdInline::Text(std::borrow::Cow::Borrowed(label))] => {
                        out.push(MdInlineSpan::Link { label, url });
                    }
                    _ => {
                        for child in children {
                            match child {
                                MdInline::Code(label) => {
                                    out.push(MdInlineSpan::CodeLink { label, url });
                                }
                                MdInline::Text(std::borrow::Cow::Borrowed(label)) => {
                                    out.push(MdInlineSpan::Link { label, url });
                                }
                                _ => flatten(std::slice::from_ref(child), out),
                            }
                        }
                    }
                },
                MdInline::Image { alt, url } => {
                    out.push(MdInlineSpan::Link { label: alt, url });
                }
            }
        }
    }

    let ast = parse_inlines(text);
    let mut out = Vec::new();
    flatten(&ast, &mut out);
    out
}

/// Strips inline Markdown syntax for plain TOC labels.
fn plain_heading_text(text: &str) -> String {
    plain_inline_text(text)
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

/// Alt+Click fold/unfold all: folds or unfolds the clicked heading together with all nested
/// subheadings beneath it, or (when the clicked heading has no subheadings) all headings in the
/// document.
fn toggle_fold_all_headings(
    blocks: &[MdDocBlock],
    clicked_line: usize,
    collapsing: bool,
    folded: &mut HashSet<usize>,
) {
    let mut subtree_lines: Vec<usize> = Vec::new();
    let mut clicked_level: Option<u8> = None;
    for b in blocks {
        if let MdDocBlock::Heading {
            level, start_line, ..
        } = b
        {
            if let Some(base_lvl) = clicked_level {
                if *level <= base_lvl {
                    break;
                }
                subtree_lines.push(*start_line);
            } else if *start_line == clicked_line {
                clicked_level = Some(*level);
                subtree_lines.push(*start_line);
            }
        }
    }
    let targets: Vec<usize> = if subtree_lines.len() > 1 {
        subtree_lines
    } else {
        blocks
            .iter()
            .filter_map(|b| match b {
                MdDocBlock::Heading { start_line, .. } => Some(*start_line),
                _ => None,
            })
            .collect()
    };
    if collapsing {
        for line in targets {
            folded.insert(line);
        }
    } else {
        for line in targets {
            folded.remove(&line);
        }
    }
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

enum CachedBlockInlines {
    None,
    Single(Vec<OwnedMdInline>),
    Table {
        header: Vec<Vec<OwnedMdInline>>,
        rows: Vec<Vec<Vec<OwnedMdInline>>>,
    },
    List(Vec<Vec<OwnedMdInline>>),
}

type TableColBounds = (Vec<f32>, Vec<f32>);

struct CachedMdDoc {
    blocks: Arc<Vec<MdDocBlock>>,
    headings: Arc<Vec<(u8, String, String, usize)>>,
    table_bounds: Arc<HashMap<usize, TableColBounds>>,
    code_spans: Arc<HashMap<usize, Vec<Vec<HighlightSpan>>>>,
    block_inlines: Arc<Vec<CachedBlockInlines>>,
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
    let mut table_bounds = HashMap::new();
    let mut code_spans = HashMap::new();
    let mut block_inlines = Vec::with_capacity(blocks.len());

    for (idx, b) in blocks.iter().enumerate() {
        let inlines = match b {
            MdDocBlock::Heading {
                level,
                text,
                slug,
                start_line,
                ..
            } => {
                headings.push((*level, plain_heading_text(text), slug.clone(), *start_line));
                CachedBlockInlines::Single(parse_owned_inlines(text))
            }
            MdDocBlock::Paragraph { text, .. } => {
                CachedBlockInlines::Single(parse_owned_inlines(text))
            }
            MdDocBlock::Table { header, rows, .. } => {
                let row_cells: Vec<Vec<String>> = rows.iter().map(|(_, c)| c.clone()).collect();
                let (mins, maxs) = estimate_table_col_bounds(header, &row_cells);
                // Scale slightly up from sidebar 11.5px to document 13px table font size.
                let scale = 1.15_f32;
                let mins = mins.into_iter().map(|v| (v * scale).round()).collect();
                let maxs = maxs.into_iter().map(|v| (v * scale).round()).collect();
                table_bounds.insert(idx, (mins, maxs));
                let header_inlines = header.iter().map(|c| parse_owned_inlines(c)).collect();
                let rows_inlines = rows
                    .iter()
                    .map(|(_, cells)| cells.iter().map(|c| parse_owned_inlines(c)).collect())
                    .collect();
                CachedBlockInlines::Table {
                    header: header_inlines,
                    rows: rows_inlines,
                }
            }
            MdDocBlock::BulletList { items, .. } => {
                CachedBlockInlines::List(items.iter().map(|i| parse_owned_inlines(&i.text)).collect())
            }
            MdDocBlock::OrderedList { items, .. } => {
                CachedBlockInlines::List(items.iter().map(|i| parse_owned_inlines(&i.text)).collect())
            }
            MdDocBlock::Blockquote { lines, .. } => {
                let joined = lines.join("\n");
                CachedBlockInlines::Single(parse_owned_inlines(&joined))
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
                CachedBlockInlines::None
            }
            MdDocBlock::Rule { .. } => CachedBlockInlines::None,
        };
        block_inlines.push(inlines);
    }

    CachedMdDoc {
        blocks: Arc::new(blocks),
        headings: Arc::new(headings),
        table_bounds: Arc::new(table_bounds),
        code_spans: Arc::new(code_spans),
        block_inlines: Arc::new(block_inlines),
    }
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
    let container_w = ui.available_width().max(1.0);
    let divider_w = 6.0;
    let usable_w = (container_w - divider_w).max(1.0);

    let ratio = file.md_split_ratio.clamp(0.25, 0.75);
    let (left_w_f, _, _) = responsive_split_bounds(usable_w, ratio);
    let left_w = left_w_f.round();

    ui.row()
        .fill()
        .min_w(0)
        .overflow_hidden()
        .children(|ui| {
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

            // 6px hit target with hairline divider, pointer tracking, and grab for smooth drag
            let divider_color = if is_dark {
                Color::hex(0x272e3a)
            } else {
                Color::hex(0xe5e7eb)
            };
            let drag_resp = ui
                .canvas(6, cpui::Sizing::FILL)
                .track_pointer()
                .aria_label("调整 Markdown 分栏宽度")
                .paint(move |p| {
                    let (_, h) = p.size();
                    p.rect(Rect::new(2.5, 0.0, 1.0, h), divider_color);
                });
            ui.grab(&drag_resp);
            if drag_resp.hovered() || dragging.is_some() {
                ui.set_cursor(CursorIcon::ResizeHorizontal);
            }
            let ptr_x = ui.input().pointer.map(|(x, _)| x).unwrap_or(0.0);
            let ptr_down = ui.input().down;
            if drag_resp.double_clicked() {
                file.md_split_ratio = 0.48;
                dragging = None;
            } else if drag_resp.pressed() && ui.input().pressed && dragging.is_none() {
                dragging = Some((ptr_x, file.md_split_ratio));
            }
            if let Some((start_x, start_ratio)) = dragging {
                if ptr_down {
                    let dx = ptr_x - start_x;
                    let denom = usable_w.max(200.0);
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

    ui.local_mut(split_key, || Option::<(f32, f32)>::None, |slot| {
        *slot = dragging;
    });
    outcome
}

/// Renders a read-only Winc-style Markdown document (no source line-number gutter, no inline
/// editing, preserving floating TOC bars, heading folding, code copy buttons, and clickable links).
pub fn show_readonly_markdown_preview(
    file: &mut FileTabState,
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    show_markdown_preview_inner(file, clipboard, true, ui)
}

/// Renders the Winc-style Markdown preview surface with floating TOC bars, source line numbers,
/// collapsible headings, rich GFM tables, clickable links, and inline double-click block editing.
fn show_markdown_preview(
    file: &mut FileTabState,
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    show_markdown_preview_inner(file, clipboard, false, ui)
}

fn show_markdown_preview_inner(
    file: &mut FileTabState,
    clipboard: &Clipboard,
    readonly: bool,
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
        let range_exists = (blocks.is_empty() && es == 1 && ee == 1)
            || blocks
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
    let now = ui.input().time.unwrap_or_else(Instant::now);
    let copied_badge = ui.local(("md_copied_block", path_hash), || {
        Option::<(usize, Instant)>::None
    });
    let active_copied = copied_badge.and_then(|(line, at)| {
        (now.saturating_duration_since(at) < Duration::from_secs(2)).then_some(line)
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

    let outer_w = ui.available_width();
    let win_h = ui.window_size().1;
    let stored_h = ui.local(("md_preview_h", path_hash), || (win_h - 120.0).max(200.0));
    let pane_h = stored_h.min(win_h).max(160.0);
    let wide = outer_w >= 640.0;
    let h_pad = if wide { 36.0 } else { 14.0 };
    let show_gutter = !readonly && outer_w >= 420.0;
    let show_toc_bars = show_toc && outer_w >= 560.0;
    let gutter_w = if show_gutter { GUTTER_W + GUTTER_GAP } else { 0.0 };
    let avail_table_w = (outer_w - h_pad * 2.0 - gutter_w - 14.0).clamp(120.0, READING_MAX_W);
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
                    .scrollbar_gutter()
                    .show(|ui, vis_pos| {
                        let idx = visible_indices[vis_pos];
                        let block = &blocks[idx];
                        let pt = if vis_pos == 0 { 26.0 } else { 7.0 };
                        let pb = if vis_pos + 1 == vis_len { 64.0 } else { 7.0 };
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .px(h_pad)
                            .pt(pt)
                            .pb(pb)
                            .items_center()
                            .children(|ui| {
                                ui.column()
                                    .w_fill()
                                    .min_w(0)
                                    .max_w(content_max_w)
                                    .children(|ui| {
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
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .pt(26)
                            .pb(64)
                            .px(h_pad)
                            .items_center()
                            .children(|ui| {
                                ui.column()
                                    .w_fill()
                                    .min_w(0)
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
                                            if file.md_editing_block == Some((1, 1)) {
                                                render_inline_block_editor(
                                                    file,
                                                    1,
                                                    show_gutter,
                                                    &colors,
                                                    &mut commit_edit,
                                                    &mut cancel_edit,
                                                    ui,
                                                );
                                            } else {
                                                let (_, empty_resp) = ui
                                                    .row()
                                                    .w_fill()
                                                    .py(12)
                                                    .children_with_response(|ui| {
                                                        ui.text("空白 Markdown 文档（双击或切换顶部源码按钮开始编辑）")
                                                            .text_size(14)
                                                            .muted();
                                                    });
                                                if empty_resp.double_clicked() {
                                                    start_edit = Some((1, 1));
                                                }
                                            }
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
                    outer_w,
                    pane_h,
                    &colors,
                    ui,
                );
            }
        });

    let measured_h = outer_resp.rect().h;
    if measured_h > 40.0 && (measured_h - stored_h).abs() > 0.5 {
        ui.local_mut(("md_preview_h", path_hash), || measured_h, |h| {
            *h = measured_h;
        });
        if file.md_toc_open {
            ui.request_repaint();
        }
    }

    if readonly {
        toggle_checkbox = None;
        start_edit = None;
        commit_edit = false;
        cancel_edit = false;
    }

    // Apply interactions after UI pass
    if let Some(line) = toggle_fold {
        if crate::macos_titlebar::is_alt_modifier_held(ui) {
            let collapsing = !file.md_folded_headings.contains(&line);
            toggle_fold_all_headings(blocks, line, collapsing, &mut file.md_folded_headings);
        } else if !file.md_folded_headings.remove(&line) {
            file.md_folded_headings.insert(line);
        }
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
            |slot| *slot = Some((line, now)),
        );
        ui.request_repaint_after(Duration::from_secs(2));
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

    let cached_inlines = cached_doc.block_inlines.get(idx);
    match block {
        MdDocBlock::Heading {
            level,
            start_line,
            ..
        } => {
            let folded = file.md_folded_headings.contains(start_line);
            let nodes = match cached_inlines {
                Some(CachedBlockInlines::Single(v)) => v.as_slice(),
                _ => &[],
            };
            let resp = render_heading_block(
                *level,
                nodes,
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
        MdDocBlock::Paragraph { start_line, .. } => {
            let nodes = match cached_inlines {
                Some(CachedBlockInlines::Single(v)) => v.as_slice(),
                _ => &[],
            };
            let resp = render_paragraph_block(nodes, *start_line, show_gutter, colors, clicked_link, ui);
            if resp.double_clicked() {
                *start_edit = Some((b_start, b_end));
            }
            None
        }
        MdDocBlock::Table {
            aligns,
            header_line,
            rows,
            ..
        } => {
            if let Some(CachedBlockInlines::Table {
                header: header_inlines,
                rows: rows_inlines,
            }) = cached_inlines
            {
                let row_lines: Vec<usize> = rows.iter().map(|(l, _)| *l).collect();
                render_table_block(
                    idx,
                    aligns,
                    *header_line,
                    header_inlines,
                    &row_lines,
                    rows_inlines,
                    cached_doc.table_bounds.get(&idx),
                    avail_table_w,
                    show_gutter,
                    colors,
                    clicked_link,
                    ui,
                );
            }
            None
        }
        MdDocBlock::BulletList { items, .. } => {
            let item_inlines = match cached_inlines {
                Some(CachedBlockInlines::List(v)) => v.as_slice(),
                _ => &[],
            };
            let resp = render_bullet_list_block(
                items,
                item_inlines,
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
            let item_inlines = match cached_inlines {
                Some(CachedBlockInlines::List(v)) => v.as_slice(),
                _ => &[],
            };
            let resp = render_ordered_list_block(
                items,
                item_inlines,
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
        MdDocBlock::Blockquote {
            alert,
            start_line,
            ..
        } => {
            let nodes = match cached_inlines {
                Some(CachedBlockInlines::Single(v)) => v.as_slice(),
                _ => &[],
            };
            let resp = render_blockquote_block(
                *alert,
                nodes,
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
    nodes: &[OwnedMdInline],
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
                                .tooltip(if folded {
                                    "展开此节（Alt+点击 全展开）"
                                } else {
                                    "折叠此节（Alt+点击 全折叠）"
                                });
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
                    nodes,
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
    nodes: &[OwnedMdInline],
    start_line: usize,
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) -> cpui::Response {
    let (_, resp) = gutter_row(Some(start_line), 3.0, show_gutter, colors, ui, |ui| {
        render_rich_inline(
            nodes,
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
    block_idx: usize,
    aligns: &[TableAlign],
    header_line: usize,
    header: &[Vec<OwnedMdInline>],
    row_lines: &[usize],
    rows: &[Vec<Vec<OwnedMdInline>>],
    cached_bounds: Option<&(Vec<f32>, Vec<f32>)>,
    avail_table_w: f32,
    show_gutter: bool,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) {
    let table_size = (BODY_SIZE * 0.88).round();
    let col_count = header.len().max(1);
    let fallback_mins;
    let fallback_maxs;
    let (col_mins, col_maxs): (&[f32], &[f32]) = match cached_bounds {
        Some((mins, maxs)) => (mins.as_slice(), maxs.as_slice()),
        None => {
            fallback_mins = vec![64.0; col_count];
            fallback_maxs = vec![200.0; col_count];
            (&fallback_mins, &fallback_maxs)
        }
    };
    let (col_widths, needs_hscroll) =
        compute_table_column_widths(col_mins, col_maxs, avail_table_w.max(120.0));
    let total_w: f32 = col_widths.iter().sum::<f32>() + 2.0;
    let to_align = |c: usize| match aligns.get(c).copied().unwrap_or(TableAlign::None) {
        TableAlign::None | TableAlign::Left => Align::Start,
        TableAlign::Center => Align::Center,
        TableAlign::Right => Align::End,
    };

    let render_card = |ui: &mut Ui<'_>, fixed_total_w: Option<f32>, inline_row_gutter: bool, clicked_link: &mut Option<String>| {
        let stretch_last = fixed_total_w.is_none();
        let card = match fixed_total_w {
            Some(w) => ui.column().w(w),
            None => ui.column().w_fill().min_w(0),
        };
        card.rounded(6)
            .border(1.0, colors.table_frame)
            .bg(colors.bg)
            .children(|ui| {
                // Header row (shaded top-rounded surface, bold text, NO vertical column lines)
                ui.row()
                    .w_fill()
                    .rounded_t(5.5)
                    .bg(colors.table_head)
                    .items_start()
                    .children(|ui| {
                        if inline_row_gutter {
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
                            let cw = col_widths.get(c).copied().unwrap_or(80.0);
                            let last_col = c + 1 == header.len();
                            let col = if stretch_last && last_col {
                                ui.column().w_fill().min_w(0)
                            } else {
                                ui.column().w(cw).min_w(0)
                            };
                            col.px(10).py(8).children(|ui| {
                                render_rich_inline_aligned(
                                    cell,
                                    table_size,
                                    1.45,
                                    true,
                                    colors.text,
                                    Some(to_align(c)),
                                    colors,
                                    clicked_link,
                                    ui,
                                );
                            });
                        }
                    });

                // Body rows separated by subtle 1px horizontal rules ONLY
                for (r_idx, cells) in rows.iter().enumerate() {
                    let row_line = row_lines.get(r_idx).copied().unwrap_or(header_line + r_idx + 2);
                    ui.row()
                        .w_fill()
                        .h(1)
                        .bg(colors.table_line)
                        .children(|_| {});

                    ui.row().w_fill().items_start().children(|ui| {
                        if inline_row_gutter {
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
                            let cw = col_widths.get(c).copied().unwrap_or(80.0);
                            let last_col = c + 1 == cells.len();
                            let col = if stretch_last && last_col {
                                ui.column().w_fill().min_w(0)
                            } else {
                                ui.column().w(cw).min_w(0)
                            };
                            col.px(10).py(8).children(|ui| {
                                render_rich_inline_aligned(
                                    cell,
                                    table_size,
                                    1.45,
                                    false,
                                    colors.text,
                                    Some(to_align(c)),
                                    colors,
                                    clicked_link,
                                    ui,
                                );
                            });
                        }
                    });
                }
            });
    };

    let (_, outer_resp) = ui
        .row()
        .w_fill()
        .min_w(0)
        .items_start()
        .gap(if show_gutter { GUTTER_GAP } else { 0.0 })
        .children_with_response(|ui| {
            if show_gutter {
                if needs_hscroll {
                    ui.row()
                        .w(GUTTER_W)
                        .pt(9)
                        .justify_end()
                        .children(|ui| {
                            ui.text(format_args!("{header_line}"))
                                .mono()
                                .text_size(12)
                                .text_color(colors.dim);
                        });
                } else {
                    ui.row().w(GUTTER_W).h(1).children(|_| {});
                }
            }

            if needs_hscroll {
                ui.key(("md_doc_tbl_hscroll", block_idx, header_line), |ui| {
                    ui.scroll()
                        .flex_row()
                        .w_fill()
                        .min_w(0)
                        .scrollbar(Scrollbar::Auto)
                        .scrollbar_gutter()
                        .children(|ui| {
                            render_card(ui, Some(total_w), false, clicked_link);
                        });
                });
            } else {
                render_card(ui, None, show_gutter, clicked_link);
            }
        });
    let _ = outer_resp;
}

fn render_bullet_list_block(
    items: &[MdBulletItem],
    item_inlines: &[Vec<OwnedMdInline>],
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
            for (item_idx, item) in items.iter().enumerate() {
                let nodes = item_inlines
                    .get(item_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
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
                                        nodes,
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
    item_inlines: &[Vec<OwnedMdInline>],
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
            for (item_idx, item) in items.iter().enumerate() {
                let nodes = item_inlines
                    .get(item_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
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
                                        nodes,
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
    nodes: &[OwnedMdInline],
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
                if !nodes.is_empty() {
                    render_rich_inline(
                        nodes,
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
#[allow(clippy::too_many_arguments)]
fn render_floating_toc(
    headings: &[(u8, String, String, usize)],
    active_line: Option<usize>,
    toc_open: &mut bool,
    jump_line: &mut Option<usize>,
    pane_w: f32,
    pane_h: f32,
    colors: &WincMdColors,
    ui: &mut Ui<'_>,
) {
    let top_level = headings.iter().map(|h| h.0).min().unwrap_or(1);
    let active_idx = active_line.and_then(|l| headings.iter().position(|h| h.3 == l));

    if *toc_open {
        if ui.take_key(Key::Escape) {
            *toc_open = false;
            return;
        }
        // Full-pane transparent backdrop so clicking outside dismisses the floating TOC.
        ui.row().absolute().inset(0).children(|ui| {
            let backdrop = ui
                .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                .aria_label("关闭目录大纲")
                .paint(|_| {});
            if backdrop.pressed() || backdrop.clicked() {
                *toc_open = false;
            }
        });
        let card_bg = if colors.is_dark {
            Color::hex(0x1e232d)
        } else {
            Color::hex(0xffffff)
        };
        let hover_bg = if colors.is_dark {
            Color::hex(0x283040)
        } else {
            Color::hex(0xeff2f8)
        };
        let toc_w = 232.0_f32.min((pane_w - 24.0).max(160.0));
        let toc_max_h = (pane_h - 40.0).clamp(160.0, 440.0);
        let scroll_max_h = (toc_max_h - 48.0).max(96.0);
        ui.column()
            .absolute()
            .left(12)
            .top(18)
            .w(toc_w)
            .max_h(toc_max_h)
            .rounded(8)
            .bg(card_bg)
            .border(1.0, colors.table_frame)
            .shadow(14, 4, Color::hex(0x000000).alpha(if colors.is_dark { 0.35 } else { 0.10 }))
            .p(8)
            .gap(4)
            .overflow_hidden()
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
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
                    .min_w(0)
                    .max_h(scroll_max_h)
                    .scrollbar(Scrollbar::Auto)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column().w_fill().min_w(0).gap(1).children(|ui| {
                            for (idx, (level, title, _, line)) in headings.iter().enumerate() {
                                let depth = level.saturating_sub(top_level).min(3);
                                let is_cur = active_idx == Some(idx);
                                let indent = f32::from(depth) * 12.0;
                                let text_col = if is_cur { colors.accent } else { colors.muted };
                                ui.key(("md_toc_item", *line, idx), |ui| {
                                    let mut clicked = false;
                                    let mut hovered = false;
                                    ui.stack()
                                        .w_fill()
                                        .min_w(0)
                                        .h(26)
                                        .rounded(5)
                                        .overflow_hidden()
                                        .hover(|s| s.bg(hover_bg))
                                        .children(|ui| {
                                            ui.row()
                                                .fill()
                                                .min_w(0)
                                                .pl(6.0 + indent)
                                                .pr(6)
                                                .items_center()
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(title.as_str())
                                                        .text_size(12.5)
                                                        .text_color(text_col)
                                                        .truncate();
                                                });
                                            let hit = ui
                                                .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                                                .aria_role(cpui::accesskit::Role::Button)
                                                .aria_label(title.as_str())
                                                .paint(|_| {});
                                            hovered = hit.hovered();
                                            clicked = hit.clicked();
                                        });
                                    if hovered {
                                        ui.set_cursor(CursorIcon::Pointer);
                                    }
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
        let max_bars = (((pane_h - 52.0).max(32.0) - 12.0) / 8.0)
            .floor()
            .clamp(3.0, 28.0) as usize;
        let bars: Vec<(f32, Color, f32)> = headings
            .iter()
            .take(max_bars)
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
                    .aria_role(cpui::accesskit::Role::Button)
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

#[derive(Clone, Copy)]
struct DocInlineStyle<'a> {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link_url: Option<&'a str>,
}

fn emit_doc_inline_nodes<'a>(
    rt: &mut cpui::RichTextUi<'_, '_, String>,
    nodes: &'a [OwnedMdInline],
    style: DocInlineStyle<'a>,
    base_color: Color,
    colors: &WincMdColors,
) {
    for node in nodes {
        match node {
            OwnedMdInline::Text(s) => {
                if !s.is_empty() {
                    emit_doc_styled_leaf(rt, s.as_str(), style, base_color, colors);
                }
            }
            OwnedMdInline::Bold(children) => {
                let mut next = style;
                next.bold = true;
                emit_doc_inline_nodes(rt, children, next, base_color, colors);
            }
            OwnedMdInline::Italic(children) => {
                let mut next = style;
                next.italic = true;
                emit_doc_inline_nodes(rt, children, next, base_color, colors);
            }
            OwnedMdInline::Strike(children) => {
                let mut next = style;
                next.strike = true;
                emit_doc_inline_nodes(rt, children, next, base_color, colors);
            }
            OwnedMdInline::Code(code) => {
                let mut next = style;
                next.code = true;
                emit_doc_styled_leaf(rt, code.as_str(), next, base_color, colors);
            }
            OwnedMdInline::Link { children, url } => {
                let mut next = style;
                next.link_url = Some(url.as_str());
                if children.is_empty() {
                    emit_doc_styled_leaf(rt, url.as_str(), next, base_color, colors);
                } else {
                    emit_doc_inline_nodes(rt, children, next, base_color, colors);
                }
            }
            OwnedMdInline::Image { alt, url } => {
                let label = if alt.is_empty() { "[图片]" } else { alt.as_str() };
                if !url.is_empty() {
                    let _ = rt.link(label, url.clone()).text_color(colors.accent);
                } else {
                    let _ = rt.text(label).text_color(colors.muted);
                }
            }
        }
    }
}

fn emit_doc_styled_leaf(
    rt: &mut cpui::RichTextUi<'_, '_, String>,
    text: &str,
    style: DocInlineStyle<'_>,
    base_color: Color,
    colors: &WincMdColors,
) {
    if let Some(url) = style.link_url {
        let mut r = rt.link(text, url.to_owned()).text_color(colors.accent);
        if style.code {
            // Winc signature blue monospaced rounded pill for `[`path`](url)` that wraps cleanly.
            r = r.mono().bg(colors.code_inline);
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
        let mut r = rt.code(text).text_color(base_color);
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
            colors.muted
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

/// Renders inline Markdown spans using `cpui::Ui::rich_text` with Winc's exact inline code pills
/// and clickable blue monospaced link pills (`` [`path`](url) ``).
#[allow(clippy::too_many_arguments)]
fn render_rich_inline(
    nodes: &[OwnedMdInline],
    size: f32,
    line_height: f32,
    bold_all: bool,
    base_color: Color,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) {
    render_rich_inline_aligned(
        nodes,
        size,
        line_height,
        bold_all,
        base_color,
        None,
        colors,
        clicked_link,
        ui,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_rich_inline_aligned(
    nodes: &[OwnedMdInline],
    size: f32,
    line_height: f32,
    bold_all: bool,
    base_color: Color,
    align: Option<Align>,
    colors: &WincMdColors,
    clicked_link: &mut Option<String>,
    ui: &mut Ui<'_>,
) {
    let mut rt_theme = ui.theme();
    rt_theme.muted = colors.code_inline;
    rt_theme.accent = colors.accent;

    let clicked = ui.with_theme(rt_theme, |ui| {
        let mut rich = ui
            .rich_text::<String>(|rt| {
                emit_doc_inline_nodes(
                    rt,
                    nodes,
                    DocInlineStyle {
                        bold: bold_all,
                        italic: false,
                        strike: false,
                        code: false,
                        link_url: None,
                    },
                    base_color,
                    colors,
                );
            })
            .text_size(size)
            .line_height((size * line_height).round())
            .selectable();
        if let Some(a) = align {
            rich = rich.w_fill().text_align(a);
        }
        rich.clicked_key()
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
