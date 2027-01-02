//! Native zero-dependency response renderer for Repeater `Render` mode (`Raw | Pretty | Render`).
//!
//! Renders common HTTP response types safely inside `cpui` without executing target JavaScript
//! or issuing outbound network requests:
//! - PNG / JPEG / WebP images via native `cpui::Bitmap`
//! - HTML pages as a clean reader + form-structure preview (headings, paragraphs, links, lists,
//!   tables, code blocks, quotes, forms with method/action/field hints, inline `data:image/*`)
//! - JSON payloads as structured key/value cards
//! - Plain text & binary fallback summaries
//!
//! Also provides a one-click "浏览器打开" action that hands off the decompressed payload to the
//! OS default browser on a background thread.

use std::fmt::Write as _;
use std::sync::Arc;

use base64::Engine as _;
use cpui::{Bitmap, Color, IconName, Tone, Ui};
use floatsuite_core::http_wire::{RawHttpResponse, decompress_body_prefix};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::views::file_editor::{AiContextAction, show_ai_context_submenu};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::webview_host::{
    PreviewWebViewSlot, hash_webview_content, prepare_webview_html,
};

const MAX_RENDER_TEXT_BYTES: usize = 256 * 1024;
const MAX_RENDER_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTML_BLOCKS: usize = 300;
const MAX_JSON_NODES: usize = 250;
const MAX_FORM_RECURSION_DEPTH: usize = 8;

struct CachedPreparedWebView {
    raw_len: usize,
    raw_ptr: usize,
    raw_hash: u64,
    salt: u64,
    allow_external: bool,
    base_url: Option<String>,
    content_key: u64,
    prepared_html: Arc<str>,
}

impl Default for CachedPreparedWebView {
    fn default() -> Self {
        Self {
            raw_len: 0,
            raw_ptr: 0,
            raw_hash: 0,
            salt: 0,
            allow_external: false,
            base_url: None,
            content_key: 0,
            prepared_html: Arc::from(""),
        }
    }
}

fn fast_str_sample_hash(s: &str) -> u64 {
    let bytes = s.as_bytes();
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
    if bytes.len() <= 8192 {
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

/// Optional right-click context menu configuration attached to [`show_rendered_response`].
#[derive(Debug, Clone, Copy)]
pub struct RenderContextMenu<'a> {
    pub send_to_repeater_label: &'a str,
    pub plugin_target: ActionTarget,
    pub plugin_actions: &'a [ResolvedPluginMenuAction],
}

/// Configuration passed into [`show_rendered_response`].
#[derive(Debug, Clone, Copy)]
pub struct RenderViewConfig<'a> {
    pub base_url: Option<&'a str>,
    pub allow_external: bool,
    pub native_webview_available: bool,
    pub content_key_salt: u64,
    pub context_menu: Option<RenderContextMenu<'a>>,
}

/// User action emitted by [`show_rendered_response`].
#[derive(Debug, Clone)]
pub enum RenderViewAction {
    OpenInBrowser,
    CopyText(String, &'static str),
    ToggleExternalResources(bool),
    SendToRepeater,
    AiAction(AiContextAction),
    RunPluginAction(PluginMenuInvocation),
}

/// Combined outcome of rendering a response in `Render` mode.
#[derive(Debug, Default)]
pub struct RenderViewOutcome {
    pub action: Option<RenderViewAction>,
    pub webview_slot: Option<PreviewWebViewSlot>,
    pub menu_open: bool,
}

/// Cached, UI-ready representation of an HTTP response body for `Render` mode.
#[derive(Debug, Clone)]
pub enum RenderedResponse {
    Image {
        bitmap: Bitmap,
        mime: String,
        width: u32,
        height: u32,
        byte_len: usize,
    },
    Html(RenderedHtmlDoc),
    Json {
        value: serde_json::Value,
        byte_len: usize,
    },
    PlainText {
        text: String,
        content_type: String,
        truncated: bool,
    },
    Binary {
        content_type: String,
        byte_len: usize,
        hex_preview: String,
    },
    Empty,
}

#[derive(Debug, Clone, Default)]
pub struct RenderedHtmlDoc {
    pub title: Option<String>,
    pub raw_html: String,
    pub blocks: Vec<HtmlBlock>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub enum HtmlInline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Link { label: String, href: String },
}

#[derive(Debug, Clone)]
pub struct HtmlFormField {
    pub tag: String,
    pub field_type: String,
    pub name: String,
    pub label: String,
    pub placeholder: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub enum HtmlBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(Vec<HtmlInline>),
    List {
        ordered: bool,
        items: Vec<String>,
    },
    CodeBlock(String),
    Quote(String),
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Form {
        heading: Option<String>,
        method: String,
        action: String,
        fields: Vec<HtmlFormField>,
    },
    Image {
        alt: String,
        src_hint: String,
        bitmap: Option<Bitmap>,
    },
    Divider,
}

/// Parses and decodes a [`RawHttpResponse`] into a cached [`RenderedResponse`].
pub fn build_rendered_response(resp: &RawHttpResponse) -> RenderedResponse {
    build_rendered_response_from_parts(
        &resp.body,
        resp.content_type.as_deref(),
        resp.content_encoding.as_deref(),
    )
}

/// Parses and decodes raw HTTP response body bytes + headers into a cached [`RenderedResponse`].
pub fn build_rendered_response_from_parts(
    body: &[u8],
    content_type: Option<&str>,
    content_encoding: Option<&str>,
) -> RenderedResponse {
    if body.is_empty() {
        return RenderedResponse::Empty;
    }

    let decompressed = if content_encoding.is_some() {
        decompress_body_prefix(body, content_encoding, MAX_RENDER_IMAGE_BYTES)
    } else {
        None
    };
    let effective: &[u8] = decompressed.as_deref().unwrap_or(body);
    if effective.is_empty() {
        return RenderedResponse::Empty;
    }

    let ct = content_type.unwrap_or("");
    let ct_low = ct.to_ascii_lowercase();

    // 1) Native PNG / JPEG / WebP image rendering
    if effective.len() <= MAX_RENDER_IMAGE_BYTES
        && let Some((bitmap, mime)) = decode_image_bitmap(effective, &ct_low)
    {
        let (width, height) = bitmap.size();
        return RenderedResponse::Image {
            bitmap,
            mime: mime.to_owned(),
            width,
            height,
            byte_len: effective.len(),
        };
    }

    // 2) UTF-8 text-based formats (HTML / JSON / Plain text)
    let slice_len = effective.len().min(MAX_RENDER_TEXT_BYTES);
    let truncated = effective.len() > MAX_RENDER_TEXT_BYTES;
    let utf8_slice = match std::str::from_utf8(&effective[..slice_len]) {
        Ok(s) => Some(s),
        Err(err) if err.valid_up_to() > 0 && truncated => {
            std::str::from_utf8(&effective[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    };

    if let Some(text) = utf8_slice {
        let trimmed = text.trim_start();
        let looks_json = ct_low.contains("json")
            || (!ct_low.contains("html")
                && (trimmed.starts_with('{') || trimmed.starts_with('[')));
        if looks_json
            && !truncated
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
        {
            return RenderedResponse::Json {
                value,
                byte_len: effective.len(),
            };
        }

        let looks_html = ct_low.contains("html")
            || ct_low.contains("xhtml")
            || trimmed.starts_with("<!doctype")
            || trimmed.starts_with("<!DOCTYPE")
            || trimmed.starts_with("<html")
            || trimmed.starts_with("<HTML")
            || (trimmed.starts_with('<')
                && (trimmed.contains("<body")
                    || trimmed.contains("<div")
                    || trimmed.contains("<head")
                    || trimmed.contains("<p>")
                    || trimmed.contains("<h1")
                    || trimmed.contains("<form")));
        if looks_html {
            let mut doc = parse_html_document(text);
            doc.truncated = doc.truncated || truncated;
            return RenderedResponse::Html(doc);
        }

        return RenderedResponse::PlainText {
            text: text.to_owned(),
            content_type: if ct.is_empty() {
                "text/plain".to_owned()
            } else {
                ct.to_owned()
            },
            truncated,
        };
    }

    // 3) Binary fallback
    let preview_bytes = &effective[..effective.len().min(256)];
    let mut hex_preview = String::with_capacity(preview_bytes.len().div_ceil(16) * 74);
    for (row_idx, chunk) in preview_bytes.chunks(16).enumerate() {
        let offset = row_idx * 16;
        let _ = write!(hex_preview, "{offset:04x}  ");
        for &b in chunk {
            let _ = write!(hex_preview, "{b:02x} ");
        }
        for _ in chunk.len()..16 {
            hex_preview.push_str("   ");
        }
        hex_preview.push(' ');
        for &b in chunk {
            hex_preview.push(if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            });
        }
        hex_preview.push('\n');
    }

    RenderedResponse::Binary {
        content_type: if ct.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            ct.to_owned()
        },
        byte_len: effective.len(),
        hex_preview,
    }
}

fn decode_image_bitmap(bytes: &[u8], ct_low: &str) -> Option<(Bitmap, &'static str)> {
    if (bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
        || ct_low.contains("image/png"))
        && let Ok(bmp) = Bitmap::from_png(bytes)
    {
        return Some((bmp, "image/png"));
    }
    None
}

fn decode_data_uri_image(src: &str) -> Option<Bitmap> {
    let trimmed = src.trim();
    if !trimmed.starts_with("data:image/") {
        return None;
    }
    let (meta, data) = trimmed.split_once(',')?;
    if !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    let cleaned: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .ok()?;
    if decoded.len() > MAX_RENDER_IMAGE_BYTES {
        return None;
    }
    let meta_low = meta.to_ascii_lowercase();
    decode_image_bitmap(&decoded, &meta_low).map(|(b, _)| b)
}

/// Renders the cached [`RenderedResponse`] inside the Repeater or Proxy Response pane.
pub fn show_rendered_response(
    rendered: &RenderedResponse,
    cfg: RenderViewConfig<'_>,
    ui: &mut Ui<'_>,
) -> RenderViewOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let mut action: Option<RenderViewAction> = None;
    let mut webview_slot: Option<PreviewWebViewSlot> = None;
    let mut menu_open = false;
    let is_html = matches!(rendered, RenderedResponse::Html(_));
    let use_native_webview = is_html && cfg.native_webview_available;

    let card_bg = if is_dark {
        Color::hex(0x1e2430)
    } else {
        Color::hex(0xf8f9fb)
    };

    let (_, container_resp) = ui
        .column()
        .fill()
        .min_w(0)
        .bg(t.background)
        .children_with_response(|ui| {
        // Slim render info bar + external resource toggle (HTML WebView) + "浏览器打开" button
        let render_bar_w = ui.available_width();
        ui.row()
            .w_fill()
            .min_w(0)
            .h(30)
            .px(12)
            .gap(8)
            .items_center()
            .overflow_hidden()
            .bg(t.background)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        let show_badge = render_bar_w >= 420.0;
                        match rendered {
                            RenderedResponse::Image {
                                mime,
                                width,
                                height,
                                byte_len,
                                ..
                            } => {
                                ui.text(format_args!("{width} × {height}"))
                                    .text_size(11.5)
                                    .truncate();
                                if show_badge {
                                    ui.text(format_args!(
                                        "{mime} · {}",
                                        ByteSizeDisplay(*byte_len)
                                    ))
                                    .text_size(11.0)
                                    .muted()
                                    .truncate();
                                }
                            }
                            RenderedResponse::Html(doc) => {
                                let title = doc
                                    .title
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("HTML 页面预览");
                                ui.text(title).text_size(11.5).truncate();
                                if show_badge {
                                    let badge = if use_native_webview {
                                        "原生 WebView · 禁用 JS"
                                    } else {
                                        "离线安全渲染（不执行 JS）"
                                    };
                                    ui.text(badge).text_size(11.0).muted().truncate();
                                }
                            }
                            RenderedResponse::Json { byte_len, .. } => {
                                ui.text("JSON 结构视图").text_size(11.5).truncate();
                                if show_badge {
                                    ui.text(ByteSizeDisplay(*byte_len))
                                        .text_size(11.0)
                                        .muted()
                                        .truncate();
                                }
                            }
                            RenderedResponse::PlainText {
                                content_type,
                                truncated,
                                ..
                            } => {
                                ui.text(content_type.as_str()).text_size(11.5).truncate();
                                if show_badge {
                                    let badge = if *truncated {
                                        "已截断预览"
                                    } else {
                                        "纯文本"
                                    };
                                    ui.text(badge).text_size(11.0).muted().truncate();
                                }
                            }
                            RenderedResponse::Binary {
                                content_type,
                                byte_len,
                                ..
                            } => {
                                ui.text(content_type.as_str()).text_size(11.5).truncate();
                                if show_badge {
                                    ui.text(ByteSizeDisplay(*byte_len))
                                        .text_size(11.0)
                                        .muted()
                                        .truncate();
                                }
                            }
                            RenderedResponse::Empty => {
                                ui.text("空响应体").text_size(11.5).truncate();
                            }
                        }
                    });
                if use_native_webview {
                    let mut allow_ext = cfg.allow_external;
                    let ext_label = if render_bar_w < 380.0 {
                        "外链"
                    } else {
                        "外链样式/图片"
                    };
                    crate::views::with_toolbar_controls(ui, |ui| {
                        if ui
                            .checkbox(&mut allow_ext, ext_label)
                            .aria_label("允许加载外链样式和图片")
                            .tooltip("开启后使用目标站点 Base URL 加载外链 CSS 与图片（仍禁用 JS）；关闭则严格离线")
                            .changed()
                        {
                            action = Some(RenderViewAction::ToggleExternalResources(allow_ext));
                        }
                    });
                }
                if cfg.base_url.is_some() {
                    let open_btn = ui
                        .button("浏览器打开")
                        .icon(IconName::Globe)
                        .small()
                        .outline()
                        .when(render_bar_w < 320.0, |b| b.icon_only())
                        .aria_label("在系统浏览器中打开")
                        .tooltip("在系统默认浏览器中打开当前请求的 URL");
                    if open_btn.clicked() {
                        action = Some(RenderViewAction::OpenInBrowser);
                    }
                }
            });
        ui.separator();

        match rendered {
            RenderedResponse::Empty => {
                ui.column().fill().center().children(|ui| {
                    ui.text("响应体为空").text_sm().muted();
                });
            }
            RenderedResponse::Image {
                bitmap,
                width,
                height,
                ..
            } => {
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .p(16)
                    .scrollbar_gutter()
                    .children(|ui| {
                        let max_w = (ui.available_width() - 56.0).clamp(160.0, 560.0);
                        let max_h = 460.0_f32;
                        let fw = (*width).max(1) as f32;
                        let fh = (*height).max(1) as f32;
                        let scale = (max_w / fw).min(max_h / fh).min(1.0);
                        let dw = (fw * scale).round().max(16.0);
                        let dh = (fh * scale).round().max(16.0);
                        ui.column().w_fill().items_center().gap(10).children(|ui| {
                            ui.column()
                                .p(10)
                                .rounded(8)
                                .bg(card_bg)
                                .border(1.0, t.border)
                                .children(|ui| {
                                    ui.image(bitmap).size(dw, dh).alt("响应图片预览");
                                });
                        });
                    });
            }
            RenderedResponse::Html(doc) if use_native_webview => {
                // Reserve an exact full-bleed viewport rect for the embedded OS WebView.
                // Use theme background (never hardcoded #FFFFFF) so Dark mode never glares while
                // WebView initializes or is hidden behind an overlay/dialog.
                let (_, host_resp) = ui
                    .column()
                    .fill()
                    .min_w(0)
                    .bg(t.background)
                    .children_with_response(|_| {});
                let raw_len = doc.raw_html.len();
                let raw_ptr = doc.raw_html.as_ptr() as usize;
                let raw_hash = fast_str_sample_hash(&doc.raw_html);
                let (content_key, prepared_html) = ui.local_mut(
                    ("wv_prep_cache", cfg.content_key_salt),
                    CachedPreparedWebView::default,
                    |cache| {
                        let same = cache.raw_len == raw_len
                            && cache.raw_ptr == raw_ptr
                            && cache.raw_hash == raw_hash
                            && cache.salt == cfg.content_key_salt
                            && cache.allow_external == cfg.allow_external
                            && cache.base_url.as_deref() == cfg.base_url;
                        if !same {
                            cache.raw_len = raw_len;
                            cache.raw_ptr = raw_ptr;
                            cache.raw_hash = raw_hash;
                            cache.salt = cfg.content_key_salt;
                            cache.allow_external = cfg.allow_external;
                            cache.base_url = cfg.base_url.map(ToOwned::to_owned);
                            cache.content_key = hash_webview_content(
                                cfg.content_key_salt,
                                cfg.allow_external,
                                cfg.base_url,
                                &doc.raw_html,
                            );
                            cache.prepared_html = Arc::from(prepare_webview_html(
                                &doc.raw_html,
                                cfg.base_url,
                                cfg.allow_external,
                            ));
                        }
                        (cache.content_key, Arc::clone(&cache.prepared_html))
                    },
                );
                webview_slot = Some(PreviewWebViewSlot {
                    rect: host_resp.rect(),
                    content_key,
                    prepared_html,
                });
            }
            RenderedResponse::Html(doc) => {
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .p(16)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .max_w(760)
                            .gap(10)
                            .children(|ui| {
                                if doc.blocks.is_empty() {
                                    ui.text("未解析到可显示的静态 HTML 内容（可能依赖前端 JS 动态渲染，可点击右上角「浏览器打开」）")
                                        .text_sm()
                                        .muted();
                                }
                                for (idx, block) in doc.blocks.iter().enumerate() {
                                    ui.key(("html_blk", idx), |ui| {
                                        render_html_block(
                                            block,
                                            card_bg,
                                            is_dark,
                                            ui,
                                            &mut action,
                                        );
                                    });
                                }
                                if doc.truncated {
                                    ui.text("内容较长，已截断后续节点；可点击右上角「浏览器打开」查看完整页面")
                                        .text_size(11.5)
                                        .muted();
                                }
                            });
                    });
            }
            RenderedResponse::Json { value, .. } => {
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .p(14)
                    .scrollbar_gutter()
                    .children(|ui| {
                        let mut budget = MAX_JSON_NODES;
                        ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                            render_json_value(None, value, 0, &mut budget, is_dark, ui);
                            if budget == 0 {
                                ui.text("JSON 节点较多，已截断剩余条目（可切至 Pretty 查看全文）")
                                    .text_size(11.5)
                                    .muted();
                            }
                        });
                    });
            }
            RenderedResponse::PlainText {
                text, truncated, ..
            } => {
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .p(14)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                            ui.rich_text::<()>(|rt| {
                                rt.text(text.as_str()).mono();
                            })
                            .w_fill()
                            .text_size(12.5)
                            .line_height(19.0)
                            .selectable();
                            if *truncated {
                                ui.text("已截断超长文本预览").text_size(11.5).muted();
                            }
                        });
                    });
            }
            RenderedResponse::Binary {
                content_type,
                byte_len,
                hex_preview,
            } => {
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .p(16)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .max_w(720)
                            .gap(10)
                            .children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.badge(content_type.as_str()).tone(Tone::Neutral);
                                    ui.text(format_args!(
                                        "二进制响应 ({})",
                                        ByteSizeDisplay(*byte_len)
                                    ))
                                    .text_sm()
                                    .muted();
                                });
                                ui.column()
                                    .w_fill()
                                    .p(10)
                                    .rounded(8)
                                    .bg(card_bg)
                                    .border(1.0, t.border)
                                    .children(|ui| {
                                        ui.rich_text::<()>(|rt| {
                                            rt.text(hex_preview.as_str()).mono();
                                        })
                                        .w_fill()
                                        .text_size(11.5)
                                        .line_height(17.5)
                                        .selectable();
                                    });
                            });
                    });
            }
        }
    });

    if let Some(cm) = cfg.context_menu {
        ui.context_menu(&container_resp).children(|ui| {
            menu_open = true;
            if ui
                .menu_item(cm.send_to_repeater_label)
                .icon(IconName::Send)
                .clicked()
            {
                action = Some(RenderViewAction::SendToRepeater);
            }
            if cfg.base_url.is_some()
                && ui
                    .menu_item("在系统浏览器中打开")
                    .icon(IconName::Globe)
                    .clicked()
            {
                action = Some(RenderViewAction::OpenInBrowser);
            }
            if let Some(inv) = show_plugin_menu_items(
                ui,
                cm.plugin_target,
                cm.plugin_actions,
                false,
                true,
            ) {
                action = Some(RenderViewAction::RunPluginAction(inv));
            }
            if let Some(ai_act) = show_ai_context_submenu(ui, true, None, None, true) {
                action = Some(RenderViewAction::AiAction(ai_act));
            }
        });
    }

    RenderViewOutcome {
        action,
        webview_slot,
        menu_open,
    }
}

fn render_html_block(
    block: &HtmlBlock,
    card_bg: Color,
    is_dark: bool,
    ui: &mut Ui<'_>,
    action: &mut Option<RenderViewAction>,
) {
    let t = ui.theme();
    match block {
        HtmlBlock::Heading { level, text } => {
            let size = match level {
                1 => 20.0,
                2 => 17.0,
                3 => 15.0,
                4 => 13.5,
                _ => 12.5,
            };
            ui.rich_text::<()>(|rt| {
                rt.bold(text.as_str());
            })
            .w_fill()
            .text_size(size)
            .line_height(size * 1.4)
            .selectable();
        }
        HtmlBlock::Paragraph(runs) => {
            let link_color = t.accent;
            let code_color = if is_dark {
                Color::hex(0xc77dbb)
            } else {
                Color::hex(0x871094)
            };
            let clicked_href = ui
                .rich_text::<String>(|rt| {
                    for run in runs {
                        match run {
                            HtmlInline::Text(s) => {
                                rt.text(s.as_str());
                            }
                            HtmlInline::Bold(s) => {
                                rt.bold(s.as_str());
                            }
                            HtmlInline::Italic(s) => {
                                rt.text(s.as_str()).italic();
                            }
                            HtmlInline::Code(s) => {
                                rt.text(s.as_str()).mono().text_color(code_color);
                            }
                            HtmlInline::Link { label, href } => {
                                if href.is_empty() {
                                    rt.text(label.as_str()).text_color(link_color);
                                } else {
                                    rt.link(label.as_str(), href.clone())
                                        .text_color(link_color);
                                }
                            }
                        }
                    }
                })
                .w_fill()
                .text_size(13.0)
                .line_height(20.5)
                .selectable()
                .clicked_key();
            if let Some(href) = clicked_href {
                *action = Some(RenderViewAction::CopyText(href, "已复制链接地址"));
            }
        }
        HtmlBlock::List { ordered, items } => {
            ui.column().w_fill().pl(8).gap(4).children(|ui| {
                for (idx, item) in items.iter().enumerate() {
                    ui.row().w_fill().gap(8).children(|ui| {
                        if *ordered {
                            ui.text(format_args!("{}.", idx + 1)).text_size(12.5).muted();
                        } else {
                            ui.text("•").text_size(12.5).muted();
                        }
                        ui.row().w_fill().min_w(0).children(|ui| {
                            ui.rich_text::<()>(|rt| {
                                rt.text(item.as_str());
                            })
                            .w_fill()
                            .text_size(12.5)
                            .line_height(19.0)
                            .selectable();
                        });
                    });
                }
            });
        }
        HtmlBlock::CodeBlock(code) => {
            ui.column()
                .w_fill()
                .p(10)
                .rounded(7)
                .bg(card_bg)
                .border(1.0, t.border)
                .children(|ui| {
                    ui.rich_text::<()>(|rt| {
                        rt.text(code.as_str()).mono();
                    })
                    .w_fill()
                    .text_size(12.0)
                    .line_height(18.0)
                    .selectable();
                });
        }
        HtmlBlock::Quote(text) => {
            ui.row()
                .w_fill()
                .pl(10)
                .pr(10)
                .py(6)
                .gap(10)
                .rounded(6)
                .bg(card_bg)
                .children(|ui| {
                    ui.column().w(3).h_fill().bg(t.accent).rounded(2);
                    ui.row().w_fill().min_w(0).children(|ui| {
                        ui.rich_text::<()>(|rt| {
                            rt.text(text.as_str()).italic();
                        })
                        .w_fill()
                        .text_size(12.5)
                        .line_height(19.0)
                        .selectable();
                    });
                });
        }
        HtmlBlock::Table { headers, rows } => {
            let col_count = headers
                .len()
                .max(rows.iter().map(Vec::len).max().unwrap_or(0))
                .clamp(1, 8);
            ui.column()
                .w_fill()
                .rounded(7)
                .border(1.0, t.border)
                .children(|ui| {
                    if !headers.is_empty() {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(6)
                            .gap(8)
                            .rounded_t(6)
                            .bg(card_bg)
                            .children(|ui| {
                                for c in 0..col_count {
                                    let cell = headers.get(c).map(String::as_str).unwrap_or("");
                                    ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                        ui.text(cell).text_size(11.5).truncate();
                                    });
                                }
                            });
                    }
                    for row in rows.iter().take(50) {
                        ui.separator();
                        ui.row().w_fill().px(10).py(6).gap(8).children(|ui| {
                            for c in 0..col_count {
                                let cell = row.get(c).map(String::as_str).unwrap_or("");
                                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                    ui.text(cell).text_size(12.0).truncate();
                                });
                            }
                        });
                    }
                });
        }
        HtmlBlock::Form {
            heading,
            method,
            action: form_action,
            fields,
        } => {
            ui.column()
                .w_fill()
                .max_w(420)
                .p(16)
                .gap(10)
                .rounded(8)
                .bg(card_bg)
                .border(1.0, t.border)
                .children(|ui| {
                    if let Some(h) = heading.as_deref()
                        && !h.is_empty()
                    {
                        ui.rich_text::<()>(|rt| {
                            rt.bold(h);
                        })
                        .w_fill()
                        .text_size(17.0)
                        .line_height(24.0)
                        .selectable();
                    }
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.badge(method.as_str()).tone(Tone::Accent);
                        ui.text(if form_action.is_empty() {
                            "(当前路径)"
                        } else {
                            form_action.as_str()
                        })
                        .text_size(11.0)
                        .mono()
                        .muted()
                        .truncate();
                    });
                    for field in fields.iter().take(30) {
                        if field.field_type == "hidden" {
                            continue;
                        }
                        if field.tag == "button"
                            || field.field_type == "submit"
                            || field.field_type == "button"
                        {
                            let btn_label = if !field.value.is_empty() {
                                field.value.as_str()
                            } else if !field.name.is_empty() {
                                field.name.as_str()
                            } else {
                                "Submit"
                            };
                            ui.row()
                                .w_fill()
                                .h(34)
                                .rounded(6)
                                .bg(t.accent)
                                .center()
                                .children(|ui| {
                                    ui.text(btn_label)
                                        .text_size(13.0)
                                        .text_color(t.accent_foreground);
                                });
                        } else if field.field_type == "checkbox" || field.field_type == "radio" {
                            let label = if !field.label.is_empty() {
                                field.label.as_str()
                            } else if !field.placeholder.is_empty() {
                                field.placeholder.as_str()
                            } else if !field.name.is_empty() {
                                field.name.as_str()
                            } else {
                                field.field_type.as_str()
                            };
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.column()
                                    .w(14)
                                    .h(14)
                                    .rounded(if field.field_type == "radio" { 7 } else { 3 })
                                    .bg(t.background)
                                    .border(1.0, t.border);
                                ui.text(label).text_size(12.5);
                            });
                        } else {
                            let placeholder = if !field.value.is_empty() {
                                field.value.as_str()
                            } else if !field.placeholder.is_empty() {
                                field.placeholder.as_str()
                            } else if !field.label.is_empty() {
                                field.label.as_str()
                            } else if !field.name.is_empty() {
                                field.name.as_str()
                            } else {
                                field.tag.as_str()
                            };
                            ui.row()
                                .w_fill()
                                .h(34)
                                .px(10)
                                .items_center()
                                .rounded(6)
                                .bg(t.background)
                                .border(1.0, t.border)
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.text(placeholder)
                                                .text_size(12.5)
                                                .muted()
                                                .truncate();
                                        });
                                });
                        }
                    }
                });
        }
        HtmlBlock::Image {
            alt,
            src_hint,
            bitmap,
        } => {
            if let Some(bmp) = bitmap {
                let (w, h) = bmp.size();
                let scale = (420.0 / w.max(1) as f32).min(280.0 / h.max(1) as f32).min(1.0);
                ui.image(bmp)
                    .size((w as f32 * scale).max(16.0), (h as f32 * scale).max(16.0))
                    .alt(alt.as_str());
            } else {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .rounded(6)
                    .bg(card_bg)
                    .border(1.0, t.border)
                    .children(|ui| {
                        ui.icon(IconName::Image)
                            .size(14)
                            .text_color(t.muted_foreground);
                        ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                            if !alt.is_empty() {
                                ui.text(format_args!("{alt}  ({src_hint})"))
                                    .text_size(11.5)
                                    .mono()
                                    .muted()
                                    .truncate();
                            } else {
                                ui.text(src_hint.as_str())
                                    .text_size(11.5)
                                    .mono()
                                    .muted()
                                    .truncate();
                            }
                        });
                    });
            }
        }
        HtmlBlock::Divider => {
            ui.separator();
        }
    }
}

#[derive(Clone, Copy)]
enum JsonRowKey<'a> {
    Field(&'a str),
    Index(usize),
}

impl std::fmt::Display for JsonRowKey<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Field(k) => write!(f, "{k}:"),
            Self::Index(i) => write!(f, "[{i}]:"),
        }
    }
}

fn render_json_value(
    key: Option<JsonRowKey<'_>>,
    val: &serde_json::Value,
    depth: usize,
    budget: &mut usize,
    is_dark: bool,
    ui: &mut Ui<'_>,
) {
    if *budget == 0 || depth > 12 {
        return;
    }
    *budget = budget.saturating_sub(1);

    let key_color = if is_dark {
        Color::hex(0xc77dbb)
    } else {
        Color::hex(0x871094)
    };
    let str_color = if is_dark {
        Color::hex(0x6aab73)
    } else {
        Color::hex(0x057414)
    };
    let num_color = if is_dark {
        Color::hex(0x2aacb8)
    } else {
        Color::hex(0x1750eb)
    };
    let kw_color = if is_dark {
        Color::hex(0xcf8e6d)
    } else {
        Color::hex(0x0033b3)
    };
    let indent = (depth as f32 * 14.0).min(140.0);

    match val {
        serde_json::Value::Object(map) => {
            ui.row().w_fill().pl(indent).gap(6).items_center().children(|ui| {
                if let Some(k) = key {
                    ui.text(k)
                        .text_size(12.0)
                        .mono()
                        .text_color(key_color);
                }
                ui.text(format_args!("{{ {} 项 }}", map.len()))
                    .text_size(11.5)
                    .mono()
                    .muted();
            });
            for (k, v) in map {
                if *budget == 0 {
                    break;
                }
                render_json_value(Some(JsonRowKey::Field(k)), v, depth + 1, budget, is_dark, ui);
            }
        }
        serde_json::Value::Array(arr) => {
            ui.row().w_fill().pl(indent).gap(6).items_center().children(|ui| {
                if let Some(k) = key {
                    ui.text(k)
                        .text_size(12.0)
                        .mono()
                        .text_color(key_color);
                }
                ui.text(format_args!("[ {} 项 ]", arr.len()))
                    .text_size(11.5)
                    .mono()
                    .muted();
            });
            for (idx, item) in arr.iter().enumerate() {
                if *budget == 0 {
                    break;
                }
                render_json_value(
                    Some(JsonRowKey::Index(idx)),
                    item,
                    depth + 1,
                    budget,
                    is_dark,
                    ui,
                );
            }
        }
        _ => {
            ui.row().w_fill().pl(indent).gap(6).children(|ui| {
                if let Some(k) = key {
                    ui.text(k)
                        .text_size(12.0)
                        .mono()
                        .text_color(key_color);
                }
                ui.row().w_fill().min_w(0).children(|ui| {
                    ui.rich_text::<()>(|rt| match val {
                        serde_json::Value::String(s) => {
                            rt.text("\"").mono().text_color(str_color);
                            rt.text(s.as_str()).mono().text_color(str_color);
                            rt.text("\"").mono().text_color(str_color);
                        }
                        serde_json::Value::Number(n) => {
                            rt.text(format_args!("{n}")).mono().text_color(num_color);
                        }
                        serde_json::Value::Bool(b) => {
                            rt.text(if *b { "true" } else { "false" })
                                .mono()
                                .text_color(kw_color);
                        }
                        serde_json::Value::Null => {
                            rt.text("null").mono().text_color(kw_color);
                        }
                        _ => unreachable!(),
                    })
                    .w_fill()
                    .text_size(12.0)
                    .line_height(18.0)
                    .selectable();
                });
            });
        }
    }
}

struct ByteSizeDisplay(usize);

impl std::fmt::Display for ByteSizeDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 >= 1024 * 1024 {
            write!(f, "{:.1} MiB", self.0 as f64 / (1024.0 * 1024.0))
        } else if self.0 >= 1024 {
            write!(f, "{:.1} KiB", self.0 as f64 / 1024.0)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency lightweight HTML -> RenderedHtmlDoc parser
// ---------------------------------------------------------------------------

fn parse_html_document(src: &str) -> RenderedHtmlDoc {
    let mut doc = RenderedHtmlDoc {
        raw_html: src.to_owned(),
        ..RenderedHtmlDoc::default()
    };
    let mut i = 0;
    let len = src.len();
    let mut pending_runs: Vec<HtmlInline> = Vec::new();
    let mut bold_depth: usize = 0;
    let mut italic_depth: usize = 0;
    let mut code_depth: usize = 0;
    let mut active_link_href: Option<String> = None;

    let flush_runs = |runs: &mut Vec<HtmlInline>, doc: &mut RenderedHtmlDoc| {
        if runs.is_empty() || doc.blocks.len() >= MAX_HTML_BLOCKS {
            runs.clear();
            return;
        }
        let has_visible = runs.iter().any(|r| match r {
            HtmlInline::Text(s)
            | HtmlInline::Bold(s)
            | HtmlInline::Italic(s)
            | HtmlInline::Code(s) => !s.trim().is_empty(),
            HtmlInline::Link { label, .. } => !label.trim().is_empty(),
        });
        if has_visible {
            doc.blocks.push(HtmlBlock::Paragraph(std::mem::take(runs)));
        } else {
            runs.clear();
        }
    };

    while i < len {
        if doc.blocks.len() >= MAX_HTML_BLOCKS {
            doc.truncated = true;
            break;
        }
        let rest = &src[i..];
        if rest.starts_with("<!--") {
            i = rest.find("-->").map(|p| i + p + 3).unwrap_or(len);
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            i = find_html_tag_end(src, i);
            continue;
        }
        if rest.starts_with("</") {
            let end = find_html_tag_end(src, i);
            let name = parse_tag_name(&src[i..end]);
            match name.as_str() {
                "b" | "strong" => bold_depth = bold_depth.saturating_sub(1),
                "i" | "em" => italic_depth = italic_depth.saturating_sub(1),
                "code" | "kbd" => code_depth = code_depth.saturating_sub(1),
                "a" => active_link_href = None,
                "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav" => {
                    flush_runs(&mut pending_runs, &mut doc);
                }
                _ => {}
            }
            i = end;
            continue;
        }
        if rest.starts_with('<') {
            let end = find_html_tag_end(src, i);
            let raw_tag = &src[i..end];
            let name = parse_tag_name(raw_tag);

            // Skip non-visual blocks entirely (`script`, `style`, `noscript`, `svg`, `template`)
            if matches!(
                name.as_str(),
                "script" | "style" | "noscript" | "template" | "svg"
            ) {
                i = skip_to_close_tag(src, end, &name);
                continue;
            }

            if name == "title" {
                let (inner, next) = read_until_close_tag(src, end, "title");
                let cleaned = collapse_ws(&decode_html_entities(&strip_tags(inner)));
                if !cleaned.is_empty() {
                    doc.title = Some(cleaned);
                }
                i = next;
                continue;
            }

            if matches!(name.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                flush_runs(&mut pending_runs, &mut doc);
                let level = name.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                let (inner, next) = read_until_close_tag(src, end, &name);
                let text = collapse_ws(&decode_html_entities(&strip_tags(inner)));
                if !text.is_empty() && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::Heading { level, text });
                }
                i = next;
                continue;
            }

            if name == "pre" {
                flush_runs(&mut pending_runs, &mut doc);
                let (inner, next) = read_until_close_tag(src, end, "pre");
                let text = decode_html_entities(&strip_tags(inner));
                if !text.trim().is_empty() && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks
                        .push(HtmlBlock::CodeBlock(text.trim_matches('\n').to_owned()));
                }
                i = next;
                continue;
            }

            if name == "blockquote" {
                flush_runs(&mut pending_runs, &mut doc);
                let (inner, next) = read_until_close_tag(src, end, "blockquote");
                let text = collapse_ws(&decode_html_entities(&strip_tags(inner)));
                if !text.is_empty() && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::Quote(text));
                }
                i = next;
                continue;
            }

            if name == "ul" || name == "ol" {
                flush_runs(&mut pending_runs, &mut doc);
                let (inner, next) = read_until_close_tag(src, end, &name);
                let items = extract_list_items(inner);
                if !items.is_empty() && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::List {
                        ordered: name == "ol",
                        items,
                    });
                }
                i = next;
                continue;
            }

            if name == "table" {
                flush_runs(&mut pending_runs, &mut doc);
                let (inner, next) = read_until_close_tag(src, end, "table");
                let (headers, rows) = extract_table(inner);
                if (!headers.is_empty() || !rows.is_empty()) && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::Table { headers, rows });
                }
                i = next;
                continue;
            }

            if name == "form" {
                flush_runs(&mut pending_runs, &mut doc);
                let method = extract_attr(raw_tag, "method")
                    .map(|m| m.to_ascii_uppercase())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| "GET".to_owned());
                let form_action = extract_attr(raw_tag, "action").unwrap_or_default();
                let (inner, next) = read_until_close_tag(src, end, "form");
                let (heading, fields) = extract_form_content(inner);
                if (!fields.is_empty() || heading.is_some()) && doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::Form {
                        heading,
                        method,
                        action: decode_html_entities(&form_action),
                        fields,
                    });
                }
                i = next;
                continue;
            }

            if name == "img" {
                flush_runs(&mut pending_runs, &mut doc);
                let src_attr = decode_html_entities(&extract_attr(raw_tag, "src").unwrap_or_default());
                let alt = decode_html_entities(&extract_attr(raw_tag, "alt").unwrap_or_default());
                if !src_attr.is_empty() || !alt.is_empty() {
                    let bitmap = decode_data_uri_image(&src_attr);
                    let src_hint = if src_attr.starts_with("data:") {
                        "data:image".to_owned()
                    } else {
                        src_attr
                    };
                    if doc.blocks.len() < MAX_HTML_BLOCKS {
                        doc.blocks.push(HtmlBlock::Image {
                            alt,
                            src_hint,
                            bitmap,
                        });
                    }
                }
                i = end;
                continue;
            }

            if name == "hr" {
                flush_runs(&mut pending_runs, &mut doc);
                if doc.blocks.len() < MAX_HTML_BLOCKS {
                    doc.blocks.push(HtmlBlock::Divider);
                }
                i = end;
                continue;
            }

            if name == "br" {
                flush_runs(&mut pending_runs, &mut doc);
                i = end;
                continue;
            }

            match name.as_str() {
                "b" | "strong" => bold_depth += 1,
                "i" | "em" => italic_depth += 1,
                "code" | "kbd" => code_depth += 1,
                "a" => {
                    active_link_href =
                        extract_attr(raw_tag, "href").map(|h| decode_html_entities(&h));
                }
                "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav" => {
                    flush_runs(&mut pending_runs, &mut doc);
                }
                _ => {}
            }
            i = end;
            continue;
        }

        // Text node
        let next_lt = rest.find('<').map(|p| i + p).unwrap_or(len);
        let decoded = decode_html_entities(&src[i..next_lt]);
        let collapsed = collapse_ws_preserving_edges(&decoded);
        if !collapsed.is_empty() {
            if let Some(href) = active_link_href.as_ref() {
                pending_runs.push(HtmlInline::Link {
                    label: collapsed,
                    href: href.clone(),
                });
            } else if code_depth > 0 {
                pending_runs.push(HtmlInline::Code(collapsed));
            } else if bold_depth > 0 {
                pending_runs.push(HtmlInline::Bold(collapsed));
            } else if italic_depth > 0 {
                pending_runs.push(HtmlInline::Italic(collapsed));
            } else {
                pending_runs.push(HtmlInline::Text(collapsed));
            }
        }
        i = next_lt;
    }

    flush_runs(&mut pending_runs, &mut doc);
    doc
}

fn find_html_tag_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_tag_name(raw_tag: &str) -> String {
    let inner = raw_tag
        .trim_start_matches('<')
        .trim_start_matches('/')
        .trim_start();
    let end = inner
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        .unwrap_or(inner.len());
    inner[..end].to_ascii_lowercase()
}

fn find_close_tag(src: &str, from: usize, tag_lower: &str) -> Option<usize> {
    let needle = format!("</{tag_lower}");
    let hay = src.as_bytes();
    let nb = needle.as_bytes();
    if from + nb.len() > hay.len() {
        return None;
    }
    for i in from..=hay.len() - nb.len() {
        if hay[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            let after = i + nb.len();
            if after < hay.len() && (hay[after] == b'>' || hay[after].is_ascii_whitespace()) {
                return Some(i);
            }
        }
    }
    None
}

fn skip_to_close_tag(src: &str, from: usize, tag_lower: &str) -> usize {
    match find_close_tag(src, from, tag_lower) {
        Some(pos) => find_html_tag_end(src, pos),
        None => src.len(),
    }
}

fn read_until_close_tag<'a>(src: &'a str, from: usize, tag_lower: &str) -> (&'a str, usize) {
    match find_close_tag(src, from, tag_lower) {
        Some(pos) => (&src[from..pos], find_html_tag_end(src, pos)),
        None => (&src[from..], src.len()),
    }
}

fn extract_attr(raw_tag: &str, attr_name: &str) -> Option<String> {
    let bytes = raw_tag.as_bytes();
    let mut i = 1;
    // Skip tag name
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &raw_tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vs = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                val = raw_tag[vs..i].to_owned();
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let vs = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                val = raw_tag[vs..i].to_owned();
            }
        }
        if name.eq_ignore_ascii_case(attr_name) {
            return Some(val);
        }
    }
    None
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let len = s.len();
    while i < len {
        if s[i..].starts_with("<!--") {
            i = s[i..].find("-->").map(|p| i + p + 3).unwrap_or(len);
        } else if s.as_bytes()[i] == b'<' {
            i = find_html_tag_end(s, i);
        } else {
            let next = s[i..].find('<').map(|p| i + p).unwrap_or(len);
            out.push_str(&s[i..next]);
            i = next;
        }
    }
    out
}

fn extract_list_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < inner.len() && items.len() < 80 {
        let Some(rel) = inner[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        let end = find_html_tag_end(inner, pos);
        let name = parse_tag_name(&inner[pos..end]);
        if name == "li" {
            let (li_inner, next) = read_until_close_tag(inner, end, "li");
            let text = collapse_ws(&decode_html_entities(&strip_tags(li_inner)));
            if !text.is_empty() {
                items.push(text);
            }
            i = next;
        } else {
            i = end;
        }
    }
    items
}

fn extract_table(inner: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let mut headers = Vec::new();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < inner.len() && rows.len() < 60 {
        let Some(rel) = inner[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        let end = find_html_tag_end(inner, pos);
        let name = parse_tag_name(&inner[pos..end]);
        if name == "tr" {
            let (tr_inner, next) = read_until_close_tag(inner, end, "tr");
            let mut row_cells = Vec::new();
            let mut is_header_row = false;
            let mut j = 0;
            while j < tr_inner.len() {
                let Some(cr) = tr_inner[j..].find('<') else {
                    break;
                };
                let cpos = j + cr;
                let cend = find_html_tag_end(tr_inner, cpos);
                let cname = parse_tag_name(&tr_inner[cpos..cend]);
                if cname == "th" || cname == "td" {
                    if cname == "th" {
                        is_header_row = true;
                    }
                    let (cell_inner, cnext) = read_until_close_tag(tr_inner, cend, &cname);
                    row_cells.push(collapse_ws(&decode_html_entities(&strip_tags(cell_inner))));
                    j = cnext;
                } else {
                    j = cend;
                }
            }
            if !row_cells.is_empty() {
                if is_header_row && headers.is_empty() {
                    headers = row_cells;
                } else {
                    rows.push(row_cells);
                }
            }
            i = next;
        } else {
            i = end;
        }
    }
    (headers, rows)
}

fn extract_form_content(inner: &str) -> (Option<String>, Vec<HtmlFormField>) {
    extract_form_content_with_depth(inner, 0)
}

fn extract_form_content_with_depth(
    inner: &str,
    depth: usize,
) -> (Option<String>, Vec<HtmlFormField>) {
    let mut heading: Option<String> = None;
    let mut fields = Vec::new();
    let mut i = 0;
    while i < inner.len() && fields.len() < 40 {
        let Some(rel) = inner[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        let end = find_html_tag_end(inner, pos);
        let raw_tag = &inner[pos..end];
        let name = parse_tag_name(raw_tag);
        match name.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let (h_inner, next) = read_until_close_tag(inner, end, &name);
                let text = collapse_ws(&decode_html_entities(&strip_tags(h_inner)));
                if !text.is_empty() && heading.is_none() {
                    heading = Some(text);
                }
                i = next;
            }
            "label" => {
                let (lbl_inner, next) = read_until_close_tag(inner, end, "label");
                if depth < MAX_FORM_RECURSION_DEPTH {
                    let label_text = collapse_ws(&decode_html_entities(&strip_tags(lbl_inner)));
                    let (_, mut nested) = extract_form_content_with_depth(lbl_inner, depth + 1);
                    if !nested.is_empty() {
                        for f in &mut nested {
                            if f.label.is_empty() && !label_text.is_empty() {
                                f.label = label_text.clone();
                            }
                        }
                        fields.extend(nested);
                    }
                }
                i = next;
            }
            "input" => {
                let field_type = extract_attr(raw_tag, "type")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "text".to_owned())
                    .to_ascii_lowercase();
                fields.push(HtmlFormField {
                    tag: "input".to_owned(),
                    field_type,
                    name: decode_html_entities(&extract_attr(raw_tag, "name").unwrap_or_default()),
                    label: String::new(),
                    placeholder: decode_html_entities(
                        &extract_attr(raw_tag, "placeholder").unwrap_or_default(),
                    ),
                    value: decode_html_entities(&extract_attr(raw_tag, "value").unwrap_or_default()),
                });
                i = end;
            }
            "textarea" | "select" => {
                let (_, next) = read_until_close_tag(inner, end, &name);
                fields.push(HtmlFormField {
                    tag: name.clone(),
                    field_type: name,
                    name: decode_html_entities(&extract_attr(raw_tag, "name").unwrap_or_default()),
                    label: String::new(),
                    placeholder: decode_html_entities(
                        &extract_attr(raw_tag, "placeholder").unwrap_or_default(),
                    ),
                    value: String::new(),
                });
                i = next;
            }
            "button" => {
                let (btn_inner, next) = read_until_close_tag(inner, end, "button");
                let text = collapse_ws(&decode_html_entities(&strip_tags(btn_inner)));
                fields.push(HtmlFormField {
                    tag: "button".to_owned(),
                    field_type: extract_attr(raw_tag, "type")
                        .unwrap_or_else(|| "submit".to_owned()),
                    name: decode_html_entities(&extract_attr(raw_tag, "name").unwrap_or_default()),
                    label: String::new(),
                    placeholder: String::new(),
                    value: text,
                });
                i = next;
            }
            _ => i = end,
        }
    }
    (heading, fields)
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn collapse_ws_preserving_edges(s: &str) -> String {
    let trimmed = collapse_ws(s);
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len() + 2);
    if s.chars().next().is_some_and(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(&trimmed);
    if s.chars().last().is_some_and(char::is_whitespace) {
        out.push(' ');
    }
    out
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if rest.starts_with('&')
            && let Some(semi) = rest.as_bytes()[..rest.len().min(16)]
                .iter()
                .position(|&b| b == b';')
        {
            let entity = &rest[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" | "#x27" => Some('\''),
                "nbsp" => Some(' '),
                "copy" => Some('©'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "rarr" => Some('→'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                i += semi + 1;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_resp(ct: &str, body: &[u8]) -> RawHttpResponse {
        RawHttpResponse {
            status_code: 200,
            reason: "OK".to_owned(),
            raw_head: format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n\r\n").into_bytes(),
            body: body.to_vec(),
            content_type: Some(ct.to_owned()),
            content_encoding: None,
            is_chunked: false,
            keep_alive: false,
            is_upgrade_101: false,
            truncated: false,
        }
    }

    #[test]
    fn parses_html_title_headings_links_tables_forms_and_strips_scripts() {
        let html = br#"<!doctype html>
        <html lang=en>
          <head>
            <title>Admin &amp; Portal</title>
            <style>body { color: red; }</style>
            <script>alert('xss')</script>
          </head>
          <body>
            <h1>Welcome</h1>
            <p>Click <a href="/login?next=1">Sign in</a> now.</p>
            <table>
              <tr><th>User</th><th>Role</th></tr>
              <tr><td>alice</td><td>admin</td></tr>
            </table>
            <form method="post" action="/api/login">
              <h1>Please sign in</h1>
              <input type="text" name="username" placeholder="Enter user">
              <input type="password" name="password">
              <label><input type="checkbox" name="remember"> Remember me</label>
              <button type="submit">Login</button>
            </form>
          </body>
        </html>"#;
        let rendered = build_rendered_response(&mock_resp("text/html; charset=utf-8", html));
        let RenderedResponse::Html(doc) = rendered else {
            panic!("expected Html rendered response");
        };
        assert_eq!(doc.title.as_deref(), Some("Admin & Portal"));
        assert!(doc
            .blocks
            .iter()
            .any(|b| matches!(b, HtmlBlock::Heading { level: 1, text } if text == "Welcome")));
        assert!(doc.blocks.iter().any(|b| match b {
            HtmlBlock::Paragraph(runs) => runs
                .iter()
                .any(|r| matches!(r, HtmlInline::Link { label, href } if label.trim() == "Sign in" && href == "/login?next=1")),
            _ => false,
        }));
        assert!(doc
            .blocks
            .iter()
            .any(|b| matches!(b, HtmlBlock::Table { headers, rows } if headers == &["User", "Role"] && rows.len() == 1)));
        assert!(doc.blocks.iter().any(|b| matches!(
            b,
            HtmlBlock::Form {
                heading: Some(h),
                method,
                action,
                fields,
            } if h == "Please sign in"
                && method == "POST"
                && action == "/api/login"
                && fields.len() == 4
                && fields.iter().any(|f| f.field_type == "checkbox" && f.label == "Remember me")
        )));
        // Script / style text must never leak into rendered blocks
        let debug_dump = format!("{:?}", doc.blocks);
        assert!(!debug_dump.contains("alert('xss')"));
        assert!(!debug_dump.contains("color: red"));
    }

    #[test]
    fn decodes_json_and_png_responses() {
        let json_r = build_rendered_response(&mock_resp("application/json", br#"{"ok":true,"n":7}"#));
        assert!(matches!(json_r, RenderedResponse::Json { .. }));

        // Minimal valid 1x1 PNG
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let png = base64::engine::general_purpose::STANDARD
            .decode(png_b64)
            .expect("decode png");
        let img_r = build_rendered_response(&mock_resp("image/png", &png));
        assert!(matches!(
            img_r,
            RenderedResponse::Image {
                width: 1,
                height: 1,
                ..
            }
        ));
    }
}
