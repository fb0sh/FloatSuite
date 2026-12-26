//! Lightweight Markdown parser and Winc-styled renderer for AI assistant messages.
//!
//! Renders prose via selectable `cpui::Ui::rich_text` and fenced code blocks via the workbench's
//! existing `views::syntax` highlighter with inline copy and FloatSuite plugin save actions.

use std::sync::Arc;

use cpui::{Color, IconName, Ui};

use super::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use super::with_chrome_icons;

/// Interactive action emitted from a rendered Markdown block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownAction {
    CopyCode(String),
    SavePlugin { file_name: String, source: String },
}

/// Parsed Markdown block node.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InlineSpan<'a> {
    Plain(&'a str),
    Bold(&'a str),
    Italic(&'a str),
    Code(&'a str),
    Link { label: &'a str },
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
        _ => SyntaxLang::Plain,
    }
}

/// Detects whether a fenced code block represents a saveable FloatSuite `.plugin/` bundle entry
/// and returns its normalized `<name>.plugin` bundle name.
fn detect_plugin_file(lang: &str, code: &str) -> Option<String> {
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

fn parse_ordered_item(trimmed: &str) -> Option<(String, String)> {
    let dot = trimmed.find(". ")?;
    if dot == 0 || dot > 4 {
        return None;
    }
    let num = &trimmed[..dot];
    if !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((format!("{num}."), trimmed[dot + 2..].trim().to_owned()))
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let stripped: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if stripped.len() < 3 {
        return false;
    }
    let first = stripped.as_bytes()[0];
    matches!(first, b'-' | b'*' | b'_') && stripped.bytes().all(|b| b == first)
}

/// Parses Markdown text into a flat list of renderable blocks.
///
/// Handles unclosed fenced code blocks gracefully so streaming AI replies render live syntax
/// highlighting before the closing ```` ``` ```` arrives.
pub fn parse_markdown(src: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (supports streaming unclosed fences)
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.split_whitespace().next().unwrap_or("").to_owned();
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim().starts_with("```") {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            let code = code_lines.join("\n");
            let plugin_file = detect_plugin_file(&lang, &code);
            blocks.push(MdBlock::CodeBlock {
                lang,
                code,
                plugin_file,
            });
            continue;
        }

        // Heading (# / ## / ###)
        if let Some(rest) = trimmed.strip_prefix("### ") {
            blocks.push(MdBlock::Heading {
                level: 3,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            blocks.push(MdBlock::Heading {
                level: 2,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            blocks.push(MdBlock::Heading {
                level: 1,
                text: rest.trim().to_owned(),
            });
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            blocks.push(MdBlock::Rule);
            i += 1;
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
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
            blocks.push(MdBlock::Blockquote(quote_lines));
            continue;
        }

        // Unordered bullet list
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            let mut items = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                    items.push(rest.trim().to_owned());
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::BulletList(items));
            continue;
        }

        // Ordered list
        if parse_ordered_item(trimmed).is_some() {
            let mut items = Vec::new();
            while i < lines.len() {
                if let Some(item) = parse_ordered_item(lines[i].trim()) {
                    items.push(item);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MdBlock::OrderedList(items));
            continue;
        }

        // Paragraph: collect contiguous normal lines
        let mut para_lines = vec![line.trim_end()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || nt.starts_with("```")
                || nt.starts_with("# ")
                || nt.starts_with("## ")
                || nt.starts_with("### ")
                || nt.starts_with('>')
                || nt.starts_with("- ")
                || nt.starts_with("* ")
                || is_horizontal_rule(nt)
                || parse_ordered_item(nt).is_some()
            {
                break;
            }
            para_lines.push(next.trim_end());
            i += 1;
        }
        blocks.push(MdBlock::Paragraph(para_lines.join("\n")));
    }

    blocks
}

fn parse_inline<'a>(text: &'a str) -> Vec<InlineSpan<'a>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;

    fn flush_plain<'a>(out: &mut Vec<InlineSpan<'a>>, text: &'a str, start: usize, end: usize) {
        if start < end {
            out.push(InlineSpan::Plain(&text[start..end]));
        }
    }

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(rel_end) = text[i + 1..].find('`')
            && rel_end > 0
        {
            flush_plain(&mut out, text, plain_start, i);
            out.push(InlineSpan::Code(&text[i + 1..i + 1 + rel_end]));
            i = i + 2 + rel_end;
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
            flush_plain(&mut out, text, plain_start, i);
            out.push(InlineSpan::Bold(&text[i + 2..i + 2 + rel_end]));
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
        {
            flush_plain(&mut out, text, plain_start, i);
            out.push(InlineSpan::Italic(&text[i + 1..i + 1 + rel_end]));
            i = i + 2 + rel_end;
            plain_start = i;
            continue;
        }

        // Link: [label](url)
        if bytes[i] == b'['
            && let Some(close_bracket) = text[i + 1..].find("](")
        {
            let url_start = i + 1 + close_bracket + 2;
            if let Some(close_paren) = text[url_start..].find(')') {
                flush_plain(&mut out, text, plain_start, i);
                out.push(InlineSpan::Link {
                    label: &text[i + 1..i + 1 + close_bracket],
                });
                i = url_start + close_paren + 1;
                plain_start = i;
                continue;
            }
        }

        // Advance by one UTF-8 char
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    flush_plain(&mut out, text, plain_start, bytes.len());
    out
}

fn render_inline_rich_text(
    ui: &mut Ui<'_>,
    text: &str,
    size: f32,
    line_height: f32,
    bold_default: bool,
    muted: bool,
) {
    let t = ui.theme();
    let spans = parse_inline(text);
    let accent = t.accent;
    let rich = ui
        .rich_text::<()>(|rt| {
            for span in spans {
                match span {
                    InlineSpan::Plain(s) => {
                        if bold_default {
                            rt.bold(s);
                        } else {
                            rt.text(s);
                        }
                    }
                    InlineSpan::Bold(s) => {
                        rt.bold(s);
                    }
                    InlineSpan::Italic(s) => {
                        rt.italic(s);
                    }
                    InlineSpan::Code(s) => {
                        rt.code(s).mono();
                    }
                    InlineSpan::Link { label } => {
                        rt.text(label).text_color(accent).underline();
                    }
                }
            }
        })
        .w_fill()
        .text_size(size)
        .line_height(line_height)
        .selectable();
    if muted {
        let _ = rich.muted();
    }
}

struct CachedMdCodeBlock {
    code: String,
    badge_label: String,
    line_count: usize,
    plugin_file: Option<String>,
    /// Pre-lexed syntax spans for each line of `code`.
    line_spans: Vec<Vec<HighlightSpan>>,
}

enum CachedMdBlock {
    Heading { level: u8, text: String },
    Paragraph(String),
    BulletList(Vec<String>),
    OrderedList(Vec<(String, String)>),
    Blockquote(String),
    Rule,
    CodeBlock(CachedMdCodeBlock),
}

#[derive(Default)]
struct CachedMarkdownState {
    src_len: usize,
    src_hash: u64,
    blocks: Arc<Vec<CachedMdBlock>>,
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

fn build_cached_md_blocks(src: &str) -> Vec<CachedMdBlock> {
    parse_markdown(src)
        .into_iter()
        .map(|blk| match blk {
            MdBlock::Heading { level, text } => CachedMdBlock::Heading { level, text },
            MdBlock::Paragraph(text) => CachedMdBlock::Paragraph(text),
            MdBlock::BulletList(items) => CachedMdBlock::BulletList(items),
            MdBlock::OrderedList(items) => CachedMdBlock::OrderedList(items),
            MdBlock::Blockquote(lines) => CachedMdBlock::Blockquote(lines.join("\n")),
            MdBlock::Rule => CachedMdBlock::Rule,
            MdBlock::CodeBlock {
                lang,
                code,
                plugin_file,
            } => {
                let syntax_lang = lang_from_fence(&lang);
                let badge_label = if let Some(fname) = plugin_file.as_deref() {
                    fname.to_owned()
                } else if !lang.trim().is_empty() {
                    lang.trim().to_ascii_lowercase()
                } else {
                    "code".to_owned()
                };
                let line_count = code.lines().count().max(1);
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
                    plugin_file,
                    line_spans,
                })
            }
        })
        .collect()
}

/// Renders Markdown content inside the AI assistant panel, returning any user-triggered code
/// block action (copy code / save FloatSuite plugin).
pub fn show_markdown(
    ui: &mut Ui<'_>,
    msg_id: u64,
    src: &str,
    out_action: &mut Option<MarkdownAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let src_len = src.len();
    let src_hash = fast_md_hash(src);
    let blocks = ui.local_mut(
        ("md_parse_cache", msg_id),
        CachedMarkdownState::default,
        |cache| {
            if cache.src_len != src_len || cache.src_hash != src_hash || cache.blocks.is_empty() && !src.trim().is_empty() {
                cache.src_len = src_len;
                cache.src_hash = src_hash;
                cache.blocks = Arc::new(build_cached_md_blocks(src));
            }
            Arc::clone(&cache.blocks)
        },
    );

    ui.column().w_fill().gap(7).children(|ui| {
        for (idx, block) in blocks.iter().enumerate() {
            ui.key(("md_blk", msg_id, idx), |ui| match block {
                CachedMdBlock::Heading { level, text } => {
                    let (sz, lh) = match level {
                        1 => (14.5, 21.0),
                        2 => (13.5, 20.0),
                        _ => (12.8, 19.0),
                    };
                    ui.column().w_fill().pt(2).children(|ui| {
                        render_inline_rich_text(ui, text, sz, lh, true, false);
                    });
                }
                CachedMdBlock::Paragraph(text) => {
                    render_inline_rich_text(ui, text, 12.5, 19.0, false, false);
                }
                CachedMdBlock::BulletList(items) => {
                    ui.column().w_fill().gap(4).pl(4).children(|ui| {
                        for (item_i, item) in items.iter().enumerate() {
                            ui.key(("md_ul", msg_id, idx, item_i), |ui| {
                                ui.row().w_fill().gap(6).items_start().children(|ui| {
                                    ui.text("•").text_size(12.5).line_height(19.0).muted();
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        render_inline_rich_text(ui, item, 12.5, 19.0, false, false);
                                    });
                                });
                            });
                        }
                    });
                }
                CachedMdBlock::OrderedList(items) => {
                    ui.column().w_fill().gap(4).pl(2).children(|ui| {
                        for (item_i, (num, item)) in items.iter().enumerate() {
                            ui.key(("md_ol", msg_id, idx, item_i), |ui| {
                                ui.row().w_fill().gap(6).items_start().children(|ui| {
                                    ui.text(format_args!("{num}"))
                                        .text_size(12.0)
                                        .line_height(19.0)
                                        .tabular_nums(true)
                                        .muted();
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        render_inline_rich_text(ui, item, 12.5, 19.0, false, false);
                                    });
                                });
                            });
                        }
                    });
                }
                CachedMdBlock::Blockquote(joined) => {
                    let rail = t.border_strong;
                    ui.row().w_fill().gap(8).items_stretch().children(|ui| {
                        ui.column().w(2).rounded(1).bg(rail).children(|_| {});
                        ui.column().w_fill().min_w(0).py(1).gap(3).children(|ui| {
                            render_inline_rich_text(ui, joined, 12.0, 18.0, false, true);
                        });
                    });
                }
                CachedMdBlock::Rule => {
                    ui.separator();
                }
                CachedMdBlock::CodeBlock(cb) => {
                    show_code_card(ui, cb, is_dark, out_action);
                }
            });
        }
    });
}

fn show_code_card(
    ui: &mut Ui<'_>,
    cb: &CachedMdCodeBlock,
    is_dark: bool,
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

    ui.column()
        .w_fill()
        .rounded(8)
        .overflow_hidden()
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
                    ui.text(format_args!("{} 行", cb.line_count))
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                });
            ui.separator();

            // Highlighted code body using cached views::syntax spans
            ui.column().w_fill().px(10).py(8).children(|ui| {
                ui.rich_text::<()>(|rt| {
                    for (line_idx, line) in cb.code.split('\n').enumerate() {
                        if line_idx > 0 {
                            rt.text("\n").mono();
                        }
                        if line.is_empty() {
                            continue;
                        }
                        let spans = cb.line_spans.get(line_idx).map(Vec::as_slice).unwrap_or(&[]);
                        let mut cursor = 0usize;
                        for span in spans {
                            let start = span.range.start.min(line.len());
                            let end = span.range.end.min(line.len());
                            if start > cursor {
                                rt.text(&line[cursor..start]).mono();
                            }
                            if end > start {
                                let (color, italic) = token_style(span.kind, is_dark);
                                let run = rt.text(&line[start..end]).mono().text_color(color);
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
                .w_fill()
                .text_size(11.5)
                .line_height(17.5)
                .selectable();
            });
            ui.separator();

            // Bottom action footer bar: right where the user finishes reading the code.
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
                            *out_action = Some(MarkdownAction::CopyCode(cb.code.clone()));
                        }
                    });
                    if let Some(fname) = cb.plugin_file.as_deref()
                        && ui
                            .button("保存插件")
                            .icon(IconName::Plug)
                            .small()
                            .primary()
                            .aria_label("保存 AI 插件")
                            .tooltip(format_args!("保存到 .floatsuite/plugins/{fname}/index.js 并热重载"))
                            .clicked()
                    {
                        *out_action = Some(MarkdownAction::SavePlugin {
                            file_name: fname.to_owned(),
                            source: cb.code.clone(),
                        });
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(blocks[2], MdBlock::Blockquote(ref v) if v == &vec!["来自代理记录".to_owned()]));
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
            detect_plugin_file("js", "export function render(ctx) { return { children: [] }; }"),
            Some("ai-plugin.plugin".to_owned())
        );
    }

    #[test]
    fn inline_parser_handles_bold_italic_code_and_links() {
        let spans = parse_inline("使用 **FloatSuite** 的 `onRequest` 查看 [文档](https://example.com) 和 *斜体*");
        assert!(spans.contains(&InlineSpan::Bold("FloatSuite")));
        assert!(spans.contains(&InlineSpan::Code("onRequest")));
        assert!(spans.contains(&InlineSpan::Link { label: "文档" }));
        assert!(spans.contains(&InlineSpan::Italic("斜体")));
    }
}
