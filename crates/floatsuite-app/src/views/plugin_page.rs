//! Pure declarative Winc Render host for `.plugin/` bundle tabs (`TabKind::Plugin`).
//!
//! Clicking a `.plugin/` directory in the sidebar opens this Render view directly; expanding its
//! chevron and clicking `index.js` or bundled resources opens them in the standard code editor.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use cpui::{Bitmap, Color, Date, IconName, Scrollbar, Side, Time, Tone, Ui};
use floatsuite_plugin::{
    ActionTarget, MAX_PLUGIN_TABLE_ROWS, MAX_PLUGIN_UI_MENU_DEPTH, PluginInfo, PluginLogLevel,
    PluginOrigin, PluginStatus, PluginTaskStatus, PluginTaskSummary, PluginUiAlign,
    PluginUiBarChartItem, PluginUiBoxDirection, PluginUiButtonVariant, PluginUiCellValue,
    PluginUiHttpMode, PluginUiItemContext, PluginUiJustify, PluginUiMenuItem, PluginUiNode,
    PluginUiOverlaySide, PluginUiPage, PluginUiPageLayout, PluginUiSplitDirection,
    PluginUiTableSelectionMode, PluginUiTone, PluginUiTreeItem, ResolvedPluginMenuAction,
};

use crate::state::{
    FloatSuiteApp, PluginPageState, build_curl_from_request_ref, flatten_json_headers,
    url_from_request_ref,
};
use crate::views::markdown::{MarkdownAction, show_markdown};
use crate::views::plugin_menu::show_plugin_menu_items;
use crate::views::proxy::{DownstreamMenuSnapshot, show_downstream_forward_menu};
use crate::views::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use crate::views::{show_quiet_empty, with_chrome_icons};

const NODE_HASH_ROOT_SEED: u64 = 0x517c_c1b7_2722_0a95;
const TAG_ROOT: u64 = 1;
const TAG_COL: u64 = 2;
const TAG_ROW: u64 = 3;
const TAG_GRID: u64 = 4;
const TAG_CARD: u64 = 5;
const TAG_SPLIT_FIRST: u64 = 6;
const TAG_SPLIT_SECOND: u64 = 7;
const TAG_TABS: u64 = 8;
const TAG_SCROLL: u64 = 9;
const TAG_BOX_COL: u64 = 10;
const TAG_BOX_ROW: u64 = 11;
const TAG_COLLAPSE: u64 = 12;
const TAG_FLOW: u64 = 13;
const TAG_CELL: u64 = 14;
const TAG_KV: u64 = 15;
const TAG_DIALOG_BODY: u64 = 16;
const TAG_DIALOG_FOOTER: u64 = 17;
const TAG_DRAWER_BODY: u64 = 18;
const TAG_DRAWER_FOOTER: u64 = 19;
const TAG_POPOVER: u64 = 20;
const TAG_HOVER_TRIGGER: u64 = 21;
const TAG_HOVER_BODY: u64 = 22;
const TAG_ACCORDION: u64 = 23;
const TAG_REORDER: u64 = 24;

fn to_cpui_side(side: PluginUiOverlaySide) -> Side {
    match side {
        PluginUiOverlaySide::Right => Side::Right,
        PluginUiOverlaySide::Left => Side::Left,
        PluginUiOverlaySide::Top => Side::Top,
        PluginUiOverlaySide::Bottom => Side::Bottom,
    }
}

fn parse_ymd_date(raw: &str) -> Option<Date> {
    let mut parts = raw.trim().split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u8 = parts.next()?.parse().ok()?;
    let d: u8 = parts.next()?.parse().ok()?;
    Date::new(y, m, d)
}

fn format_ymd_date(d: Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn parse_hm_time(raw: &str) -> Option<Time> {
    let mut parts = raw.trim().split(':');
    let h: u8 = parts.next()?.parse().ok()?;
    let m: u8 = parts.next()?.parse().ok()?;
    Time::new(h, m)
}

fn format_hm_time(t: Time) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

pub fn parse_hex_color(raw: &str) -> Option<Color> {
    let s = raw.trim().trim_start_matches('#');
    if !s.is_ascii() {
        return None;
    }
    match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
            let hex = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            Some(Color::hex(hex))
        }
        6 => {
            let hex = u32::from_str_radix(s, 16).ok()?;
            Some(Color::hex(hex))
        }
        8 => {
            let rgb = u32::from_str_radix(&s[0..6], 16).ok()?;
            let a = u8::from_str_radix(&s[6..8], 16).ok()? as f32 / 255.0;
            Some(Color::hex(rgb).alpha(a))
        }
        _ => None,
    }
}

fn format_hex_color(c: Color, include_alpha: bool) -> String {
    let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    if include_alpha {
        let a = (c.a.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

fn decode_data_url_bitmap(src: &str) -> Option<Bitmap> {
    use base64::Engine as _;
    const MAX_DATA_URL_BYTES: usize = 4 * 1024 * 1024;
    let rest = src.trim().strip_prefix("data:")?;
    let (_meta, b64) = rest.split_once(";base64,")?;
    if b64.len() > MAX_DATA_URL_BYTES * 2 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    if bytes.len() > MAX_DATA_URL_BYTES {
        return None;
    }
    if let Ok(bmp) = Bitmap::from_png(&bytes) {
        return Some(bmp);
    }
    let img = image::load_from_memory(&bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Bitmap::from_rgba(w, h, rgba.into_raw())
}

/// Maps semantic icon names from plugin UI specs to native `cpui::IconName` without allocating.
fn resolve_plugin_icon(name: &str) -> Option<IconName> {
    let trimmed = name.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 || !trimmed.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 32];
    for (dst, &src) in buf.iter_mut().zip(bytes.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..bytes.len()]).ok()?;
    match lower {
        "search" => Some(IconName::Search),
        "refresh" | "reload" => Some(IconName::Refresh),
        "play" | "run" | "start" => Some(IconName::Play),
        "pause" => Some(IconName::Pause),
        "stop" | "close" | "x" => Some(IconName::Close),
        "trash" | "delete" | "remove" => Some(IconName::Trash),
        "copy" => Some(IconName::Copy),
        "clipboard" => Some(IconName::Clipboard),
        "send" | "replay" => Some(IconName::Send),
        "shield" | "security" => Some(IconName::Shield),
        "shield-check" | "verified" => Some(IconName::ShieldCheck),
        "globe" | "web" | "site" | "http" => Some(IconName::Globe),
        "terminal" | "shell" => Some(IconName::Terminal),
        "plus" | "add" => Some(IconName::Plus),
        "minus" => Some(IconName::Minus),
        "filter" => Some(IconName::Filter),
        "code" => Some(IconName::Code),
        "file-code" => Some(IconName::FileCode),
        "eye" | "view" => Some(IconName::Eye),
        "eye-off" | "hide" => Some(IconName::EyeOff),
        "external" | "external-link" | "downstream" => Some(IconName::ExternalLink),
        "link" => Some(IconName::Link),
        "check" | "ok" | "success" => Some(IconName::Check),
        "warning" | "warn" => Some(IconName::Warning),
        "info" => Some(IconName::Info),
        "alert" | "danger" | "bug" | "error" => Some(IconName::Alert),
        "sparkle" | "ai" => Some(IconName::Sparkle),
        "plug" | "plugin" => Some(IconName::Plug),
        "database" | "db" => Some(IconName::Database),
        "folder" => Some(IconName::Folder),
        "folder-open" => Some(IconName::FolderOpen),
        "file" => Some(IconName::File),
        "file-text" => Some(IconName::FileText),
        "file-json" => Some(IconName::FileJson),
        "history" => Some(IconName::History),
        "settings" | "gear" => Some(IconName::Settings),
        "edit" | "pencil" => Some(IconName::Edit),
        "save" => Some(IconName::Save),
        "pin" => Some(IconName::Pin),
        "pin-off" => Some(IconName::PinOff),
        "zap" | "bolt" | "proxy" => Some(IconName::Zap),
        "table" => Some(IconName::Table),
        "compare" | "diff" => Some(IconName::Compare),
        "upload" => Some(IconName::Upload),
        "more" => Some(IconName::More),
        "bell" => Some(IconName::Bell),
        "message" | "chat" => Some(IconName::MessageSquare),
        "lock" => Some(IconName::FileLock),
        "arrow-up" => Some(IconName::ArrowUp),
        "arrow-down" => Some(IconName::ArrowDown),
        "arrow-left" => Some(IconName::ArrowLeft),
        "arrow-right" => Some(IconName::ArrowRight),
        "chevron-right" => Some(IconName::ChevronRight),
        "chevron-down" => Some(IconName::ChevronDown),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct PageRenderCtx<'a> {
    plugin_id: &'a str,
    other_plugin_actions: &'a [ResolvedPluginMenuAction],
    tasks: &'a [PluginTaskSummary],
    downstreams: &'a DownstreamMenuSnapshot,
}

/// Non-zero SplitMix64 path mixer ensuring unnamed `Split`, `HttpView`, and `Table` nodes
/// never collide across nesting depths, sibling positions, or container kinds.
pub(crate) fn mix_node_hash(seed: u64, tag: u64, index: usize) -> u64 {
    let mut x = seed
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ tag.wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ (index as u64).wrapping_add(1);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    let out = x ^ (x >> 31);
    if out == 0 { 1 } else { out }
}

/// O(1) strided content fingerprint for strings of any size (hashes full content when <= 512B,
/// or head + 32 evenly spaced interior slices + tail + length for larger strings).
fn fast_str_sample_hash(s: &str) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut h = FNV_OFFSET ^ (len as u64);
    h = h.wrapping_mul(FNV_PRIME);
    if len <= 512 {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
        return h;
    }
    for &b in &bytes[..128] {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    let mid_start = 128;
    let mid_end = len - 128;
    let span = mid_end - mid_start;
    if span > 0 {
        const SAMPLES: usize = 32;
        for i in 0..SAMPLES {
            let pos = mid_start + (i * span) / SAMPLES;
            let end = (pos + 8).min(mid_end);
            for &b in &bytes[pos..end] {
                h ^= u64::from(b);
                h = h.wrapping_mul(FNV_PRIME);
            }
        }
    }
    for &b in &bytes[len - 128..] {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

#[derive(Debug, Default)]
struct CachedHighlightedCode {
    key: Option<(u64, usize, u64, SyntaxLang)>,
    line_spans: Arc<Vec<Vec<HighlightSpan>>>,
}

#[derive(Debug, Default)]
struct CachedHttpPretty {
    key: (usize, u64),
    pretty: Option<Arc<String>>,
}

#[derive(Debug, Default)]
struct CachedHttpViewSynth {
    raw_key: Option<(u64, usize, usize, Option<u16>)>,
    synthesized_raw: Option<Arc<String>>,
    headers_key: Option<(u64, usize, usize)>,
    parsed_headers: Arc<Vec<(String, String)>>,
}

fn format_hex_prefixed<'a>(prefix: &[u8], hash: u64, buf: &'a mut [u8; 32]) -> &'a str {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let p_len = prefix.len().min(16);
    buf[..p_len].copy_from_slice(&prefix[..p_len]);
    for i in 0..16 {
        let shift = (15 - i) * 4;
        buf[p_len + i] = HEX[((hash >> shift) & 0xf) as usize];
    }
    std::str::from_utf8(&buf[..p_len + 16]).unwrap_or("")
}

fn has_non_null_json_headers(map: &HashMap<String, serde_json::Value>) -> bool {
    map.values().any(|v| match v {
        serde_json::Value::Null => false,
        serde_json::Value::Array(arr) => arr.iter().any(|x| !x.is_null()),
        _ => true,
    })
}

#[derive(Clone, Default)]
struct CachedBitmap {
    key: Option<(usize, u64)>,
    bitmap: Option<Bitmap>,
}

type TableOrderCacheKey = (u64, usize, Option<(String, bool)>);

#[derive(Debug, Default)]
struct CachedTableOrder {
    key: Option<TableOrderCacheKey>,
    /// `(orig_idx, dup_occ)` in display order.
    entries: Arc<Vec<(usize, usize)>>,
    max_row_actions: usize,
    has_rich_cells: bool,
}

fn format_usize_stack(mut n: usize, buf: &mut [u8; 20]) -> &str {
    let mut pos = buf.len();
    if n == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("")
}

#[derive(Debug, Default)]
struct CachedLineDiff {
    key: Option<(u64, u64, usize, u64, usize)>,
    lines: Arc<Vec<(DiffKind, String)>>,
    added: usize,
    removed: usize,
}

#[derive(Debug, Default)]
struct CachedPluginLogs {
    key: Option<(u64, String)>,
    logs: Arc<Vec<floatsuite_plugin::PluginLogEntry>>,
}

#[derive(Debug, Default)]
struct CachedPluginTasks {
    key: Option<(u64, String)>,
    tasks: Arc<Vec<PluginTaskSummary>>,
}

#[derive(Debug, Default)]
struct CachedCrossPluginActions {
    key: Option<u64>,
    actions: Arc<Vec<ResolvedPluginMenuAction>>,
}

fn mark_page_overlay_open(page_state: &mut PluginPageState) {
    page_state.popup_guard.overlay_open_this_frame = true;
}

fn arm_native_popup_guard(page_state: &mut PluginPageState) {
    page_state.popup_guard.overlay_open_this_frame = true;
    page_state.popup_guard.native_popup_armed = true;
}

enum PluginPageAction {
    ToggleEnabled(String),
    EnableGlobalBundle(std::path::PathBuf),
    DisableGlobalBundle(String),
    TrustWorkspace,
    Refresh(String),
    ClearState(String),
    ClearLogs(String),
    OpenSource,
    FixWithAi(String),
    DispatchEvent {
        plugin_id: String,
        event_id: String,
        payload: serde_json::Value,
    },
    CancelTask {
        plugin_id: String,
        task_id: String,
    },
    ClearFinishedTasks(String),
    CopyText(String),
    OpenLink(String),
    SavePlugin {
        file_name: String,
        source: String,
    },
    SendContextToRepeater(PluginUiItemContext),
    ForwardContextToDownstream(PluginUiItemContext, Option<String>),
    SendContextToAi(PluginUiItemContext),
    SendContextToTerminal(PluginUiItemContext),
    FilterHistoryByContext(PluginUiItemContext),
    CopyContextCurl(PluginUiItemContext),
    InvokeOtherPluginAction {
        target: ActionTarget,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        context: PluginUiItemContext,
    },
}

fn tone_to_cpui(tone: PluginUiTone) -> Tone {
    match tone {
        PluginUiTone::Default | PluginUiTone::Neutral => Tone::Neutral,
        PluginUiTone::Accent | PluginUiTone::Info => Tone::Accent,
        PluginUiTone::Success => Tone::Success,
        PluginUiTone::Warning => Tone::Warning,
        PluginUiTone::Danger => Tone::Danger,
    }
}

fn tone_color(tone: PluginUiTone, ui: &Ui<'_>) -> Color {
    let t = ui.theme();
    match tone {
        PluginUiTone::Default => t.foreground,
        PluginUiTone::Neutral => t.muted_foreground,
        PluginUiTone::Accent | PluginUiTone::Info => t.accent,
        PluginUiTone::Success => t.success,
        PluginUiTone::Warning => t.warning,
        PluginUiTone::Danger => t.danger,
    }
}

fn syntax_lang_from_str(lang: Option<&str>) -> SyntaxLang {
    match lang
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "js" | "javascript" | "ts" | "typescript" | "plugin" => SyntaxLang::JavaScript,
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

/// Renders a `.plugin/` bundle tab (`TabKind::Plugin`) directly in pure Render mode.
pub fn show_plugin_bundle_tab(
    app: &mut FloatSuiteApp,
    plugin_tab_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();

    let (bundle_dir, entry_path) = match app.plugin_tabs.get(&plugin_tab_id) {
        Some(pt) => (pt.bundle_dir.clone(), pt.entry_path.clone()),
        None => return,
    };

    app.ensure_active_plugin_page_fresh();

    let is_global_bundle = bundle_dir.parent() == Some(app.global_dir.plugins_dir().as_path());
    let has_workspace = app.workspace.is_some();
    let workspace_trusted = app.workspace_trusted;
    let global_linked_ws_bundle = if is_global_bundle
        && app.is_global_plugin_enabled_in_workspace(&bundle_dir)
    {
        app.workspace.as_ref().and_then(|ws| {
            bundle_dir
                .file_name()
                .map(|name| ws.plugins_dir().join(name))
        })
    } else {
        None
    };
    let plugin_info = app
        .plugin_info_for_path(&bundle_dir)
        .or_else(|| {
            global_linked_ws_bundle
                .as_deref()
                .and_then(|p| app.plugin_info_for_path(p))
        })
        .cloned();
    let plugin_id = plugin_info.as_ref().map(|p| p.manifest.id.clone());

    // `ensure_active_plugin_page_fresh()` only checks the tab's raw `bundle_dir`, which for a
    // symlinked global plugin tab (`~/.floatsuite/plugins/<name>.plugin`) misses the loaded
    // workspace symlink entry. Trigger the same non-blocking freshness check here so global
    // symlinked plugin tabs never hang on the initial spinner and stay synced with state updates.
    if global_linked_ws_bundle.is_some()
        && let Some(p) = plugin_info.as_ref()
        && p.has_render_hook
        && matches!(p.status, PluginStatus::Loaded)
    {
        let reload_gen = app.plugins.last_reload_id;
        let live_rev = app
            .backend
            .plugin_manager()
            .plugin_state_revision(&p.manifest.id);
        let needs_render = match app.plugin_pages.get(&p.manifest.id) {
            None => true,
            Some(st) => {
                !st.loading
                    && (st.page.is_none() && st.error.is_none()
                        || st.pending_first_render
                        || st.rendered_reload_gen != reload_gen
                        || st.rendered_state_rev != live_rev
                        || st.rendered_state_rev != st.latest_state_rev)
            }
        };
        if needs_render {
            app.request_plugin_page_render(&p.manifest.id);
        }
    }

    let mut page_action: Option<PluginPageAction> = None;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc plugin header strip (status + enable switch + refresh + clear state)
        let header_w = ui.available_width();
        let show_secondary_meta = header_w >= 500.0;
        let show_status_badge = header_w >= 360.0;
        let compact_unlink = header_w < 440.0;
        let compact_source = header_w < 400.0;
        ui.row()
            .w_fill()
            .min_w(0)
            .h(34)
            .px(12)
            .gap(8)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                let icon_color = match plugin_info.as_ref() {
                    Some(p) if matches!(p.status, PluginStatus::Error(_)) => t.danger,
                    Some(p) if p.enabled => t.accent,
                    _ => t.muted_foreground,
                };
                let header_name = plugin_info
                    .as_ref()
                    .map(|p| p.manifest.name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(title);
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Plug).size(14).text_color(icon_color);
                        ui.text(format_args!("{header_name}"))
                            .text_size(12.5)
                            .truncate();

                        if let Some(p) = plugin_info.as_ref() {
                            if matches!(p.status, PluginStatus::Error(_)) {
                                ui.badge("加载失败").danger();
                            } else if show_status_badge {
                                if p.enabled {
                                    ui.badge("已启用").tone(Tone::Success);
                                } else {
                                    ui.badge("代理已暂停").tone(Tone::Neutral);
                                }
                            }
                            if show_secondary_meta
                                && p.origin == PluginOrigin::Global
                                && p.is_symlink
                            {
                                ui.badge("全局软链").tone(Tone::Neutral);
                            }
                            if show_secondary_meta && p.hits > 0 {
                                ui.text(format_args!("{} 次命中", p.hits))
                                    .text_size(11.0)
                                    .tabular_nums(true)
                                    .muted();
                            }
                        } else if has_workspace && !workspace_trusted {
                            ui.badge("受限模式").tone(Tone::Warning);
                        } else if is_global_bundle && show_secondary_meta {
                            ui.badge("全局插件库 · 未启用").tone(Tone::Neutral);
                        }
                    });

                if let Some(p) = plugin_info.as_ref() {
                    let is_linked_global = p.origin == PluginOrigin::Global && p.is_symlink;
                    ui.row().gap(4).items_center().children(|ui| {
                        let mut enabled_val = p.enabled;
                        if ui
                            .switch(&mut enabled_val, "")
                            .aria_label(format_args!("插件页启停开关 {}", p.manifest.id))
                            .changed()
                        {
                            page_action =
                                Some(PluginPageAction::ToggleEnabled(p.manifest.id.clone()));
                        }
                        if is_linked_global
                            && let Some(bname) = p
                                .bundle_dir
                                .as_deref()
                                .and_then(|d| d.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                        {
                            let unlink_clicked = if compact_unlink {
                                let mut clicked = false;
                                with_chrome_icons(ui, |ui| {
                                    clicked = ui
                                        .button("取消启用")
                                        .icon(IconName::Trash)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("取消启用")
                                        .tooltip("取消启用（仅移除工作区软链接，保留全局源插件）")
                                        .clicked();
                                });
                                clicked
                            } else {
                                ui.button("取消启用")
                                    .small()
                                    .ghost()
                                    .tooltip("仅移除工作区软链接，保留全局源插件")
                                    .clicked()
                            };
                            if unlink_clicked {
                                page_action = Some(PluginPageAction::DisableGlobalBundle(bname));
                            }
                        }
                        if p.has_render_hook {
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button("刷新")
                                    .icon(IconName::Refresh)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("刷新插件页面")
                                    .tooltip("重新执行 render(ctx)")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::Refresh(p.manifest.id.clone()));
                                }
                                if ui
                                    .button("清空状态")
                                    .icon(IconName::Trash)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("清空插件状态")
                                    .tooltip("清空该插件在 .floatsuite/data/ 中的数据与页面状态")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::ClearState(p.manifest.id.clone()));
                                }
                            });
                        }
                        with_chrome_icons(ui, |ui| {
                            let mut src_btn = ui
                                .button("源码")
                                .icon(IconName::FileCode)
                                .small()
                                .ghost()
                                .aria_label("编辑插件源码")
                                .tooltip("打开插件源码进行查看或编辑");
                            if compact_source {
                                src_btn = src_btn.icon_only();
                            }
                            if src_btn.clicked() {
                                page_action = Some(PluginPageAction::OpenSource);
                            }
                        });
                    });
                }
            });

        ui.separator();

        match plugin_info.as_ref() {
            None => {
                ui.column().fill().center().p(24).gap(12).children(|ui| {
                    if has_workspace && !workspace_trusted {
                        show_quiet_empty(
                            ui,
                            IconName::Shield,
                            "当前工作区尚未信任，为保障安全暂未执行此插件。可先查看源码，确认安全后再信任工作区。",
                        );
                        ui.row().gap(8).children(|ui| {
                            if ui
                                .button("打开源码查看")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::OpenSource);
                            }
                            if ui
                                .button("信任此工作区并运行")
                                .icon(IconName::Shield)
                                .small()
                                .primary()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::TrustWorkspace);
                            }
                        });
                    } else if is_global_bundle {
                        show_quiet_empty(
                            ui,
                            IconName::Globe,
                            "全局插件默认不自动继承。在当前工作区启用后，会在 .floatsuite/plugins/ 中创建软链接并激活。",
                        );
                        ui.row().gap(8).children(|ui| {
                            if has_workspace
                                && ui
                                    .button("在当前工作区启用")
                                    .icon(IconName::Link)
                                    .small()
                                    .primary()
                                    .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::EnableGlobalBundle(bundle_dir.clone()));
                            }
                            if ui
                                .button("打开源码查看")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::OpenSource);
                            }
                        });
                    } else {
                        show_quiet_empty(
                            ui,
                            IconName::Plug,
                            "仅已信任工作区的 .floatsuite/plugins/ 中的 .plugin/ 目录包会被自动加载运行",
                        );
                        if ui
                            .button("打开源码查看")
                            .icon(IconName::FileCode)
                            .small()
                            .outline()
                            .clicked()
                        {
                            page_action = Some(PluginPageAction::OpenSource);
                        }
                    }
                });
            }
            Some(info) => match &info.status {
                PluginStatus::Error(err) => {
                    ui.column().fill().center().p(24).gap(12).children(|ui| {
                        ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                            ui.alert(format_args!("{err}"))
                                .title("插件加载或编译失败")
                                .danger();
                            ui.row().gap(8).children(|ui| {
                                if ui
                                    .button("打开源码修复")
                                    .icon(IconName::FileCode)
                                    .small()
                                    .outline()
                                    .aria_label("打开源码修复插件")
                                    .clicked()
                                {
                                    page_action = Some(PluginPageAction::OpenSource);
                                }
                                if ui
                                    .button("交给 AI 修复")
                                    .icon(IconName::MessageSquare)
                                    .primary()
                                    .small()
                                    .aria_label("交给 AI 修复插件")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::FixWithAi(err.clone()));
                                }
                            });
                        });
                    });
                }
                PluginStatus::Loaded => {
                    if !info.has_render_hook {
                        let mgr = app.backend.plugin_manager();
                        let logs_rev = mgr.logs_rev();
                        let pid_ref = info.manifest.id.as_str();
                        let logs = ui.local_mut(
                            ("ppage_overview_logs", plugin_tab_id),
                            CachedPluginLogs::default,
                            |cache| {
                                let hit = cache
                                    .key
                                    .as_ref()
                                    .is_some_and(|(r, id)| *r == logs_rev && id == pid_ref);
                                if !hit {
                                    cache.logs = Arc::new(mgr.logs_for_plugin(pid_ref));
                                    cache.key = Some((logs_rev, pid_ref.to_owned()));
                                }
                                Arc::clone(&cache.logs)
                            },
                        );
                        show_default_plugin_overview(info, &logs, ui, &mut page_action);
                    } else if let Some(pid) = plugin_id.as_deref() {
                        let mgr = app.backend.plugin_manager();
                        let reg_rev = mgr.registry_rev();
                        let other_plugin_actions = ui.local_mut(
                            ("ppage_other_actions", plugin_tab_id),
                            CachedCrossPluginActions::default,
                            |cache| {
                                if cache.key != Some(reg_rev) {
                                    let mut merged: Vec<ResolvedPluginMenuAction> = Vec::new();
                                    for tgt in [
                                        ActionTarget::History,
                                        ActionTarget::HistoryRequest,
                                        ActionTarget::HistoryResponse,
                                    ] {
                                        let acts = mgr.actions_for_target_arc(tgt);
                                        for act in acts.iter() {
                                            if !merged.iter().any(|e| {
                                                e.plugin_id == act.plugin_id
                                                    && e.action_id == act.action_id
                                            }) {
                                                merged.push(act.clone());
                                            }
                                        }
                                    }
                                    cache.actions = Arc::new(merged);
                                    cache.key = Some(reg_rev);
                                }
                                Arc::clone(&cache.actions)
                            },
                        );
                        let page_error = app
                            .plugin_pages
                            .get(pid)
                            .and_then(|st| st.error.clone());
                        let has_page = app
                            .plugin_pages
                            .get(pid)
                            .is_some_and(|st| st.page.is_some());
                        if let Some(err) = page_error {
                            ui.column().fill().center().p(24).gap(12).children(|ui| {
                                ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                                    ui.alert(format_args!("{err}"))
                                        .title("插件页面渲染失败")
                                        .danger();
                                    ui.row().gap(8).children(|ui| {
                                        if ui
                                            .button("重试渲染")
                                            .icon(IconName::Refresh)
                                            .small()
                                            .outline()
                                            .clicked()
                                        {
                                            page_action = Some(PluginPageAction::Refresh(
                                                pid.to_owned(),
                                            ));
                                        }
                                        if ui
                                            .button("打开源码修复")
                                            .icon(IconName::FileCode)
                                            .small()
                                            .outline()
                                            .aria_label("打开源码修复插件")
                                            .clicked()
                                        {
                                            page_action = Some(PluginPageAction::OpenSource);
                                        }
                                        if ui
                                            .button("交给 AI 修复")
                                            .icon(IconName::MessageSquare)
                                            .small()
                                            .primary()
                                            .aria_label("交给 AI 修复插件")
                                            .clicked()
                                        {
                                            page_action =
                                                Some(PluginPageAction::FixWithAi(err.clone()));
                                        }
                                    });
                                });
                            });
                        } else if has_page {
                            // Move `page` out temporarily to avoid deep-cloning the entire
                            // `PluginUiPage` tree on every `App::ui` convergence pass.
                            let tasks_rev = mgr.tasks_rev();
                            let plugin_tasks = ui.local_mut(
                                ("ppage_tasks", plugin_tab_id),
                                CachedPluginTasks::default,
                                |cache| {
                                    let hit = cache
                                        .key
                                        .as_ref()
                                        .is_some_and(|(r, id)| *r == tasks_rev && id == pid);
                                    if !hit {
                                        cache.tasks = Arc::new(mgr.tasks_for_plugin(pid));
                                        cache.key = Some((tasks_rev, pid.to_owned()));
                                    }
                                    Arc::clone(&cache.tasks)
                                },
                            );
                            let downstream_menu = app.proxy.downstream_menu_snapshot();
                            let page_state = app.plugin_pages.entry(pid.to_owned()).or_default();
                            if let Some(page) = page_state.page.take() {
                                let rctx = PageRenderCtx {
                                    plugin_id: pid,
                                    other_plugin_actions: &other_plugin_actions,
                                    tasks: &plugin_tasks,
                                    downstreams: &downstream_menu,
                                };
                                show_declarative_page(
                                    rctx,
                                    &info.manifest.name,
                                    &page,
                                    page_state,
                                    ui,
                                    &mut page_action,
                                );
                                page_state.page = Some(page);
                            }
                        } else {
                            ui.column().fill().center().gap(8).children(|ui| {
                                ui.spinner();
                                ui.text("正在渲染插件页面…").text_sm().muted();
                            });
                        }
                    }
                }
            },
        }
    });

    if let Some(act) = page_action {
        match act {
            PluginPageAction::ToggleEnabled(pid) => {
                app.toggle_plugin_enabled(&pid);
                if app
                    .plugins
                    .list
                    .iter()
                    .any(|p| p.manifest.id == pid && p.has_render_hook)
                {
                    app.request_plugin_page_render(&pid);
                }
            }
            PluginPageAction::EnableGlobalBundle(dir) => {
                match app.enable_global_plugin_in_workspace(&dir) {
                    Ok(linked) => app.open_plugin_bundle_tab(linked),
                    Err(err) => app.status_message = Some(err),
                }
            }
            PluginPageAction::DisableGlobalBundle(bname) => {
                if let Err(err) = app.disable_global_plugin_in_workspace(&bname) {
                    app.status_message = Some(err);
                }
            }
            PluginPageAction::TrustWorkspace => app.trust_current_workspace(),
            PluginPageAction::Refresh(pid) => app.request_plugin_page_render(&pid),
            PluginPageAction::ClearState(pid) => {
                if let Some(entry) = app.plugin_pages.get_mut(&pid) {
                    entry.values.clear();
                    entry.selected_rows.clear();
                    entry.selected_rows_multi.clear();
                    entry.table_sorts.clear();
                    entry.tree_expanded.clear();
                    entry.collapse_open.clear();
                    entry.overlays.clear();
                }
                app.clear_plugin_page_state(&pid);
            }
            PluginPageAction::ClearLogs(pid) => {
                app.backend.clear_plugin_logs(&pid);
                app.refresh_selected_plugin_logs();
            }
            PluginPageAction::OpenSource => {
                app.open_file_tab(entry_path);
            }
            PluginPageAction::FixWithAi(err) => {
                app.ask_ai_to_fix_plugin(&entry_path, &err);
            }
            PluginPageAction::DispatchEvent {
                plugin_id,
                event_id,
                payload,
            } => {
                app.dispatch_plugin_page_event(&plugin_id, &event_id, payload);
            }
            PluginPageAction::CancelTask { plugin_id, task_id } => {
                app.backend.plugin_manager().cancel_task(&plugin_id, &task_id);
                app.request_plugin_page_render(&plugin_id);
            }
            PluginPageAction::ClearFinishedTasks(pid) => {
                app.backend.plugin_manager().clear_finished_tasks(&pid);
                app.request_plugin_page_render(&pid);
            }
            PluginPageAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            PluginPageAction::OpenLink(href) => {
                app.open_markdown_link(&entry_path, &href);
            }
            PluginPageAction::SavePlugin { file_name, source } => {
                app.save_ai_plugin_code(&file_name, &source);
            }
            PluginPageAction::SendContextToRepeater(ctx) => {
                app.open_plugin_context_in_repeater(ctx);
            }
            PluginPageAction::ForwardContextToDownstream(ctx, ds) => {
                app.forward_plugin_context_to_downstream(ctx, ds.as_deref());
            }
            PluginPageAction::SendContextToAi(ctx) => {
                app.send_plugin_context_to_ai(ctx);
            }
            PluginPageAction::SendContextToTerminal(ctx) => {
                app.send_plugin_context_to_terminal(ctx);
            }
            PluginPageAction::FilterHistoryByContext(ctx) => {
                app.filter_history_by_plugin_context(ctx);
            }
            PluginPageAction::CopyContextCurl(ctx) => {
                if let Some(req) = ctx.request.as_ref() {
                    let curl = build_curl_from_request_ref(req);
                    app.clipboard.write_text(ui, &curl);
                    app.status_message = Some("已复制为 cURL 命令".to_owned());
                }
            }
            PluginPageAction::InvokeOtherPluginAction {
                target,
                plugin_id,
                plugin_name,
                action_id,
                action_title,
                context,
            } => {
                app.trigger_plugin_page_cross_action(
                    target,
                    plugin_id,
                    plugin_name,
                    action_id,
                    action_title,
                    context,
                );
            }
        }
    }
}

/// Built-in Winc overview page rendered automatically for hook-only plugins that do not export `render()`.
fn show_default_plugin_overview(
    info: &PluginInfo,
    logs: &[floatsuite_plugin::PluginLogEntry],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let avg_us = info.total_us.checked_div(info.hits).unwrap_or(0);
    let origin_label = match info.origin {
        PluginOrigin::Workspace => "工作区插件",
        PluginOrigin::Global => "全局插件",
    };
    let scope_text = if info.manifest.scopes.is_empty() {
        "未配置代理拦截域名（仅右键动作）".to_owned()
    } else {
        info.manifest.scopes.join(", ")
    };

    ui.scroll()
        .fill()
        .min_w(0)
        .px(24)
        .py(20)
        .scrollbar_gutter()
        .children(|ui| {
            ui.column().w_fill().min_w(0).max_w(980).gap(16).children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(format_args!("{}", info.manifest.name))
                        .text_size(16.0);
                    if !info.manifest.version.is_empty() {
                        ui.badge(format_args!("v{}", info.manifest.version));
                    }
                    ui.badge(origin_label).tone(Tone::Neutral);
                });
                if !info.manifest.description.is_empty() {
                    ui.text(format_args!("{}", info.manifest.description))
                        .text_size(12.5)
                        .muted();
                }
            });

            // 3 metric cards
            ui.grid_cols(3)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(10)
                .children(|ui| {
                show_stat_card(ui, "累计命中", info.hits, None, PluginUiTone::Accent);
                show_stat_card(
                    ui,
                    "平均耗时",
                    format_args!("{avg_us} µs"),
                    None,
                    PluginUiTone::Default,
                );
                show_stat_card(
                    ui,
                    "右键动作",
                    info.manifest.actions.len(),
                    None,
                    PluginUiTone::Default,
                );
            });

            // Metadata card
            ui.column()
                .w_fill()
                .min_w(0)
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.text("运行契约").text_size(13.0);
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(12)
                        .justify_between()
                        .children(|ui| {
                            ui.text("插件 ID").text_size(12.0).muted();
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .justify_end()
                                .children(|ui| {
                                    ui.text(format_args!("{}", info.manifest.id))
                                        .w_fill()
                                        .text_size(12.0)
                                        .mono()
                                        .text_align(cpui::Align::End)
                                        .truncate();
                                });
                        });
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(12)
                        .justify_between()
                        .children(|ui| {
                            ui.text("生效域名 (scopes)").text_size(12.0).muted();
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .justify_end()
                                .children(|ui| {
                                    ui.text(format_args!("{scope_text}"))
                                        .w_fill()
                                        .text_size(12.0)
                                        .mono()
                                        .text_align(cpui::Align::End)
                                        .truncate()
                                        .tooltip(scope_text.as_str());
                                });
                        });
                    let mut hooks = Vec::new();
                    if info.has_request_hook {
                        hooks.push("onRequest");
                    }
                    if info.has_response_hook {
                        hooks.push("onResponse");
                    }
                    if info.has_action_hook {
                        hooks.push("onAction");
                    }
                    if info.has_render_hook {
                        hooks.push("render");
                    }
                    if info.has_event_hook {
                        hooks.push("onEvent");
                    }
                    if info.has_search_hook {
                        hooks.push("onSearch");
                    }
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(12)
                        .justify_between()
                        .children(|ui| {
                            ui.text("已导出钩子").text_size(12.0).muted();
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .justify_end()
                                .children(|ui| {
                                    ui.text(if hooks.is_empty() {
                                        "无".to_owned()
                                    } else {
                                        hooks.join(" · ")
                                    })
                                    .w_fill()
                                    .text_size(12.0)
                                    .mono()
                                    .text_align(cpui::Align::End)
                                    .truncate();
                                });
                        });
                });

            // Live fs.log card
            ui.column()
                .w_fill()
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text(format_args!("运行日志 ({})", logs.len()))
                            .text_size(13.0);
                        ui.spacer();
                        if !logs.is_empty()
                            && ui
                                .button("清空日志")
                                .small()
                                .ghost()
                                .clicked()
                        {
                            *out_action =
                                Some(PluginPageAction::ClearLogs(info.manifest.id.clone()));
                        }
                    });
                    if logs.is_empty() {
                        ui.text("暂无日志输出，可在插件中调用 floatsuite.log.info(...) 记录运行信息")
                            .text_size(12.0)
                            .muted();
                    } else {
                        ui.column().w_fill().gap(4).children(|ui| {
                            for entry in logs.iter().rev().take(40) {
                                ui.key(("plog", entry.seq), |ui| {
                                    let color = match entry.level {
                                        PluginLogLevel::Info => t.muted_foreground,
                                        PluginLogLevel::Warn => t.warning,
                                        PluginLogLevel::Error => t.danger,
                                    };
                                    let lvl = match entry.level {
                                        PluginLogLevel::Info => "INFO",
                                        PluginLogLevel::Warn => "WARN",
                                        PluginLogLevel::Error => "ERR ",
                                    };
                                    ui.row().w_fill().gap(8).items_start().children(|ui| {
                                        ui.text(lvl).text_size(11.0).mono().text_color(color);
                                        ui.text(format_args!("{}", entry.message))
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                });

            ui.text("提示：在源码中导出 `export function render(ctx)` 与 `onEvent(eventId, payload, ctx)` 即可自定义此插件的交互式可视化页面。")
                .text_size(11.5)
                .muted();
        });
    });
}

fn show_stat_card(
    ui: &mut Ui<'_>,
    label: &str,
    value: impl std::fmt::Display,
    hint: Option<&str>,
    tone: PluginUiTone,
) {
    let t = ui.theme();
    let val_color = tone_color(tone, ui);
    ui.column()
        .w_fill()
        .h_fill()
        .min_w(0)
        .p(12)
        .gap(4)
        .rounded(9)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            ui.text(label).text_size(11.5).muted().truncate();
            ui.text(value)
                .text_size(18.0)
                .tabular_nums(true)
                .text_color(val_color)
                .truncate();
            if let Some(h) = hint {
                ui.text(h).text_size(11.0).muted().truncate();
            }
        });
}

fn is_scoped_drawer(node: &PluginUiNode) -> bool {
    matches!(
        node,
        PluginUiNode::Drawer { mask: false, .. }
            | PluginUiNode::Drawer {
                top_offset: Some(_),
                ..
            }
            | PluginUiNode::Drawer {
                below_tabs: true,
                ..
            }
            | PluginUiNode::Drawer { inset: Some(_), .. }
            | PluginUiNode::Drawer {
                attach: floatsuite_plugin::PluginUiDrawerAttach::Floating,
                ..
            }
    )
}

fn show_declarative_page(
    rctx: PageRenderCtx<'_>,
    host_plugin_name: &str,
    page: &PluginUiPage,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    page_state.tabs_bottom = None;
    let pointer_pressed_now = ui.input().pressed;
    page_state.popup_guard.overlay_open_this_frame = false;
    if !pointer_pressed_now {
        page_state.popup_guard.suppress_until_release = false;
    }
    let mut top_drawers: Vec<(u64, &PluginUiNode)> = Vec::new();
    let mut top_dialogs: Vec<(u64, &PluginUiNode)> = Vec::new();
    let (_, page_resp) = ui
        .column()
        .fill()
        .min_w(0)
        .min_h(0)
        .children_with_response(|ui| match page.layout {
            PluginUiPageLayout::Centered => {
                let pad = page.padding.unwrap_or(20.0).clamp(0.0, 48.0);
                ui.scroll()
                    .fill()
                    .min_w(0)
                    .px(pad.max(16.0))
                    .py(pad)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .max_w(980)
                            .gap(14)
                            .children(|ui| {
                                render_page_header(page, host_plugin_name, ui);
                                if page.body.is_empty() {
                                    show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                                } else {
                                    for (idx, node) in page.body.iter().enumerate() {
                                        let root_hash =
                                            mix_node_hash(NODE_HASH_ROOT_SEED, TAG_ROOT, idx);
                                        if matches!(node, PluginUiNode::Drawer { .. }) {
                                            top_drawers.push((root_hash, node));
                                            continue;
                                        }
                                        if matches!(node, PluginUiNode::Dialog { .. }) {
                                            top_dialogs.push((root_hash, node));
                                            continue;
                                        }
                                        ui.key(("pnode", rctx.plugin_id, idx), |ui| {
                                            render_node(
                                                rctx,
                                                root_hash,
                                                true,
                                                node,
                                                page_state,
                                                ui,
                                                out_action,
                                            );
                                        });
                                    }
                                }
                            });
                    });
            }
            PluginUiPageLayout::Full => {
                let pad = page.padding.unwrap_or(12.0).clamp(0.0, 48.0);
                ui.column()
                    .fill()
                    .min_w(0)
                    .min_h(0)
                    .p(pad)
                    .gap(10)
                    .children(|ui| {
                        render_page_header(page, host_plugin_name, ui);
                        if page.body.is_empty() {
                            ui.column().fill().center().children(|ui| {
                                show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                            });
                        } else {
                            for (idx, node) in page.body.iter().enumerate() {
                                let root_hash = mix_node_hash(NODE_HASH_ROOT_SEED, TAG_ROOT, idx);
                                if matches!(node, PluginUiNode::Drawer { .. }) {
                                    top_drawers.push((root_hash, node));
                                    continue;
                                }
                                if matches!(node, PluginUiNode::Dialog { .. }) {
                                    top_dialogs.push((root_hash, node));
                                    continue;
                                }
                                ui.key(("pnode_full", rctx.plugin_id, idx), |ui| {
                                    render_node(
                                        rctx,
                                        root_hash,
                                        false,
                                        node,
                                        page_state,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        }
                    });
            }
        });

    let page_rect = page_resp.rect();
    if page_rect.w > 1.0 && page_rect.h > 1.0 {
        page_state.last_page_rect = page_rect;
    }

    // If any top-level modal dialog is currently active, let the dialog own `Escape` so
    // an underlying drawer never steals the keypress.
    let cur_seq = page_state.page_render_seq;
    let has_open_top_dialog = top_dialogs.iter().any(|(_, node)| {
        if let PluginUiNode::Dialog { id, open: true, .. } = node {
            let track_key = format!("dialog:{id}");
            page_state
                .overlays
                .get(&track_key)
                .map(|tr| tr.host_open || tr.dismissed_at_seq != Some(cur_seq))
                .unwrap_or(true)
        } else {
            false
        }
    });

    for (root_hash, drawer_node) in top_drawers {
        ui.key(("pscoped_drw", rctx.plugin_id, root_hash), |ui| {
            let scoped = is_scoped_drawer(drawer_node);
            let target_rect = if scoped {
                page_rect
            } else {
                let (win_w, win_h) = ui.window_size();
                let eff_w = if win_w > 100.0 { win_w } else { page_rect.w.max(1280.0) };
                let eff_h = if win_h > 100.0 { win_h } else { page_rect.h.max(800.0) };
                cpui::Rect::new(0.0, 0.0, eff_w, eff_h)
            };
            render_scoped_drawer(
                rctx,
                root_hash,
                drawer_node,
                if scoped { Some(&page_resp) } else { None },
                target_rect,
                has_open_top_dialog,
                page_state,
                ui,
                out_action,
            );
        });
    }

    // Render top-level modal dialogs AFTER drawers so modal dialogs always paint above drawers.
    for (root_hash, dialog_node) in top_dialogs {
        ui.key(("ptop_dlg", rctx.plugin_id, root_hash), |ui| {
            render_node(rctx, root_hash, true, dialog_node, page_state, ui, out_action);
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_scoped_drawer(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    node: &PluginUiNode,
    page_anchor: Option<&cpui::Response>,
    page_rect: cpui::Rect,
    suppress_escape: bool,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let PluginUiNode::Drawer {
        id,
        title,
        subtitle,
        open,
        side,
        size,
        mask,
        top_offset,
        below_tabs,
        inset,
        attach,
        close_on_outside_click,
        close_event,
        body,
        footer,
    } = node
    else {
        return;
    };

    let plugin_id = rctx.plugin_id;
    let t = ui.theme();
    let is_dark = t.is_dark();
    let track_key = format!("drawer:{id}");
    let cur_seq = page_state.page_render_seq;
    let mut just_opened = false;
    let is_open = {
        let track = page_state
            .overlays
            .entry(track_key.clone())
            .or_insert_with(|| crate::state::PluginOverlayTrack {
                is_drawer: true,
                node_id: id.clone(),
                ..Default::default()
            });
        track.is_drawer = true;
        track.node_id.clone_from(id);
        track.close_event.clone_from(close_event);
        if *open {
            if !track.host_open && track.dismissed_at_seq != Some(cur_seq) {
                track.host_open = true;
                track.dismissed_at_seq = None;
                just_opened = true;
            }
            track.host_open
        } else {
            track.host_open = false;
            track.dismissed_at_seq = None;
            false
        }
    };

    if !is_open || page_rect.w <= 1.0 || page_rect.h <= 1.0 {
        return;
    }

    let tabs_bottom = page_state.tabs_bottom;
    let is_floating = *attach == floatsuite_plugin::PluginUiDrawerAttach::Floating;
    let default_edge_gap = if is_floating { 12.0 } else { 0.0 };

    let raw_top = inset
        .and_then(|i| i.top)
        .or(*top_offset)
        .unwrap_or_else(|| {
            if *below_tabs {
                tabs_bottom
                    .map(|bottom_y| (bottom_y - page_rect.y + 9.0).max(0.0))
                    .unwrap_or(44.0)
            } else {
                default_edge_gap
            }
        });
    let top_inset = raw_top.max(0.0).min((page_rect.h - 140.0).max(0.0));
    let bottom_inset = inset
        .and_then(|i| i.bottom)
        .unwrap_or(default_edge_gap)
        .max(0.0)
        .min((page_rect.h - top_inset - 120.0).max(0.0));
    let right_inset = inset
        .and_then(|i| i.right)
        .unwrap_or(default_edge_gap)
        .max(0.0)
        .min((page_rect.w - 220.0).max(0.0));
    let left_inset = inset
        .and_then(|i| i.left)
        .unwrap_or(default_edge_gap)
        .max(0.0)
        .min((page_rect.w - 220.0).max(0.0));

    let usable_h = (page_rect.h - top_inset - bottom_inset).max(120.0);
    let usable_w = (page_rect.w - left_inset - right_inset).max(1.0);
    let (dx, dy, dw, dh) = match side {
        PluginUiOverlaySide::Right => {
            let max_w = (page_rect.w - right_inset - left_inset.max(24.0))
                .max(220.0)
                .min(page_rect.w);
            let min_w = 220.0_f32.min(max_w);
            let w = size.unwrap_or(420.0).clamp(min_w, max_w);
            (
                (page_rect.x + page_rect.w - right_inset - w).max(page_rect.x),
                page_rect.y + top_inset,
                w,
                usable_h,
            )
        }
        PluginUiOverlaySide::Left => {
            let max_w = (page_rect.w - left_inset - right_inset.max(24.0))
                .max(220.0)
                .min(page_rect.w);
            let min_w = 220.0_f32.min(max_w);
            let w = size.unwrap_or(420.0).clamp(min_w, max_w);
            (
                (page_rect.x + left_inset).max(page_rect.x),
                page_rect.y + top_inset,
                w,
                usable_h,
            )
        }
        PluginUiOverlaySide::Bottom => {
            let h = size
                .unwrap_or(320.0)
                .clamp(160.0, (usable_h - 24.0).max(160.0));
            (
                (page_rect.x + left_inset).max(page_rect.x),
                page_rect.y + page_rect.h - bottom_inset - h,
                usable_w,
                h,
            )
        }
        PluginUiOverlaySide::Top => {
            let h = size
                .unwrap_or(280.0)
                .clamp(160.0, (usable_h - 24.0).max(160.0));
            (
                (page_rect.x + left_inset).max(page_rect.x),
                page_rect.y + top_inset,
                usable_w,
                h,
            )
        }
    };

    let mut scrim_clicked = false;
    if *mask {
        let scrim_h = (page_rect.h - top_inset).max(120.0);
        let scrim_place = cpui::Place::At(page_rect.x, page_rect.y + top_inset);
        let scrim_box = if let Some(anchor) = page_anchor {
            ui.overlay_for(anchor, scrim_place)
        } else {
            ui.overlay(scrim_place)
        };
        scrim_box
            .w(page_rect.w)
            .h(scrim_h)
            .bg(t.scrim)
            .children(|ui| {
                let hit = ui
                    .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                    .aria_role(cpui::accesskit::Role::Button)
                    .aria_label(format_args!("关闭抽屉遮罩 {id}"))
                    .paint(|_| {});
                if hit.clicked() {
                    scrim_clicked = true;
                }
            });
    }

    let mut close_clicked = false;
    let has_header = !title.trim().is_empty()
        || subtitle.as_deref().is_some_and(|s| !s.trim().is_empty());
    let detached_card = is_floating
        || match side {
            PluginUiOverlaySide::Right => right_inset > 0.0 || bottom_inset > 0.0,
            PluginUiOverlaySide::Left => left_inset > 0.0 || bottom_inset > 0.0,
            PluginUiOverlaySide::Bottom => bottom_inset > 0.0 || left_inset > 0.0 || right_inset > 0.0,
            PluginUiOverlaySide::Top => left_inset > 0.0 || right_inset > 0.0,
        };
    let panel_place = cpui::Place::At(dx, dy);
    let panel_box = if let Some(anchor) = page_anchor {
        ui.overlay_for(anchor, panel_place)
    } else {
        ui.overlay(panel_place)
    };
    let outer_overlay_before = page_state.popup_guard.overlay_open_this_frame;
    page_state.popup_guard.overlay_open_this_frame = false;
    let (_, panel_resp) = panel_box
        .w(dw)
        .h(dh)
        .p(14)
        .gap(10)
        .bg(t.background)
        .border(1.0, crate::views::card_border(is_dark))
        .overflow_hidden()
        .when(detached_card, |c| {
            c.rounded(10)
                .shadow(14.0, 3.0, crate::views::card_shadow(is_dark))
        })
        .when(!detached_card, |c| {
            c.shadow(10.0, 0.0, crate::views::card_shadow(is_dark))
        })
        .children_with_response(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .items_center()
                .justify_between()
                .gap(8)
                .children(|ui| {
                    ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                        if !title.trim().is_empty() {
                            ui.text(title.as_str()).text_size(14.5).font_semibold();
                        }
                        if let Some(sub) = subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
                            ui.text(sub).text_size(11.5).muted();
                        }
                    });
                    with_chrome_icons(ui, |ui| {
                        let aria = if title.trim().is_empty() {
                            format!("关闭抽屉 {id}")
                        } else {
                            format!("关闭抽屉 {title}")
                        };
                        if ui
                            .button("关闭")
                            .icon(IconName::Close)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label(aria.as_str())
                            .tooltip("关闭")
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    });
                });
            if has_header {
                ui.separator();
            }
            ui.scroll()
                .fill()
                .min_w(0)
                .min_h(0)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column().w_fill().min_w(0).gap(10).children(|ui| {
                        for (i, child) in body.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_DRAWER_BODY, i);
                            ui.key(("pndrw_b", id.as_str(), sub), |ui| {
                                render_node(rctx, sub, true, child, page_state, ui, out_action);
                            });
                        }
                    });
                });
            if !footer.is_empty() {
                ui.separator();
                let footer_nodes: &[PluginUiNode] = match footer.as_slice() {
                    [PluginUiNode::Row { children, .. }] => children.as_slice(),
                    other => other,
                };
                let has_spacer = footer_nodes
                    .iter()
                    .any(|n| matches!(n, PluginUiNode::Spacer));
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .when(!has_spacer, |r| r.justify_end())
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        for (i, child) in footer_nodes.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_DRAWER_FOOTER, i);
                            ui.key(("pndrw_f", id.as_str(), sub), |ui| {
                                render_node(rctx, sub, true, child, page_state, ui, out_action);
                            });
                        }
                    });
            }
        });

    let child_popup_active = page_state.popup_guard.overlay_open_this_frame
        || page_state.popup_guard.native_popup_armed;
    page_state.popup_guard.overlay_open_this_frame =
        outer_overlay_before || page_state.popup_guard.overlay_open_this_frame;

    let mut close_reason: Option<&'static str> = None;
    if close_clicked {
        close_reason = Some("dismiss");
    } else if scrim_clicked {
        close_reason = Some("outside");
    } else if !just_opened
        && !suppress_escape
        && !child_popup_active
        && ui.take_key(cpui::Key::Escape)
    {
        close_reason = Some("escape");
    } else if !*mask && *close_on_outside_click && !just_opened && ui.input().pressed {
        let rect = panel_resp.rect();
        if rect.w > 0.0
            && rect.h > 0.0
            && let Some((mx, my)) = ui.input().pointer
        {
            if !rect.contains(mx, my) {
                let g = &mut page_state.popup_guard;
                let blocked = out_action.is_some()
                    || if g.overlay_open_this_frame
                        || g.native_popup_armed
                        || g.suppress_until_release
                    {
                        g.native_popup_armed = false;
                        g.suppress_until_release = true;
                        true
                    } else {
                        false
                    };
                if !blocked {
                    close_reason = Some("outside");
                }
            } else if !page_state.popup_guard.overlay_open_this_frame {
                page_state.popup_guard.native_popup_armed = false;
            }
        }
    }

    if let Some(reason) = close_reason {
        page_state.popup_guard.native_popup_armed = false;
        if let Some(track) = page_state.overlays.get_mut(&track_key) {
            track.host_open = false;
            track.dismissed_at_seq = Some(cur_seq);
        }
        if let Some(ev) = close_event.as_deref().filter(|s| !s.trim().is_empty())
            && out_action.is_none()
        {
            *out_action = Some(PluginPageAction::DispatchEvent {
                plugin_id: plugin_id.to_owned(),
                event_id: ev.to_owned(),
                payload: serde_json::json!({
                    "id": id,
                    "open": false,
                    "reason": reason,
                }),
            });
        }
    }
}

fn render_page_header(page: &PluginUiPage, host_plugin_name: &str, ui: &mut Ui<'_>) {
    let host_trimmed = host_plugin_name.trim();
    let title = page
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        // Avoid duplicating the plugin name that the host chrome bar already displays above.
        .filter(|s| host_trimmed.is_empty() || !s.eq_ignore_ascii_case(host_trimmed));
    let subtitle = page
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if title.is_some() || subtitle.is_some() {
        ui.column().w_fill().gap(2).children(|ui| {
            if let Some(t) = title {
                ui.text(t).text_size(15.0);
            }
            if let Some(sub) = subtitle {
                ui.text(sub).text_size(12.0).muted();
            }
        });
        if title.is_some() {
            ui.separator();
        }
    }
}

fn render_custom_menu_items(
    plugin_id: &str,
    items: &[PluginUiMenuItem],
    depth: usize,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if depth > MAX_PLUGIN_UI_MENU_DEPTH {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        if item.separator_before && idx > 0 {
            ui.menu_separator();
        }
        if !item.children.is_empty() && depth < MAX_PLUGIN_UI_MENU_DEPTH {
            let mut sm = ui.submenu(item.label.as_str()).disabled(item.disabled);
            if let Some(ic) = item.icon.as_deref().and_then(resolve_plugin_icon) {
                sm = sm.icon(ic);
            }
            sm.children(|ui| {
                render_custom_menu_items(plugin_id, &item.children, depth + 1, ui, out_action);
            });
        } else {
            let mut mi = ui.menu_item(item.label.as_str());
            if let Some(ic) = item.icon.as_deref().and_then(resolve_plugin_icon) {
                mi = mi.icon(ic);
            }
            if item.danger {
                mi = mi.danger();
            }
            if item.disabled {
                mi = mi.disabled(true);
            }
            if mi.clicked() && !item.disabled {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: item.id.clone(),
                    payload: item.payload.clone(),
                });
            }
        }
    }
}

fn has_context_menu(
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
) -> bool {
    !custom_items.is_empty() || context.is_some_and(|c| !c.is_empty())
}

fn render_plugin_page_context_menu(
    rctx: PageRenderCtx<'_>,
    resp: &cpui::Response,
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if !has_context_menu(custom_items, context) {
        return;
    }
    ui.context_menu(resp).children(|ui| {
        render_plugin_page_context_menu_contents(
            rctx,
            custom_items,
            context,
            page_state,
            ui,
            out_action,
        );
    });
}

fn render_plugin_page_context_menu_contents(
    rctx: PageRenderCtx<'_>,
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    mark_page_overlay_open(page_state);
    let has_ctx = context.is_some_and(|c| !c.is_empty());
    if !custom_items.is_empty() {
        render_custom_menu_items(rctx.plugin_id, custom_items, 1, ui, out_action);
    }
    if has_ctx && let Some(ctx) = context {
            if !custom_items.is_empty() {
                ui.menu_separator();
            }
            if let Some(req) = ctx.request.as_ref() {
                if ui
                    .menu_item("保存为 Request")
                    .icon(IconName::Send)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToRepeater(ctx.clone()));
                }
                if let Some(ds) = show_downstream_forward_menu(ui, rctx.downstreams) {
                    *out_action =
                        Some(PluginPageAction::ForwardContextToDownstream(ctx.clone(), ds));
                }
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if ui
                    .menu_item("发送 cURL 到终端")
                    .icon(IconName::Terminal)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                if ui
                    .menu_item("在 History 中筛选")
                    .icon(IconName::History)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                ui.menu_separator();
                if ui.menu_item("复制为 cURL").icon(IconName::Copy).clicked() {
                    *out_action = Some(PluginPageAction::CopyContextCurl(ctx.clone()));
                }
                if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                    let url = ctx
                        .url
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| url_from_request_ref(req));
                    *out_action = Some(PluginPageAction::CopyText(url));
                }
                if let Some(inv) = show_plugin_menu_items(
                    ui,
                    ActionTarget::History,
                    rctx.other_plugin_actions,
                    false,
                    true,
                ) {
                    *out_action = Some(PluginPageAction::InvokeOtherPluginAction {
                        target: ActionTarget::History,
                        plugin_id: inv.plugin_id,
                        plugin_name: inv.plugin_name,
                        action_id: inv.action_id,
                        action_title: inv.action_title,
                        context: ctx.clone(),
                    });
                }
            } else {
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if (ctx.host.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("在 History 中筛选")
                        .icon(IconName::History)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                if (ctx.text.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("发送到终端")
                        .icon(IconName::Terminal)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                let copy_val = ctx
                    .text
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| ctx.url.clone().filter(|s| !s.trim().is_empty()))
                    .or_else(|| ctx.host.clone().filter(|s| !s.trim().is_empty()));
                if let Some(val) = copy_val
                    && ui.menu_item("复制内容").icon(IconName::Copy).clicked()
                {
                    *out_action = Some(PluginPageAction::CopyText(val));
                }
                if ctx.response.is_some()
                    && let Some(inv) = show_plugin_menu_items(
                        ui,
                        ActionTarget::History,
                        rctx.other_plugin_actions,
                        false,
                        true,
                    )
                {
                    *out_action = Some(PluginPageAction::InvokeOtherPluginAction {
                        target: ActionTarget::HistoryResponse,
                        plugin_id: inv.plugin_id,
                        plugin_name: inv.plugin_name,
                        action_id: inv.action_id,
                        action_title: inv.action_title,
                        context: ctx.clone(),
                    });
                }
            }
    }
}

fn build_control_event_payload(
    id: &str,
    value: serde_json::Value,
    state_key: Option<&str>,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_owned(), serde_json::Value::String(id.to_owned()));
    map.insert("value".to_owned(), value);
    if let Some(sk) = state_key.filter(|s| !s.trim().is_empty()) {
        map.insert(
            "__stateKey".to_owned(),
            serde_json::Value::String(sk.to_owned()),
        );
    }
    serde_json::Value::Object(map)
}

fn render_node(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    render_node_with_state_key(
        rctx,
        path_hash,
        in_centered_scroll,
        node,
        None,
        page_state,
        ui,
        out_action,
    );
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_with_state_key(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    match node {
        PluginUiNode::StateBound { state_key, node } => {
            render_node_with_state_key(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                Some(state_key.as_str()),
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Column { .. }
        | PluginUiNode::Row { .. }
        | PluginUiNode::Flow { .. }
        | PluginUiNode::Spacer
        | PluginUiNode::Grid { .. } => {
            render_node_layout_basic(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Card { .. }
        | PluginUiNode::Split { .. }
        | PluginUiNode::Tabs { .. }
        | PluginUiNode::Scroll { .. } => {
            render_node_layout_sections(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Container { .. } | PluginUiNode::Collapse { .. } => {
            render_node_container_or_collapse(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Divider
        | PluginUiNode::Heading { .. }
        | PluginUiNode::Text { .. }
        | PluginUiNode::Icon { .. }
        | PluginUiNode::Link { .. }
        | PluginUiNode::Badge { .. }
        | PluginUiNode::Tags { .. }
        | PluginUiNode::Progress { .. }
        | PluginUiNode::Stat { .. }
        | PluginUiNode::Alert { .. }
        | PluginUiNode::Code { .. }
        | PluginUiNode::HttpView { .. }
        | PluginUiNode::Markdown { .. }
        | PluginUiNode::Kv { .. } => {
            render_node_display(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Table { .. } => {
            render_node_table(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Empty { .. }
        | PluginUiNode::Button { .. }
        | PluginUiNode::Input { .. }
        | PluginUiNode::TaskList { .. }
        | PluginUiNode::Switch { .. }
        | PluginUiNode::Checkbox { .. }
        | PluginUiNode::Slider { .. }
        | PluginUiNode::RadioGroup { .. }
        | PluginUiNode::Select { .. }
        | PluginUiNode::Segmented { .. } => {
            render_node_controls_a(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Dialog { .. }
        | PluginUiNode::Diff { .. }
        | PluginUiNode::Tree { .. }
        | PluginUiNode::BarChart { .. }
        | PluginUiNode::Drawer { .. }
        | PluginUiNode::Dropdown { .. }
        | PluginUiNode::Popover { .. }
        | PluginUiNode::HoverCard { .. }
        | PluginUiNode::Accordion { .. }
        | PluginUiNode::Breadcrumb { .. }
        | PluginUiNode::Pagination { .. }
        | PluginUiNode::Steps { .. } => {
            render_node_overlays_nav(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::NumberInput { .. }
        | PluginUiNode::Combobox { .. }
        | PluginUiNode::ToggleGroup { .. }
        | PluginUiNode::RangeSlider { .. }
        | PluginUiNode::DatePicker { .. }
        | PluginUiNode::TimeInput { .. }
        | PluginUiNode::ColorPicker { .. }
        | PluginUiNode::Image { .. }
        | PluginUiNode::Spinner { .. }
        | PluginUiNode::Skeleton { .. }
        | PluginUiNode::Kbd { .. }
        | PluginUiNode::Avatar { .. }
        | PluginUiNode::Reorderable { .. } => {
            render_node_controls_b(
                rctx,
                path_hash,
                in_centered_scroll,
                node,
                bound_state_key,
                page_state,
                ui,
                out_action,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_layout_basic(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    _bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    match node {
        PluginUiNode::Column {
            gap,
            align,
            padding,
            fill,
            children,
        } => {
            let mut col = ui.column().w_fill().min_w(0).gap(gap.unwrap_or(10.0));
            if *fill {
                col = col.fill().min_h(0);
            }
            if let Some(p) = *padding {
                col = col.p(p.clamp(0.0, 48.0));
            }
            col = match align {
                PluginUiAlign::Start => col.items_start(),
                PluginUiAlign::Center => col.items_center(),
                PluginUiAlign::End => col.items_end(),
                PluginUiAlign::Stretch => col.items_stretch(),
            };
            col.children(|ui| {
                for (i, child) in children.iter().enumerate() {
                    let sub = mix_node_hash(path_hash, TAG_COL, i);
                    ui.key(("pcol", sub), |ui| {
                        render_node(rctx, sub, in_centered_scroll, child, page_state, ui, out_action);
                    });
                }
            });
        }
        PluginUiNode::Row {
            gap,
            justify,
            align,
            wrap,
            fill,
            children,
        } => {
            if *wrap {
                let mut fl = ui.flow().w_fill().min_w(0).gap(gap.unwrap_or(8.0));
                fl = match align {
                    None | Some(PluginUiAlign::Center) => fl.items_center(),
                    Some(PluginUiAlign::Start) => fl.items_start(),
                    Some(PluginUiAlign::End) => fl.items_end(),
                    Some(PluginUiAlign::Stretch) => fl.items_stretch(),
                };
                fl.children(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_ROW, i);
                            ui.key(("prow", sub), |ui| {
                                render_node(
                                    rctx,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    });
            } else {
                let mut row = ui.row().w_fill().min_w(0).gap(gap.unwrap_or(8.0));
                if *fill {
                    row = row.fill().min_h(0);
                }
                row = match align {
                    None | Some(PluginUiAlign::Center) => row.items_center(),
                    Some(PluginUiAlign::Start) => row.items_start(),
                    Some(PluginUiAlign::End) => row.items_end(),
                    Some(PluginUiAlign::Stretch) => row.items_stretch(),
                };
                row = match justify {
                    PluginUiJustify::Start => row,
                    PluginUiJustify::Between => row.justify_between(),
                    PluginUiJustify::End => row.justify_end(),
                };
                row.children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_ROW, i);
                        ui.key(("prow", sub), |ui| {
                            render_node(
                                rctx,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            }
        }
        PluginUiNode::Flow { gap, children } => {
            ui.flow()
                .w_fill()
                .min_w(0)
                .gap(gap.unwrap_or(6.0))
                .items_center()
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_FLOW, i);
                        ui.key(("pflow", sub), |ui| {
                            render_node(
                                rctx,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
        }
        PluginUiNode::Spacer => {
            ui.spacer();
        }
        PluginUiNode::Grid {
            cols,
            gap,
            children,
        } => {
            let n = (*cols).clamp(1, 6) as u32;
            ui.grid_cols(n)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_GRID, i);
                        ui.key(("pgrid", sub), |ui| {
                            // Enforce CSS `minmax(0, 1fr)` behavior so wide inputs/labels inside a
                            // grid cell shrink cleanly to their column instead of overflowing.
                            ui.column().w_fill().min_w(0).children(|ui| {
                                render_node(
                                    rctx,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    ui,
                                    out_action,
                                );
                            });
                        });
                    }
                });
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_layout_sections(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Card {
            title,
            subtitle,
            tone,
            selected,
            hoverable,
            event,
            payload,
            tooltip,
            children,
            context_menu,
            context,
        } => {
            let clickable = event.as_deref().is_some_and(|e| !e.trim().is_empty());
            let show_hover = clickable || *hoverable;
            let hovered = show_hover
                && ui.local(("pcard_hov", plugin_id, path_hash), || false);
            let bg = if *selected {
                t.accent.alpha(if is_dark { 0.14 } else { 0.08 })
            } else if hovered {
                t.muted
            } else if *tone != PluginUiTone::Default {
                tone_color(*tone, ui).alpha(if is_dark { 0.10 } else { 0.06 })
            } else {
                t.background
            };
            let border = if *selected {
                t.accent
            } else if *tone != PluginUiTone::Default {
                tone_color(*tone, ui).alpha(if is_dark { 0.45 } else { 0.35 })
            } else {
                t.border
            };
            let el = ui
                .column()
                .w_fill()
                .min_w(0)
                .p(14)
                .gap(10)
                .rounded(10)
                .bg(bg)
                .border(1, border);
            let (_, resp) = el.children_with_response(|ui| {
                if title.is_some() || subtitle.is_some() {
                    ui.column().w_fill().gap(2).children(|ui| {
                        if let Some(title_text) = title.as_deref() {
                            ui.text(title_text).text_size(13.5);
                        }
                        if let Some(sub_text) = subtitle.as_deref() {
                            ui.text(sub_text).text_size(11.5).muted();
                        }
                    });
                }
                for (i, child) in children.iter().enumerate() {
                    let sub = mix_node_hash(path_hash, TAG_CARD, i);
                    ui.key(("pcard", sub), |ui| {
                        render_node(
                            rctx,
                            sub,
                            in_centered_scroll,
                            child,
                            page_state,
                            ui,
                            out_action,
                        );
                    });
                }
            });
            attach_container_tooltip(ui, &resp, tooltip.as_deref());
            if show_hover {
                ui.local_mut(
                    ("pcard_hov", plugin_id, path_hash),
                    || false,
                    |h| *h = resp.hovered(),
                );
            }
            if clickable && resp.clicked() && out_action.is_none()
                && let Some(ev) = event.as_deref()
            {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: payload.clone(),
                });
            }
            render_plugin_page_context_menu(
                rctx,
                &resp,
                context_menu,
                context.as_ref(),
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Split {
            id,
            direction,
            size,
            min,
            max,
            first,
            second,
        } => {
            let split_key = id
                .clone()
                .unwrap_or_else(|| format!("split_{path_hash:016x}"));
            let default_size = size.unwrap_or(280.0);
            let min_v = min.unwrap_or(100.0).max(60.0);
            let mut max_v = max.unwrap_or(900.0).max(min_v + 40.0);
            if matches!(direction, PluginUiSplitDirection::Horizontal) {
                let avail_w = ui.available_width();
                if avail_w > 160.0 {
                    max_v = max_v.min((avail_w - 120.0).max(min_v));
                }
            }
            let mut cur = page_state
                .split_sizes
                .entry(split_key.clone())
                .or_insert_with(|| default_size.clamp(min_v, max_v))
                .clamp(min_v, max_v);
            let is_self_scrolling_pane = |nodes: &[PluginUiNode]| {
                nodes.len() == 1
                    && matches!(
                        nodes[0],
                        PluginUiNode::Scroll {
                            height: None,
                            max_height: None,
                            ..
                        } | PluginUiNode::Split { .. }
                    )
            };
            let first_scrolls = !is_self_scrolling_pane(first);
            let second_scrolls = !is_self_scrolling_pane(second);
            let render_split_children =
                |nodes: &[PluginUiNode],
                 tag: u64,
                 key_prefix: &'static str,
                 use_scroll: bool,
                 page_state: &mut PluginPageState,
                 ui: &mut Ui<'_>,
                 out_action: &mut Option<PluginPageAction>| {
                    if use_scroll {
                        ui.scroll()
                            .fill()
                            .min_w(0)
                            .min_h(0)
                            .pr(4)
                            .scrollbar_gutter()
                            .children(|ui| {
                                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                                    for (i, child) in nodes.iter().enumerate() {
                                        let sub = mix_node_hash(path_hash, tag, i);
                                        ui.key((key_prefix, sub), |ui| {
                                            render_node(
                                                rctx,
                                                sub,
                                                true,
                                                child,
                                                page_state,
                                                ui,
                                                out_action,
                                            );
                                        });
                                    }
                                });
                            });
                    } else {
                        ui.column()
                            .fill()
                            .min_w(0)
                            .min_h(0)
                            .gap(8)
                            .children(|ui| {
                                for (i, child) in nodes.iter().enumerate() {
                                    let sub = mix_node_hash(path_hash, tag, i);
                                    ui.key((key_prefix, sub), |ui| {
                                        render_node(
                                            rctx,
                                            sub,
                                            false,
                                            child,
                                            page_state,
                                            ui,
                                            out_action,
                                        );
                                    });
                                }
                            });
                    }
                };
            let render_resizable = |ui: &mut Ui<'_>,
                                    cur: &mut f32,
                                    page_state: &mut PluginPageState,
                                    out_action: &mut Option<PluginPageAction>| {
                let res = ui.resizable(cur);
                let res = match direction {
                    PluginUiSplitDirection::Vertical => res.vertical(),
                    PluginUiSplitDirection::Horizontal => res,
                };
                res.min(min_v)
                    .max(max_v)
                    .min_rest(100.0)
                    .first(|ui| {
                        render_split_children(
                            first,
                            TAG_SPLIT_FIRST,
                            "psplit1",
                            first_scrolls,
                            page_state,
                            ui,
                            out_action,
                        );
                    })
                    .second(|ui| {
                        render_split_children(
                            second,
                            TAG_SPLIT_SECOND,
                            "psplit2",
                            second_scrolls,
                            page_state,
                            ui,
                            out_action,
                        );
                    });
            };
            if in_centered_scroll {
                ui.column().w_fill().min_w(0).h(520.0).children(|ui| {
                    render_resizable(ui, &mut cur, page_state, out_action);
                });
            } else {
                render_resizable(ui, &mut cur, page_state, out_action);
            }
            page_state.split_sizes.insert(split_key, cur);
        }
        PluginUiNode::Tabs {
            id,
            active,
            event,
            items,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            if items.is_empty() {
                return;
            }
            let current_active_str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| items.iter().any(|it| it.id == *cur))
                .or_else(|| {
                    active
                        .as_deref()
                        .filter(|cur| items.iter().any(|it| it.id == *cur))
                })
                .unwrap_or(items[0].id.as_str());
            let active_tab_idx = items
                .iter()
                .position(|it| it.id == current_active_str)
                .unwrap_or(0);
            let mut next_active: Option<String> = None;

            let active_tab_bg = t.accent.alpha(if is_dark { 0.18 } else { 0.11 });
            let mut active_tab_theme = t;
            active_tab_theme.foreground = t.accent;
            let mut inactive_tab_theme = t;
            inactive_tab_theme.foreground = t.muted_foreground;
            let mut outer = ui.column().w_fill().min_w(0).gap(8);
            if !in_centered_scroll {
                outer = outer.fill().min_h(0);
            }
            outer.children(|ui| {
                let (_, tab_bar_resp) = ui
                    .scroll()
                    .w_fill()
                    .min_w(0)
                    .h(30)
                    .flex_row()
                    .scrollbar(Scrollbar::Never)
                    .children_with_response(|ui| {
                        ui.row()
                            .h_fill()
                            .gap(4)
                            .items_center()
                            .children(|ui| {
                                for (t_idx, tab) in items.iter().enumerate() {
                                    let is_sel = t_idx == active_tab_idx;
                                    ui.key(("ptab_btn", id.as_str(), tab.id.as_str(), t_idx), |ui| {
                                        let label_text = match tab
                                            .badge
                                            .as_deref()
                                            .filter(|b| !b.is_empty())
                                        {
                                            Some(b) => format!("{} ({b})", tab.label),
                                            None => tab.label.clone(),
                                        };
                                        ui.row()
                                            .rounded(6)
                                            .when(is_sel, |r| r.bg(active_tab_bg))
                                            .children(|ui| {
                                                let tab_theme = if is_sel {
                                                    active_tab_theme
                                                } else {
                                                    inactive_tab_theme
                                                };
                                                ui.with_theme(tab_theme, |ui| {
                                                    if ui
                                                        .button(label_text.as_str())
                                                        .small()
                                                        .ghost()
                                                        .clicked()
                                                        && !is_sel
                                                    {
                                                        next_active = Some(tab.id.clone());
                                                    }
                                                });
                                            });
                                    });
                                }
                            });
                    });
                let tb_rect = tab_bar_resp.rect();
                if tb_rect.h > 1.0 && page_state.tabs_bottom.is_none() {
                    page_state.tabs_bottom = Some(tb_rect.y + tb_rect.h);
                }
                ui.separator();
                if let Some(active_tab) = items.get(active_tab_idx) {
                    let mut body_col = ui.column().w_fill().min_w(0).gap(8);
                    if !in_centered_scroll {
                        body_col = body_col.fill().min_h(0);
                    }
                    body_col.children(|ui| {
                        for (i, child) in active_tab.children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_TABS, i);
                            ui.key(("ptab_body", active_tab.id.as_str(), sub), |ui| {
                                render_node(
                                    rctx,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    });
                }
            });

            if let Some(new_id) = next_active {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(new_id.clone()));
                let explicit_ev = event.as_deref().filter(|s| !s.trim().is_empty());
                let event_id = explicit_ev.unwrap_or(id.as_str()).to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id,
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(new_id),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Scroll {
            height,
            max_height,
            children,
        } => {
            let mut sc = ui.scroll().w_fill().min_w(0).scrollbar_gutter();
            let child_in_centered = if let Some(mh) = *max_height {
                sc = sc.max_h(mh.clamp(60.0, 1200.0));
                true
            } else if let Some(h) = *height {
                if in_centered_scroll {
                    // Inside dialogs/centered views, treat `height` as `maxHeight` so short
                    // content never leaves a huge empty gap and tall content never pushes footers out.
                    sc = sc.max_h(h.clamp(60.0, 1200.0));
                    true
                } else {
                    sc = sc.h(h.clamp(60.0, 1200.0));
                    false
                }
            } else if in_centered_scroll {
                sc = sc.max_h(480.0);
                true
            } else {
                sc = sc.fill().min_h(0);
                false
            };
            sc.children(|ui| {
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_SCROLL, i);
                        ui.key(("pscroll", sub), |ui| {
                            render_node(
                                rctx,
                                sub,
                                child_in_centered,
                                child,
                                page_state,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            });
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_container_or_collapse(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    _bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Container {
            id: _,
            direction,
            gap,
            padding,
            align,
            justify,
            wrap,
            bordered,
            surface,
            fill,
            width,
            min_width,
            max_width,
            height,
            min_height,
            max_height,
            radius,
            tone,
            selected,
            hoverable,
            event,
            payload,
            tooltip,
            children,
            context_menu,
            context,
        } => {
            let clickable = event.as_deref().is_some_and(|e| !e.trim().is_empty());
            let show_hover = clickable || *hoverable;
            let hovered = show_hover
                && ui.local(("pbox_hov", plugin_id, path_hash), || false);
            let rad = radius.unwrap_or(8.0).clamp(0.0, 24.0);
            let bg_opt = if *selected {
                Some(t.accent.alpha(if is_dark { 0.16 } else { 0.09 }))
            } else if hovered {
                Some(t.muted)
            } else if *tone != PluginUiTone::Default {
                Some(tone_color(*tone, ui).alpha(if is_dark { 0.11 } else { 0.06 }))
            } else if *surface {
                Some(t.surface)
            } else {
                None
            };
            let border_opt = if *selected {
                Some(t.accent)
            } else if *bordered {
                Some(if *tone != PluginUiTone::Default {
                    tone_color(*tone, ui).alpha(if is_dark { 0.45 } else { 0.35 })
                } else {
                    t.border
                })
            } else {
                None
            };

            let (_, resp) = if *wrap {
                let mut el = ui.flow().gap(gap.unwrap_or(8.0));
                if let Some(w) = *width {
                    el = el.w(w.max(0.0));
                } else {
                    el = el.w_fill().min_w(0);
                }
                if let Some(mw) = *min_width {
                    el = el.min_w(mw.max(0.0));
                }
                if let Some(mw) = *max_width {
                    el = el.max_w(mw.max(24.0));
                }
                if let Some(h) = *height {
                    el = el.h(h.max(0.0));
                }
                if let Some(mh) = *min_height {
                    el = el.min_h(mh.max(0.0));
                }
                if let Some(mh) = *max_height {
                    el = el.max_h(mh.max(24.0));
                }
                el = match align {
                    None | Some(PluginUiAlign::Center) => el.items_center(),
                    Some(PluginUiAlign::Start) => el.items_start(),
                    Some(PluginUiAlign::End) => el.items_end(),
                    Some(PluginUiAlign::Stretch) => el.items_stretch(),
                };
                if let Some(p) = *padding {
                    el = el.p(p.clamp(0.0, 48.0));
                }
                if let Some(c) = bg_opt {
                    el = el.bg(c).rounded(rad);
                }
                if let Some(c) = border_opt {
                    el = el.border(1, c).rounded(rad);
                }
                el.children_with_response(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_FLOW, i);
                        ui.key(("pboxw", sub), |ui| {
                            render_node(
                                rctx,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                ui,
                                out_action,
                            );
                        });
                    }
                })
            } else {
                match direction {
                    PluginUiBoxDirection::Column => {
                        let mut el = ui.column().gap(gap.unwrap_or(8.0));
                        if *fill {
                            el = el.fill().min_w(0).min_h(0);
                        } else if let Some(w) = *width {
                            el = el.w(w.max(0.0));
                        } else {
                            el = el.w_fill().min_w(0);
                        }
                        if let Some(mw) = *min_width {
                            el = el.min_w(mw.max(0.0));
                        }
                        if let Some(mw) = *max_width {
                            el = el.max_w(mw.max(24.0));
                        }
                        if let Some(h) = *height {
                            el = el.h(h.max(0.0));
                        }
                        if let Some(mh) = *min_height {
                            el = el.min_h(mh.max(0.0));
                        }
                        if let Some(mh) = *max_height {
                            el = el.max_h(mh.max(24.0));
                        }
                        el = match align {
                            None | Some(PluginUiAlign::Start) => el.items_start(),
                            Some(PluginUiAlign::Center) => el.items_center(),
                            Some(PluginUiAlign::End) => el.items_end(),
                            Some(PluginUiAlign::Stretch) => el.items_stretch(),
                        };
                        if let Some(p) = *padding {
                            el = el.p(p.clamp(0.0, 48.0));
                        }
                        if let Some(c) = bg_opt {
                            el = el.bg(c).rounded(rad);
                        }
                        if let Some(c) = border_opt {
                            el = el.border(1, c).rounded(rad);
                        }
                        el.children_with_response(|ui| {
                            for (i, child) in children.iter().enumerate() {
                                let sub = mix_node_hash(path_hash, TAG_BOX_COL, i);
                                ui.key(("pboxc", sub), |ui| {
                                    render_node(
                                        rctx,
                                        sub,
                                        in_centered_scroll,
                                        child,
                                        page_state,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        })
                    }
                    PluginUiBoxDirection::Row => {
                        let mut el = ui.row().gap(gap.unwrap_or(8.0));
                        if *fill {
                            el = el.fill().min_w(0).min_h(0);
                        } else if let Some(w) = *width {
                            el = el.w(w.max(0.0));
                        } else {
                            el = el.w_fill().min_w(0);
                        }
                        if let Some(mw) = *min_width {
                            el = el.min_w(mw.max(0.0));
                        }
                        if let Some(mw) = *max_width {
                            el = el.max_w(mw.max(24.0));
                        }
                        if let Some(h) = *height {
                            el = el.h(h.max(0.0));
                        }
                        if let Some(mh) = *min_height {
                            el = el.min_h(mh.max(0.0));
                        }
                        if let Some(mh) = *max_height {
                            el = el.max_h(mh.max(24.0));
                        }
                        el = match align {
                            None | Some(PluginUiAlign::Center) => el.items_center(),
                            Some(PluginUiAlign::Start) => el.items_start(),
                            Some(PluginUiAlign::End) => el.items_end(),
                            Some(PluginUiAlign::Stretch) => el.items_stretch(),
                        };
                        el = match justify {
                            PluginUiJustify::Start => el,
                            PluginUiJustify::Between => el.justify_between(),
                            PluginUiJustify::End => el.justify_end(),
                        };
                        if let Some(p) = *padding {
                            el = el.p(p.clamp(0.0, 48.0));
                        }
                        if let Some(c) = bg_opt {
                            el = el.bg(c).rounded(rad);
                        }
                        if let Some(c) = border_opt {
                            el = el.border(1, c).rounded(rad);
                        }
                        el.children_with_response(|ui| {
                            for (i, child) in children.iter().enumerate() {
                                let sub = mix_node_hash(path_hash, TAG_BOX_ROW, i);
                                ui.key(("pboxr", sub), |ui| {
                                    render_node(
                                        rctx,
                                        sub,
                                        in_centered_scroll,
                                        child,
                                        page_state,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        })
                    }
                }
            };
            attach_container_tooltip(ui, &resp, tooltip.as_deref());
            if show_hover {
                ui.local_mut(
                    ("pbox_hov", plugin_id, path_hash),
                    || false,
                    |h| *h = resp.hovered(),
                );
            }
            if clickable && resp.clicked() && out_action.is_none()
                && let Some(ev) = event.as_deref()
            {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: payload.clone(),
                });
            }
            render_plugin_page_context_menu(
                rctx,
                &resp,
                context_menu,
                context.as_ref(),
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Collapse {
            id,
            title,
            subtitle,
            default_open,
            children,
        } => {
            let mut open = *page_state
                .collapse_open
                .entry(id.clone())
                .or_insert(*default_open);
            let sub_trimmed = subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty());
            ui.column()
                .w_fill()
                .min_w(0)
                .px(10)
                .py(6)
                .rounded(8)
                .bg(t.background)
                .border(1, t.border)
                .children(|ui| {
                    let (_, hdr_resp) = ui
                        .row()
                        .w_fill()
                        .min_w(0)
                        .gap(6)
                        .py(2)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.icon(if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(13)
                            .text_color(t.muted_foreground);
                            ui.text(title.as_str()).text_size(12.5).font_semibold();
                            if let Some(sub) = sub_trimmed {
                                ui.text(format_args!("· {sub}"))
                                    .text_size(11.5)
                                    .muted()
                                    .truncate()
                                    .w(cpui::Sizing::Grow(1.0))
                                    .tooltip(sub);
                            }
                        });
                    if hdr_resp.clicked() {
                        open = !open;
                    }
                    if open {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .pt(6)
                            .pb(4)
                            .gap(8)
                            .children(|ui| {
                                for (i, child) in children.iter().enumerate() {
                                    let sub = mix_node_hash(path_hash, TAG_COLLAPSE, i);
                                    ui.key(("pcoll", id.as_str(), sub), |ui| {
                                        render_node(
                                            rctx,
                                            sub,
                                            in_centered_scroll,
                                            child,
                                            page_state,
                                            ui,
                                            out_action,
                                        );
                                    });
                                }
                            });
                    }
                });
            page_state.collapse_open.insert(id.clone(), open);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_display(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    _bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Divider => {
            ui.separator();
        }
        PluginUiNode::Heading {
            text,
            level,
            icon,
            tone,
        } => {
            let sz = match level {
                1 => 15.5,
                2 => 14.0,
                _ => 13.0,
            };
            let color = (*tone != PluginUiTone::Default).then(|| tone_color(*tone, ui));
            if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(ic)
                        .size(sz)
                        .text_color(color.unwrap_or(t.foreground));
                    let mut el = ui.text(text.as_str()).text_size(sz).font_semibold();
                    if let Some(c) = color {
                        el = el.text_color(c);
                    }
                    drop(el);
                });
            } else {
                let mut el = ui.text(text.as_str()).text_size(sz).font_semibold();
                if let Some(c) = color {
                    el = el.text_color(c);
                }
                drop(el);
            }
        }
        PluginUiNode::Text {
            text,
            muted,
            mono,
            tone,
            size,
            bold,
            truncate,
            copyable,
            tooltip,
        } => {
            let color = (*tone != PluginUiTone::Default && !*muted).then(|| tone_color(*tone, ui));
            let font_sz = size.unwrap_or(12.5).clamp(9.0, 28.0);
            let render_text = |ui: &mut Ui<'_>| {
                let mut el = ui.text(text.as_str()).text_size(font_sz);
                if *mono {
                    el = el.mono();
                }
                if *bold {
                    el = el.font_semibold();
                }
                if *truncate {
                    el = el.truncate();
                }
                if *muted {
                    el = el.muted();
                } else if let Some(c) = color {
                    el = el.text_color(c);
                }
                if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                    el = el.tooltip(tip);
                } else if *truncate {
                    el = el.tooltip(text.as_str());
                }
                drop(el);
            };
            if *copyable {
                ui.row().gap(4).items_center().children(|ui| {
                    render_text(ui);
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("复制")
                            .icon(IconName::Copy)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label(format_args!("复制文本 {}", text))
                            .tooltip("复制")
                            .clicked()
                        {
                            *out_action = Some(PluginPageAction::CopyText(text.clone()));
                        }
                    });
                });
            } else {
                render_text(ui);
            }
        }
        PluginUiNode::Icon {
            name,
            size,
            tone,
            tooltip,
        } => {
            let ic = resolve_plugin_icon(name).unwrap_or(IconName::Info);
            let color = if *tone == PluginUiTone::Default {
                t.muted_foreground
            } else {
                tone_color(*tone, ui)
            };
            let mut el = ui
                .icon(ic)
                .size(size.unwrap_or(14.0).clamp(10.0, 32.0))
                .text_color(color);
            if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                el = el.tooltip(tip);
            }
            drop(el);
        }
        PluginUiNode::Link {
            label,
            href,
            event,
            payload,
            icon,
            tooltip,
            muted,
        } => {
            let build_and_click = |ui: &mut Ui<'_>| {
                let mut btn = ui.button(label.as_str()).small().link();
                if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                    btn = btn.icon(ic);
                }
                if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                    btn = btn.tooltip(tip);
                }
                btn.clicked()
            };
            let clicked = if *muted {
                let mut mt = ui.theme();
                mt.accent = t.muted_foreground;
                ui.with_theme(mt, build_and_click)
            } else {
                build_and_click(ui)
            };
            if clicked {
                if let Some(ev) = event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: payload.clone(),
                    });
                } else if let Some(url) = href.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::OpenLink(url.to_owned()));
                }
            }
        }
        PluginUiNode::Badge {
            text,
            tone,
            icon,
            tooltip,
        } => {
            let render_badge = |ui: &mut Ui<'_>| {
                if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                    let color = tone_color(*tone, ui);
                    let (_, bresp) = ui
                        .row()
                        .gap(4)
                        .px(6)
                        .py(2)
                        .rounded(99)
                        .items_center()
                        .bg(color.alpha(if is_dark { 0.20 } else { 0.12 }))
                        .children_with_response(|ui| {
                            ui.icon(ic).size(11).text_color(color);
                            ui.text(text.as_str()).text_size(11.0).text_color(color);
                        });
                    attach_container_tooltip(ui, &bresp, tooltip.as_deref());
                } else {
                    let mut b = ui.badge(text.as_str()).tone(tone_to_cpui(*tone));
                    if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                        b = b.tooltip(tip);
                    }
                    drop(b);
                }
            };
            render_badge(ui);
        }
        PluginUiNode::Tags { items } => {
            ui.flow().w_fill().min_w(0).gap(6).items_center().children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    let dup_occ = items[..i]
                        .iter()
                        .filter(|prev| prev.text == item.text)
                        .count();
                    ui.key(("ptag", path_hash, item.text.as_str(), dup_occ), |ui| {
                        ui.badge(item.text.as_str()).tone(tone_to_cpui(item.tone));
                    });
                }
            });
        }
        PluginUiNode::Progress {
            value,
            label,
            hint,
            tone,
        } => {
            let pct = if value.is_finite() {
                value.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let label_color = (*tone != PluginUiTone::Default).then(|| tone_color(*tone, ui));
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                if label.is_some() || hint.is_some() {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            if let Some(l) = label.as_deref() {
                                let mut lbl = ui.text(l).text_size(12.0).truncate();
                                if let Some(c) = label_color {
                                    lbl = lbl.text_color(c);
                                }
                                let _ = lbl;
                            }
                            let right = hint
                                .clone()
                                .unwrap_or_else(|| format!("{pct:.0}%"));
                            ui.text(right.as_str())
                                .text_size(11.5)
                                .tabular_nums(true)
                                .muted();
                        });
                }
                if let Some(c) = label_color {
                    let mut pt = ui.theme();
                    pt.accent = c;
                    ui.with_theme(pt, |ui| {
                        ui.progress(f64::from(pct / 100.0));
                    });
                } else {
                    ui.progress(f64::from(pct / 100.0));
                }
            });
        }
        PluginUiNode::Stat {
            label,
            value,
            hint,
            tone,
            icon,
            selected,
            event,
            payload,
            tooltip,
        } => {
            let clickable = event.as_deref().is_some_and(|e| !e.trim().is_empty());
            let hovered = clickable && ui.local(("pstat_hov", plugin_id, path_hash), || false);
            let val_color = tone_color(*tone, ui);
            let bg = if *selected {
                t.accent.alpha(if is_dark { 0.16 } else { 0.09 })
            } else if hovered {
                t.muted
            } else {
                t.surface
            };
            let border = if *selected { t.accent } else { t.border };
            let (_, resp) = ui
                .column()
                .w_fill()
                .h_fill()
                .min_w(0)
                .p(12)
                .gap(4)
                .rounded(9)
                .bg(bg)
                .border(1, border)
                .children_with_response(|ui| {
                ui.row().w_fill().gap(5).items_center().children(|ui| {
                    if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                        ui.icon(ic).size(12).text_color(t.muted_foreground);
                    }
                    ui.text(label.as_str()).text_size(11.5).muted().truncate();
                });
                ui.text(value.as_str())
                    .text_size(18.0)
                    .tabular_nums(true)
                    .text_color(val_color)
                    .truncate();
                if let Some(h) = hint.as_deref() {
                    ui.text(h).text_size(11.0).muted().truncate();
                }
            });
            attach_container_tooltip(ui, &resp, tooltip.as_deref());
            if clickable {
                ui.local_mut(
                    ("pstat_hov", plugin_id, path_hash),
                    || false,
                    |h| *h = resp.hovered(),
                );
                if resp.clicked()
                    && let Some(ev) = event.as_deref()
                {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: payload.clone(),
                    });
                }
            }
        }
        PluginUiNode::Alert { title, text, tone } => {
            let mut alert = ui.alert(text.as_str());
            if let Some(tl) = title.as_deref() {
                alert = alert.title(tl);
            }
            let _ = alert.tone(tone_to_cpui(*tone));
        }
        PluginUiNode::Code {
            code,
            lang,
            title,
            copyable,
            max_height,
            context_menu,
            context,
        } => {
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
            let syn_lang = syntax_lang_from_str(lang.as_deref());
            let label = title
                .as_deref()
                .or(lang.as_deref())
                .unwrap_or("code");
            let (_, resp) = ui
                .column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(code_bg)
                .border(1, t.border)
                .children_with_response(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(28)
                        .px(9)
                        .gap(6)
                        .items_center()
                        .rounded_t(7)
                        .bg(header_bg)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .children(|ui| {
                                    ui.text(label).text_size(11.0).mono().muted().truncate();
                                });
                            if *copyable {
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("复制")
                                        .icon(IconName::Copy)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("复制代码 {label}"))
                                        .tooltip("复制内容")
                                        .clicked()
                                    {
                                        *out_action = Some(PluginPageAction::CopyText(code.clone()));
                                    }
                                });
                            }
                        });
                    if let Some(mh) = *max_height {
                        ui.scroll()
                            .w_fill()
                            .min_w(0)
                            .max_h(mh.clamp(60.0, 1200.0))
                            .scrollbar_gutter()
                            .children(|ui| {
                                render_highlighted_code_block(ui, path_hash, code, syn_lang, is_dark);
                            });
                    } else {
                        render_highlighted_code_block(ui, path_hash, code, syn_lang, is_dark);
                    }
                });
            render_plugin_page_context_menu(
                rctx,
                &resp,
                context_menu,
                context.as_ref(),
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::HttpView {
            id,
            title,
            raw,
            method,
            path,
            status,
            headers,
            body,
            mode,
            max_height,
            context_menu,
            context,
        } => {
            render_http_view_node(
                rctx,
                path_hash,
                id.as_deref(),
                title.as_deref(),
                raw.as_deref(),
                method.as_deref(),
                path.as_deref(),
                *status,
                headers,
                body.as_deref(),
                *mode,
                *max_height,
                context_menu,
                context.as_ref(),
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Markdown { content } => {
            render_plugin_markdown(plugin_id, path_hash, content, ui, out_action);
        }
        PluginUiNode::Kv { items } => {
            ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.key(("pkv", path_hash, item.key.as_str(), i), |ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .gap(10)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(item.key.as_str()).text_size(12.0).muted();
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .gap(6)
                                    .items_center()
                                    .justify_end()
                                    .children(|ui| {
                                        match &item.value {
                                            PluginUiCellValue::Text(s) => {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .justify_end()
                                                    .children(|ui| {
                                                        let mut val_el = ui
                                                            .text(s.as_str())
                                                            .text_size(12.0)
                                                            .truncate();
                                                        if item.mono {
                                                            val_el = val_el.mono();
                                                        }
                                                        drop(val_el);
                                                    });
                                            }
                                            PluginUiCellValue::Nodes(nodes) => {
                                                ui.flow()
                                                    .gap(4)
                                                    .items_center()
                                                    .children(|ui| {
                                                        for (ni, child) in nodes.iter().enumerate()
                                                        {
                                                            let sub = mix_node_hash(
                                                                path_hash,
                                                                TAG_KV,
                                                                i * 64 + ni,
                                                            );
                                                            ui.key(("pkvn", sub), |ui| {
                                                                render_node(
                                                                    rctx,
                                                                    sub,
                                                                    in_centered_scroll,
                                                                    child,
                                                                    page_state,
                                                                    ui,
                                                                    out_action,
                                                                );
                                                            });
                                                        }
                                                    });
                                            }
                                        }
                                        if item.copyable {
                                            let plain = item.value.plain_text();
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("复制")
                                                    .icon(IconName::Copy)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("复制 {}", item.key))
                                                    .tooltip("复制值")
                                                    .clicked()
                                                {
                                                    *out_action =
                                                        Some(PluginPageAction::CopyText(plain));
                                                }
                                            });
                                        }
                                    });
                            });
                    });
                }
            });
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments, clippy::single_match)]
#[inline(never)]
fn render_node_table(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    _bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Table {
            id,
            columns,
            rows,
            empty_text,
            selected_id,
            select_event,
            max_height,
            compact,
            selectable,
            selected_ids,
            double_click_event,
            sort_event,
        } => {
            let fallback_tbl_key;
            let tbl_key: &str = match id.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => s,
                None => {
                    fallback_tbl_key = format!("table_{path_hash:016x}");
                    fallback_tbl_key.as_str()
                }
            };
            let is_multi = *selectable == PluginUiTableSelectionMode::Multi;
            let active_selected: Option<String> = if is_multi {
                None
            } else {
                match selected_id.as_deref() {
                    Some("") => None,
                    Some(s) => Some(s.to_owned()),
                    None => page_state.selected_rows.get(tbl_key).cloned(),
                }
            };
            let mut active_multi: BTreeSet<String> = if is_multi {
                match selected_ids.as_ref() {
                    Some(ids) => ids.iter().cloned().collect(),
                    None => page_state
                        .selected_rows_multi
                        .get(tbl_key)
                        .cloned()
                        .unwrap_or_default(),
                }
            } else {
                BTreeSet::new()
            };
            let current_sort_ref = page_state.table_sorts.get(tbl_key);
            let mut next_sort_click: Option<String> = None;

            let hdr_bg = if is_dark {
                Color::hex(0x222733)
            } else {
                Color::hex(0xf4f6fa)
            };
            let visible_count = rows.len().min(MAX_PLUGIN_TABLE_ROWS);
            let (order, max_row_actions, has_rich_cells): (Arc<Vec<(usize, usize)>>, usize, bool) =
                ui.local_mut(
                    ("ptbl_order", plugin_id, path_hash),
                    CachedTableOrder::default,
                    |cache| {
                        let hit = cache.key.as_ref().is_some_and(|(seq, len, sort)| {
                            *seq == page_state.page_render_seq
                                && *len == rows.len()
                                && sort.as_ref().map(|(c, a)| (c.as_str(), *a))
                                    == current_sort_ref.map(|(c, a)| (c.as_str(), *a))
                        });
                        if !hit {
                            let sorted_indices: Vec<usize> =
                                if let Some((sort_col, asc)) = current_sort_ref {
                                    // Schwartzian transform: extract each row's sort key once (O(N))
                                    // instead of allocating plain_text + to_lowercase per comparison.
                                    let mut keyed: Vec<(usize, Option<f64>, String)> =
                                        (0..visible_count)
                                            .map(|idx| {
                                                let raw = rows[idx]
                                                    .cells
                                                    .get(sort_col)
                                                    .map(PluginUiCellValue::plain_text)
                                                    .unwrap_or_default();
                                                let num = raw.trim().parse::<f64>().ok();
                                                let lower = raw.to_lowercase();
                                                (idx, num, lower)
                                            })
                                            .collect();
                                    keyed.sort_by(|a, b| {
                                        let cmp = match (a.1, b.1) {
                                            (Some(na), Some(nb)) => na.total_cmp(&nb),
                                            _ => a.2.cmp(&b.2),
                                        };
                                        if *asc { cmp } else { cmp.reverse() }
                                    });
                                    keyed.into_iter().map(|(idx, _, _)| idx).collect()
                                } else {
                                    (0..visible_count).collect()
                                };
                            let mut seen: HashMap<Cow<'_, str>, usize> =
                                HashMap::with_capacity(visible_count);
                            let built: Vec<(usize, usize)> = sorted_indices
                                .into_iter()
                                .map(|orig_idx| {
                                    let eff_id: Cow<'_, str> = match rows[orig_idx]
                                        .id
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                    {
                                        Some(s) => Cow::Borrowed(s),
                                        None => Cow::Owned(orig_idx.to_string()),
                                    };
                                    let slot = seen.entry(eff_id).or_insert(0);
                                    let dup_occ = *slot;
                                    *slot += 1;
                                    (orig_idx, dup_occ)
                                })
                                .collect();
                            cache.max_row_actions = rows
                                .iter()
                                .map(floatsuite_plugin::PluginUiTableRow::action_count)
                                .max()
                                .unwrap_or(0);
                            cache.has_rich_cells = rows.iter().take(visible_count).any(|r| {
                                r.cells
                                    .values()
                                    .any(|c| matches!(c, PluginUiCellValue::Nodes(_)))
                            });
                            cache.entries = Arc::new(built);
                            cache.key = Some((
                                page_state.page_render_seq,
                                rows.len(),
                                current_sort_ref.cloned(),
                            ));
                        }
                        (
                            Arc::clone(&cache.entries),
                            cache.max_row_actions,
                            cache.has_rich_cells,
                        )
                    },
                );
            let current_sort_col: Option<(usize, bool)> =
                current_sort_ref.and_then(|(k, asc)| {
                    columns
                        .iter()
                        .position(|c| c.key == *k)
                        .map(|idx| (idx, *asc))
                });
            let has_actions = max_row_actions > 0;
            let has_manual_actions_col = columns
                .iter()
                .any(|c| c.key.eq_ignore_ascii_case("actions"));
            let auto_trailing_actions_col = has_actions && !has_manual_actions_col;
            let actions_col_w = ((max_row_actions as f32) * 76.0).clamp(96.0, 260.0);
            let fixed_sum: f32 = columns.iter().filter_map(|c| c.width).sum();
            let compress_widths = fixed_sum > 420.0 || columns.len() >= 5;
            let mut newly_selected: Option<(String, serde_json::Value)> = None;
            let mut newly_double_clicked: Option<serde_json::Value> = None;
            let mut multi_changed: Option<(String, serde_json::Value)> = None;

            let row_py = if *compact { 4.0 } else { 7.0 };

            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(t.background)
                .border(1, t.border)
                .children(|ui| {
                    // Header row (reserve matching 14px scrollbar gutter when virtualized list body is active)
                    let hdr_pr = if max_height.is_some() && !rows.is_empty() {
                        24.0
                    } else {
                        10.0
                    };
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(30)
                        .pl(10)
                        .pr(hdr_pr)
                        .gap(8)
                        .items_center()
                        .rounded_t(7)
                        .bg(hdr_bg)
                        .children(|ui| {
                            if is_multi {
                                let all_selected = visible_count > 0
                                    && active_multi.len() >= visible_count
                                    && (0..visible_count).all(|idx| {
                                        match rows[idx].id.as_deref().filter(|s| !s.is_empty()) {
                                            Some(rid) => active_multi.contains(rid),
                                            None => {
                                                let mut buf = [0u8; 20];
                                                active_multi
                                                    .contains(format_usize_stack(idx, &mut buf))
                                            }
                                        }
                                    });
                                let mut checked = all_selected;
                                ui.row().w(22).items_center().children(|ui| {
                                    if ui
                                        .checkbox(&mut checked, "")
                                        .aria_label(format_args!("全选表格 {tbl_key}"))
                                        .changed()
                                    {
                                        if checked {
                                            for (idx, row) in rows.iter().enumerate().take(visible_count) {
                                                let rid = row
                                                    .id
                                                    .as_deref()
                                                    .filter(|s| !s.is_empty())
                                                    .map(str::to_owned)
                                                    .unwrap_or_else(|| idx.to_string());
                                                active_multi.insert(rid);
                                            }
                                        } else {
                                            active_multi.clear();
                                        }
                                        let ids: Vec<String> =
                                            active_multi.iter().cloned().collect();
                                        multi_changed = Some((
                                            "__all__".to_owned(),
                                            serde_json::json!({
                                                "selectedIds": ids,
                                            }),
                                        ));
                                    }
                                });
                            }
                            for (col_idx, col) in columns.iter().enumerate() {
                                ui.key(("ptbl_hdr", tbl_key, col.key.as_str(), col_idx), |ui| {
                                    let mut cell = if let Some(w) = col.width {
                                        if compress_widths {
                                            ui.row().w_fill().min_w(0).max_w(w)
                                        } else {
                                            ui.row().w(w).min_w(0)
                                        }
                                    } else {
                                        ui.row().w_fill().min_w(0)
                                    };
                                    cell = match col.align {
                                        PluginUiAlign::End => cell.justify_end(),
                                        PluginUiAlign::Center => cell.justify_center(),
                                        _ => cell,
                                    };
                                    cell.children(|ui| {
                                        if col.sortable {
                                            let arrow = match current_sort_col {
                                                Some((idx, true)) if idx == col_idx => " ▲",
                                                Some((idx, false)) if idx == col_idx => " ▼",
                                                _ => "",
                                            };
                                            if ui
                                                .button(format_args!("{}{arrow}", col.title))
                                                .small()
                                                .ghost()
                                                .aria_label(format_args!("按 {} 排序", col.title))
                                                .clicked()
                                            {
                                                next_sort_click = Some(col.key.clone());
                                            }
                                        } else {
                                            ui.text(col.title.as_str())
                                                .text_size(11.5)
                                                .muted()
                                                .truncate();
                                        }
                                    });
                                });
                            }
                            if auto_trailing_actions_col {
                                ui.row().w(actions_col_w).justify_end().children(|ui| {
                                    ui.text("操作").text_size(11.5).muted();
                                });
                            }
                        });

                    if rows.is_empty() {
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .py(22)
                            .px(12)
                            .items_center()
                            .children(|ui| {
                                ui.text(empty_text.as_deref().unwrap_or("暂无记录"))
                                    .text_size(12.0)
                                    .muted();
                            });
                    } else {
                        let render_single_row =
                            |ui: &mut Ui<'_>,
                             orig_idx: usize,
                             dup_occ: usize,
                             page_state: &mut PluginPageState,
                             active_multi: &mut BTreeSet<String>,
                             newly_selected: &mut Option<(String, serde_json::Value)>,
                             newly_double_clicked: &mut Option<serde_json::Value>,
                             multi_changed: &mut Option<(String, serde_json::Value)>,
                             out_action: &mut Option<PluginPageAction>| {
                                let row = &rows[orig_idx];
                                let fallback_row_id;
                                let row_id: &str =
                                    match row.id.as_deref().filter(|s| !s.is_empty()) {
                                        Some(s) => s,
                                        None => {
                                            fallback_row_id = orig_idx.to_string();
                                            fallback_row_id.as_str()
                                        }
                                    };
                                let is_selected = if is_multi {
                                    active_multi.contains(row_id)
                                } else {
                                    active_selected.as_deref() == Some(row_id)
                                };
                                let row_interactive = select_event.is_some()
                                    || double_click_event.is_some()
                                    || is_multi
                                    || has_context_menu(&row.context_menu, row.context.as_ref());

                                ui.key(("ptbl", tbl_key, row_id, dup_occ), |ui| {
                                    // Wrap in a vertical column so `ui.separator()` stacks ABOVE
                                    // the row even inside `ui.list()` (whose row container is a
                                    // horizontal `Style::row()`).
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        ui.separator();
                                        let row_hovered = row_interactive
                                            && ui.local(
                                                (
                                                    "ptbl_hover",
                                                    plugin_id,
                                                    tbl_key,
                                                    row_id,
                                                    dup_occ,
                                                ),
                                                || false,
                                            );
                                        let row_tint = if is_selected {
                                            Some(t.accent.alpha(if is_dark { 0.24 } else { 0.14 }))
                                        } else if row_hovered {
                                            Some(t.muted)
                                        } else {
                                            match row.tone {
                                                PluginUiTone::Danger => Some(
                                                    t.danger
                                                        .alpha(if is_dark { 0.10 } else { 0.06 }),
                                                ),
                                                PluginUiTone::Warning => Some(
                                                    t.warning
                                                        .alpha(if is_dark { 0.10 } else { 0.06 }),
                                                ),
                                                PluginUiTone::Success => Some(
                                                    t.success
                                                        .alpha(if is_dark { 0.10 } else { 0.06 }),
                                                ),
                                                PluginUiTone::Info | PluginUiTone::Accent => Some(
                                                    t.accent
                                                        .alpha(if is_dark { 0.09 } else { 0.05 }),
                                                ),
                                                _ => None,
                                            }
                                        };
                                        let (_, resp) = ui
                                            .stack()
                                            .w_fill()
                                            .min_w(0)
                                            .when_some(row_tint, |r, c| r.bg(c))
                                            .children_with_response(|ui| {
                                                if is_selected {
                                                    ui.row()
                                                        .w(3)
                                                        .h_fill()
                                                        .bg(t.accent);
                                                }
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .px(10)
                                                    .py(row_py)
                                                    .gap(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                if is_multi {
                                                    let mut checked = active_multi.contains(row_id);
                                                    ui.row().w(22).items_center().children(|ui| {
                                                        if ui
                                                            .checkbox(&mut checked, "")
                                                            .aria_label(format_args!(
                                                                "选择行 {row_id}"
                                                            ))
                                                            .changed()
                                                        {
                                                            if checked {
                                                                active_multi
                                                                    .insert(row_id.to_owned());
                                                            } else {
                                                                active_multi.remove(row_id);
                                                            }
                                                            let ids: Vec<String> = active_multi
                                                                .iter()
                                                                .cloned()
                                                                .collect();
                                                            *multi_changed = Some((
                                                                row_id.to_owned(),
                                                                serde_json::json!({
                                                                    "id": row_id,
                                                                    "selectedIds": ids,
                                                                    "row": table_row_plain_map(&row.cells),
                                                                    "payload": row.payload,
                                                                }),
                                                            ));
                                                        }
                                                    });
                                                }
                                                for (col_idx, col) in columns.iter().enumerate() {
                                                    let is_manual_actions = has_actions
                                                        && col.key.eq_ignore_ascii_case("actions");
                                                    if is_manual_actions {
                                                        let row_actions = row.all_actions();
                                                        let mut cell = if let Some(w) = col.width {
                                                            if compress_widths {
                                                                ui.row()
                                                                    .w_fill()
                                                                    .min_w(0)
                                                                    .max_w(w)
                                                                    .gap(4)
                                                                    .items_center()
                                                            } else {
                                                                ui.row()
                                                                    .w(w)
                                                                    .min_w(0)
                                                                    .gap(4)
                                                                    .items_center()
                                                            }
                                                        } else {
                                                            ui.row()
                                                                .w_fill()
                                                                .min_w(0)
                                                                .gap(4)
                                                                .items_center()
                                                        };
                                                        cell = match col.align {
                                                            PluginUiAlign::End => cell.justify_end(),
                                                            PluginUiAlign::Center => {
                                                                cell.justify_center()
                                                            }
                                                            _ => cell,
                                                        };
                                                        cell.children(|ui| {
                                                            for (a_idx, act) in
                                                                row_actions.iter().enumerate()
                                                            {
                                                                ui.key(
                                                                    (
                                                                        "ptbl_act",
                                                                        tbl_key,
                                                                        row_id,
                                                                        a_idx,
                                                                    ),
                                                                    |ui| {
                                                                        render_plugin_button_with_confirm(
                                                                            ui,
                                                                            plugin_id,
                                                                            &act.label,
                                                                            act.variant,
                                                                            false,
                                                                            act.icon.as_deref(),
                                                                            false,
                                                                            act.tooltip.as_deref(),
                                                                            false,
                                                                            act.confirm.as_deref(),
                                                                            &act.id,
                                                                            &act.payload,
                                                                            page_state,
                                                                            out_action,
                                                                        );
                                                                    },
                                                                );
                                                            }
                                                        });
                                                        continue;
                                                    }
                                                    let mut cell = if let Some(w) = col.width {
                                                        if compress_widths {
                                                            ui.row()
                                                                .w_fill()
                                                                .min_w(0)
                                                                .max_w(w)
                                                                .items_center()
                                                        } else {
                                                            ui.row()
                                                                .w(w)
                                                                .min_w(0)
                                                                .items_center()
                                                        }
                                                    } else {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .items_center()
                                                    };
                                                    cell = match col.align {
                                                        PluginUiAlign::End => cell.justify_end(),
                                                        PluginUiAlign::Center => {
                                                            cell.justify_center()
                                                        }
                                                        _ => cell,
                                                    };
                                                    cell.children(|ui| match row.cells.get(&col.key) {
                                                        Some(PluginUiCellValue::Nodes(nodes)) => {
                                                            let render_nodes =
                                                                |ui: &mut Ui<'_>,
                                                                 page_state: &mut PluginPageState,
                                                                 out_action: &mut Option<
                                                                    PluginPageAction,
                                                                >| {
                                                                    for (ni, child) in
                                                                        nodes.iter().enumerate()
                                                                    {
                                                                        let sub = mix_node_hash(
                                                                            path_hash,
                                                                            TAG_CELL,
                                                                            orig_idx * 1024
                                                                                + col_idx * 32
                                                                                + ni,
                                                                        );
                                                                        ui.key(
                                                                            (
                                                                                "pcell",
                                                                                tbl_key,
                                                                                row_id,
                                                                                col_idx,
                                                                                ni,
                                                                            ),
                                                                            |ui| {
                                                                                render_node(
                                                                                    rctx,
                                                                                    sub,
                                                                                    in_centered_scroll,
                                                                                    child,
                                                                                    page_state,
                                                                                    ui,
                                                                                    out_action,
                                                                                );
                                                                            },
                                                                        );
                                                                    }
                                                                };
                                                            if col.no_wrap {
                                                                ui.row()
                                                                    .w_fill()
                                                                    .min_w(0)
                                                                    .gap(4)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        render_nodes(
                                                                            ui,
                                                                            page_state,
                                                                            out_action,
                                                                        );
                                                                    });
                                                            } else {
                                                                ui.flow()
                                                                    .w_fill()
                                                                    .min_w(0)
                                                                    .gap(4)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        render_nodes(
                                                                            ui,
                                                                            page_state,
                                                                            out_action,
                                                                        );
                                                                    });
                                                            }
                                                        }
                                                        other => {
                                                            let val = other
                                                                .and_then(PluginUiCellValue::as_str)
                                                                .unwrap_or("");
                                                            let mut txt = ui
                                                                .text(val)
                                                                .text_size(12.0)
                                                                .truncate();
                                                            if col.mono {
                                                                txt = txt.mono();
                                                            }
                                                            let _ = txt;
                                                        }
                                                    });
                                                }
                                                if auto_trailing_actions_col {
                                                    let row_actions = row.all_actions();
                                                    ui.row()
                                                        .w(actions_col_w)
                                                        .gap(4)
                                                        .justify_end()
                                                        .items_center()
                                                        .children(|ui| {
                                                            for (a_idx, act) in
                                                                row_actions.iter().enumerate()
                                                            {
                                                                ui.key(
                                                                    (
                                                                        "ptbl_act",
                                                                        tbl_key,
                                                                        row_id,
                                                                        a_idx,
                                                                    ),
                                                                    |ui| {
                                                                        render_plugin_button_with_confirm(
                                                                            ui,
                                                                            plugin_id,
                                                                            &act.label,
                                                                            act.variant,
                                                                            false,
                                                                            act.icon.as_deref(),
                                                                            false,
                                                                            act.tooltip.as_deref(),
                                                                            false,
                                                                            act.confirm.as_deref(),
                                                                            &act.id,
                                                                            &act.payload,
                                                                            page_state,
                                                                            out_action,
                                                                        );
                                                                    },
                                                                );
                                                            }
                                                        });
                                                }
                                                    });
                                            });

                                        if row_interactive {
                                            ui.local_mut(
                                                (
                                                    "ptbl_hover",
                                                    plugin_id,
                                                    tbl_key,
                                                    row_id,
                                                    dup_occ,
                                                ),
                                                || false,
                                                |h| *h = resp.hovered(),
                                            );
                                        }
                                        if double_click_event.is_some()
                                            && resp.double_clicked()
                                            && out_action.is_none()
                                        {
                                            *newly_double_clicked = Some(serde_json::json!({
                                                "id": row_id,
                                                "row": table_row_plain_map(&row.cells),
                                                "payload": row.payload,
                                            }));
                                        } else if resp.clicked()
                                            && out_action.is_none()
                                            && multi_changed.is_none()
                                        {
                                            if is_multi {
                                                if active_multi.contains(row_id) {
                                                    active_multi.remove(row_id);
                                                } else {
                                                    active_multi.insert(row_id.to_owned());
                                                }
                                                let ids: Vec<String> =
                                                    active_multi.iter().cloned().collect();
                                                *multi_changed = Some((
                                                    row_id.to_owned(),
                                                    serde_json::json!({
                                                        "id": row_id,
                                                        "selectedIds": ids,
                                                        "row": table_row_plain_map(&row.cells),
                                                        "payload": row.payload,
                                                    }),
                                                ));
                                            } else if select_event.is_some() {
                                                *newly_selected = Some((
                                                    row_id.to_owned(),
                                                    serde_json::json!({
                                                        "id": row_id,
                                                        "row": table_row_plain_map(&row.cells),
                                                        "payload": row.payload,
                                                    }),
                                                ));
                                            }
                                        }
                                        render_plugin_page_context_menu(
                                            rctx,
                                            &resp,
                                            &row.context_menu,
                                            row.context.as_ref(),
                                            page_state,
                                            ui,
                                            out_action,
                                        );
                                    });
                                    });
                            };

                        if let Some(mh) = *max_height {
                            let est_row_h = match (*compact, has_rich_cells) {
                                (true, false) => 30.0,
                                (true, true) => 34.0,
                                (false, false) => 36.0,
                                (false, true) => 42.0,
                            };
                            let max_h_clamped = mh.clamp(80.0, 1000.0);
                            let list_h = ((order.len() as f32) * est_row_h + 6.0)
                                .min(max_h_clamped)
                                .max(est_row_h);
                            ui.list(order.len())
                                .estimated_row_height(est_row_h)
                                .w(cpui::Sizing::FILL)
                                .h(list_h)
                                .scrollbar_gutter()
                                .row_key(|vis_pos| {
                                    let (orig_idx, dup_occ) = order[vis_pos];
                                    let rid = rows[orig_idx]
                                        .id
                                        .as_deref()
                                        .filter(|s| !s.is_empty());
                                    (
                                        rid,
                                        if rid.is_some() { dup_occ } else { orig_idx },
                                    )
                                })
                                .show(|ui, vis_pos| {
                                    let (orig_idx, dup_occ) = order[vis_pos];
                                    render_single_row(
                                        ui,
                                        orig_idx,
                                        dup_occ,
                                        page_state,
                                        &mut active_multi,
                                        &mut newly_selected,
                                        &mut newly_double_clicked,
                                        &mut multi_changed,
                                        out_action,
                                    );
                                });
                        } else {
                            for &(orig_idx, dup_occ) in order.iter() {
                                render_single_row(
                                    ui,
                                    orig_idx,
                                    dup_occ,
                                    page_state,
                                    &mut active_multi,
                                    &mut newly_selected,
                                    &mut newly_double_clicked,
                                    &mut multi_changed,
                                    out_action,
                                );
                            }
                        }
                    }
                });

            if let Some(col_key) = next_sort_click {
                let next_dir = match page_state.table_sorts.get(tbl_key) {
                    Some((k, true)) if k == &col_key => Some((col_key.clone(), false)),
                    Some((k, false)) if k == &col_key => None,
                    _ => Some((col_key.clone(), true)),
                };
                match &next_dir {
                    Some(v) => {
                        page_state.table_sorts.insert(tbl_key.to_owned(), v.clone());
                    }
                    None => {
                        page_state.table_sorts.remove(tbl_key);
                    }
                }
                if let Some(ev) = sort_event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: serde_json::json!({
                            "tableId": tbl_key,
                            "column": next_dir.as_ref().map(|(k, _)| k.as_str()),
                            "direction": next_dir.as_ref().map(|(_, asc)| if *asc { "asc" } else { "desc" }),
                        }),
                    });
                }
            }

            if let Some((_, payload)) = multi_changed {
                let ids_json = serde_json::json!(active_multi.iter().cloned().collect::<Vec<_>>());
                page_state.values.insert(tbl_key.to_owned(), ids_json);
                page_state
                    .selected_rows_multi
                    .insert(tbl_key.to_owned(), active_multi);
                if let Some(ev) = select_event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload,
                    });
                }
            } else if let Some(payload) = newly_double_clicked {
                if let Some(ev) = double_click_event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload,
                    });
                }
            } else if let Some((row_id, payload)) = newly_selected {
                page_state
                    .selected_rows
                    .insert(tbl_key.to_owned(), row_id.clone());
                page_state
                    .values
                    .insert(tbl_key.to_owned(), serde_json::Value::String(row_id));
                if let Some(ev) = select_event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload,
                    });
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_controls_a(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    _in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let _is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Empty { title, subtitle } => {
            ui.column().w_fill().py(24).gap(4).items_center().children(|ui| {
                show_quiet_empty(ui, IconName::Plug, title);
                if let Some(sub) = subtitle.as_deref() {
                    ui.text(sub).text_size(11.5).muted();
                }
            });
        }
        PluginUiNode::Button {
            id,
            label,
            variant,
            payload,
            disabled,
            confirm,
            event,
            icon,
            icon_only,
            tooltip,
            loading,
        } => {
            let eff_event_id = event
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id.as_str());
            render_plugin_button_with_confirm(
                ui,
                plugin_id,
                label,
                *variant,
                *disabled,
                icon.as_deref(),
                *icon_only,
                tooltip.as_deref(),
                *loading,
                confirm.as_deref(),
                eff_event_id,
                payload,
                page_state,
                out_action,
            );
        }
        PluginUiNode::Input {
            id,
            label,
            value,
            placeholder,
            multiline,
            mono,
            submit_event,
            change_event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut text = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| value.clone().unwrap_or_default());
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut inp = ui
                    .text_input(&mut text)
                    .small()
                    .w_fill()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(ph) = placeholder.as_deref() {
                    inp = inp.placeholder(ph);
                }
                if let Some(rows) = *multiline {
                    inp = inp.multiline(rows.clamp(2, 12));
                }
                if *mono {
                    inp = inp.mono();
                }
                let resp = inp.response();
                if resp.changed() {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                    if let Some(ev) = change_event.as_deref().filter(|s| !s.trim().is_empty()) {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev.to_owned(),
                            payload: build_control_event_payload(
                                id,
                                serde_json::Value::String(text.clone()),
                                eff_state_key,
                            ),
                        });
                    } else if eff_state_key.is_some() {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: "__floatsuite_state_sync".to_owned(),
                            payload: build_control_event_payload(
                                id,
                                serde_json::Value::String(text.clone()),
                                eff_state_key,
                            ),
                        });
                    }
                }
                if multiline.is_none() && resp.submitted() {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                    let ev = submit_event
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| change_event.as_deref().filter(|s| !s.trim().is_empty()))
                        .unwrap_or(id.as_str());
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: build_control_event_payload(
                            id,
                            serde_json::Value::String(text.clone()),
                            eff_state_key,
                        ),
                    });
                }
            });
        }
        PluginUiNode::TaskList {
            title,
            empty_text,
            show_finished,
            max_items,
        } => {
            render_task_list_node(
                plugin_id,
                path_hash,
                title.as_deref(),
                empty_text.as_deref(),
                show_finished.unwrap_or(true),
                max_items.unwrap_or(20).clamp(1, 50),
                rctx.tasks,
                ui,
                out_action,
            );
        }
        PluginUiNode::Switch {
            id,
            label,
            checked,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut val = page_state
                .values
                .get(id)
                .and_then(|v| v.as_bool())
                .unwrap_or(*checked);
            let mut changed = false;
            ui.row().min_w(0).items_center().children(|ui| {
                if ui
                    .switch(&mut val, label.as_str())
                    .aria_label(label.as_str())
                    .tooltip(label.as_str())
                    .changed()
                {
                    changed = true;
                }
            });
            if changed {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::Bool(val));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::Bool(val),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Checkbox {
            id,
            label,
            checked,
            disabled,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut val = page_state
                .values
                .get(id)
                .and_then(|v| v.as_bool())
                .unwrap_or(*checked);
            if ui
                .checkbox(&mut val, label.as_str())
                .disabled(*disabled)
                .aria_label(label.as_str())
                .changed()
            {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::Bool(val));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::Bool(val),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Slider {
            id,
            label,
            value,
            min,
            max,
            step,
            suffix,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let lo = *min;
            let hi = if *max > lo { *max } else { lo + 1.0 };
            let mut cur = page_state
                .values
                .get(id)
                .and_then(|v| v.as_f64())
                .unwrap_or(*value)
                .clamp(lo, hi);
            let mut changed = false;
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        if let Some(lbl) = label.as_deref() {
                            ui.text(lbl).text_size(12.0).muted();
                        }
                        let val_str = if (cur.fract()).abs() < 1e-6 {
                            format!("{:.0}{}", cur, suffix.as_deref().unwrap_or(""))
                        } else {
                            format!("{:.2}{}", cur, suffix.as_deref().unwrap_or(""))
                        };
                        ui.text(val_str.as_str())
                            .text_size(11.5)
                            .mono()
                            .tabular_nums(true)
                            .muted();
                    });
                let mut sl = ui
                    .slider(&mut cur, lo..=hi)
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(st) = step.filter(|s| s.is_finite() && *s > 0.0) {
                    sl = sl.step(st);
                }
                if sl.changed() {
                    if let Some(st) = step.filter(|s| s.is_finite() && *s > 0.0) {
                        cur = (((cur - lo) / st).round() * st + lo).clamp(lo, hi);
                    }
                    changed = true;
                }
            });
            if changed {
                let json_num = serde_json::json!(cur);
                page_state.values.insert(id.clone(), json_num.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(id, json_num, eff_state_key),
                });
            }
        }
        PluginUiNode::RadioGroup {
            id,
            label,
            value,
            options,
            direction,
            event,
            state_key,
        } => {
            if options.is_empty() {
                return;
            }
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut picked: &str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| options.iter().any(|o| o.value == *cur))
                .or_else(|| {
                    value
                        .as_deref()
                        .filter(|cur| options.iter().any(|o| o.value == *cur))
                })
                .unwrap_or(options[0].value.as_str());
            let mut next_val: Option<String> = None;
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                match direction {
                    PluginUiBoxDirection::Row => {
                        ui.flow().w_fill().min_w(0).gap(12).items_center().children(|ui| {
                            for (o_idx, opt) in options.iter().enumerate() {
                                ui.key(("pradio", id.as_str(), opt.value.as_str(), o_idx), |ui| {
                                    if ui
                                        .radio(&mut picked, opt.value.as_str(), opt.label.as_str())
                                        .changed()
                                    {
                                        next_val = Some(picked.to_owned());
                                    }
                                });
                            }
                        });
                    }
                    PluginUiBoxDirection::Column => {
                        ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                            for (o_idx, opt) in options.iter().enumerate() {
                                ui.key(("pradio", id.as_str(), opt.value.as_str(), o_idx), |ui| {
                                    if ui
                                        .radio(&mut picked, opt.value.as_str(), opt.label.as_str())
                                        .changed()
                                    {
                                        next_val = Some(picked.to_owned());
                                    }
                                });
                            }
                        });
                    }
                }
            });
            if let Some(nv) = next_val {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(nv.clone()));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(nv),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Select {
            id,
            label,
            value,
            options,
            event,
        } => {
            if options.is_empty() {
                return;
            }
            let mut picked: &str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| options.iter().any(|o| o.value == *cur))
                .or_else(|| {
                    value
                        .as_deref()
                        .filter(|cur| options.iter().any(|o| o.value == *cur))
                })
                .unwrap_or(options[0].value.as_str());
            let pairs: Vec<(&str, &str)> = options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str()))
                .collect();
            let mut changed_val: Option<String> = None;
            let mut popup_interacted = false;
            ui.column().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let sel_resp = ui
                    .select(&mut picked, &pairs)
                    .small()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()))
                    .response();
                if sel_resp.pressed() || sel_resp.clicked() {
                    popup_interacted = true;
                }
                if sel_resp.changed() {
                    changed_val = Some(picked.to_owned());
                }
            });
            if popup_interacted {
                arm_native_popup_guard(page_state);
            }
            if let Some(next_val) = changed_val {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(next_val.clone()));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(next_val),
                        bound_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Segmented {
            id,
            value,
            options,
            event,
        } => {
            if options.is_empty() {
                return;
            }
            let mut picked: &str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| options.iter().any(|o| o.value == *cur))
                .or_else(|| {
                    value
                        .as_deref()
                        .filter(|cur| options.iter().any(|o| o.value == *cur))
                })
                .unwrap_or(options[0].value.as_str());
            if ui
                .segmented(&mut picked)
                .small()
                .aria_label(id.as_str())
                .children(|s| {
                    for opt in options {
                        s.item(opt.value.as_str(), opt.label.as_str());
                    }
                })
            {
                let next_val = picked.to_owned();
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(next_val.clone()));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(next_val),
                        bound_state_key,
                    ),
                });
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_overlays_nav(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::Dialog {
            id,
            title,
            subtitle,
            open,
            width,
            close_event,
            body,
            footer,
        } => {
            let track_key = format!("dialog:{id}");
            let cur_seq = page_state.page_render_seq;
            let mut just_opened = false;
            let should_show = {
                let track = page_state
                    .overlays
                    .entry(track_key.clone())
                    .or_insert_with(|| crate::state::PluginOverlayTrack {
                        is_drawer: false,
                        node_id: id.clone(),
                        ..Default::default()
                    });
                track.is_drawer = false;
                track.node_id.clone_from(id);
                track.close_event.clone_from(close_event);
                if *open {
                    if !track.host_open && track.dismissed_at_seq != Some(cur_seq) {
                        track.host_open = true;
                        track.dismissed_at_seq = None;
                        just_opened = true;
                    }
                    track.host_open
                } else {
                    track.host_open = false;
                    track.dismissed_at_seq = None;
                    false
                }
            };
            if !should_show {
                return;
            }
            let (win_w, win_h) = ui.window_size();
            let eff_win_w = if win_w > 100.0 { win_w } else { 1280.0 };
            let eff_win_h = if win_h > 100.0 { win_h } else { 800.0 };
            // Honor the plugin's requested `width` up to `(viewport - 48px)` instead of cpui's
            // hardcoded `512px` `Ui::dialog` panel width, and cap height at 85vh so footer stays visible.
            let max_dlg_w = (eff_win_w - 48.0).max(280.0);
            let dlg_w = width.unwrap_or(520.0).clamp(280.0, max_dlg_w);
            let max_dlg_h = (eff_win_h * 0.85).clamp(260.0, 860.0);
            let has_subtitle = subtitle.as_deref().is_some_and(|s| !s.trim().is_empty());
            let has_footer = !footer.is_empty();
            let chrome_h = 92.0
                + if has_subtitle { 22.0 } else { 0.0 }
                + if has_footer { 58.0 } else { 0.0 };
            let body_max_h = (max_dlg_h - chrome_h).max(120.0);

            let mut scrim_clicked = false;
            ui.overlay(cpui::Place::At(0.0, 0.0))
                .w(eff_win_w)
                .h(eff_win_h)
                .bg(t.scrim)
                .children(|ui| {
                    let hit = ui
                        .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                        .aria_role(cpui::accesskit::Role::Button)
                        .aria_label(format_args!("关闭弹窗遮罩 {id}"))
                        .paint(|_| {});
                    if hit.clicked() {
                        scrim_clicked = true;
                    }
                });

            let outer_overlay_before = page_state.popup_guard.overlay_open_this_frame;
            page_state.popup_guard.overlay_open_this_frame = false;
            let mut close_clicked = false;
            ui.overlay(cpui::Place::Center)
                .w(dlg_w)
                .max_h(max_dlg_h)
                .p(16)
                .gap(12)
                .bg(t.background)
                .border(1.0, crate::views::card_border(is_dark))
                .rounded(10)
                .overflow_hidden()
                .shadow(24.0, 6.0, crate::views::card_shadow(is_dark))
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                                ui.text(title.as_str()).text_size(14.5).font_semibold();
                                if let Some(sub) = subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
                                    ui.text(sub).text_size(11.5).muted();
                                }
                            });
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button("关闭")
                                    .icon(IconName::Close)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("关闭弹窗 {title}"))
                                    .tooltip("关闭")
                                    .clicked()
                                {
                                    close_clicked = true;
                                }
                            });
                        });
                    ui.separator();
                    ui.scroll()
                        .w_fill()
                        .min_w(0)
                        .max_h(body_max_h)
                        .scrollbar_gutter()
                        .children(|ui| {
                            ui.column().w_fill().min_w(0).gap(10).children(|ui| {
                                for (i, child) in body.iter().enumerate() {
                                    let sub = mix_node_hash(path_hash, TAG_DIALOG_BODY, i);
                                    ui.key(("pdlg_b", id.as_str(), sub), |ui| {
                                        render_node(
                                            rctx, sub, true, child, page_state, ui, out_action,
                                        );
                                    });
                                }
                            });
                        });
                    if !footer.is_empty() {
                        ui.separator();
                        let footer_nodes: &[PluginUiNode] = match footer.as_slice() {
                            [PluginUiNode::Row { children, .. }] => children.as_slice(),
                            other => other,
                        };
                        let has_spacer = footer_nodes
                            .iter()
                            .any(|n| matches!(n, PluginUiNode::Spacer));
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .when(!has_spacer, |r| r.justify_end())
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                for (i, child) in footer_nodes.iter().enumerate() {
                                    let sub = mix_node_hash(path_hash, TAG_DIALOG_FOOTER, i);
                                    ui.key(("pdlg_f", id.as_str(), sub), |ui| {
                                        render_node(
                                            rctx, sub, true, child, page_state, ui, out_action,
                                        );
                                    });
                                }
                            });
                    }
                });

            let child_popup_active = page_state.popup_guard.overlay_open_this_frame
                || page_state.popup_guard.native_popup_armed;
            page_state.popup_guard.overlay_open_this_frame = outer_overlay_before || true;
            let esc_pressed = !just_opened && !child_popup_active && ui.take_key(cpui::Key::Escape);
            let dismiss_reason = if close_clicked {
                Some("dismiss")
            } else if esc_pressed {
                Some("escape")
            } else if scrim_clicked {
                Some("outside")
            } else {
                None
            };
            if let Some(reason) = dismiss_reason {
                page_state.popup_guard.native_popup_armed = false;
                if let Some(track) = page_state.overlays.get_mut(&track_key) {
                    track.host_open = false;
                    track.dismissed_at_seq = Some(cur_seq);
                }
                if let Some(ev) = close_event.as_deref().filter(|s| !s.trim().is_empty())
                    && out_action.is_none()
                {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: serde_json::json!({
                            "id": id,
                            "open": false,
                            "reason": reason,
                        }),
                    });
                }
            }
        }
        PluginUiNode::Diff {
            title,
            left_title,
            right_title,
            left,
            right,
            max_height,
        } => {
            render_plugin_diff_node(
                plugin_id,
                path_hash,
                page_state.page_render_seq,
                title.as_deref(),
                left_title.as_deref(),
                right_title.as_deref(),
                left,
                right,
                *max_height,
                is_dark,
                ui,
            );
        }
        PluginUiNode::Tree {
            id,
            items,
            selected_id,
            select_event,
            max_height,
        } => {
            render_plugin_tree_node(
                plugin_id,
                id,
                items,
                selected_id.as_deref(),
                select_event.as_deref(),
                *max_height,
                page_state,
                is_dark,
                ui,
                out_action,
            );
        }
        PluginUiNode::BarChart {
            title,
            items,
            max,
            show_values,
        } => {
            render_plugin_bar_chart_node(
                plugin_id,
                path_hash,
                title.as_deref(),
                items,
                *max,
                *show_values,
                is_dark,
                ui,
                out_action,
            );
        }
        PluginUiNode::Drawer { .. } => {
            let scoped = is_scoped_drawer(node);
            let target_rect = if scoped {
                let r = page_state.last_page_rect;
                if r.w > 1.0 && r.h > 1.0 {
                    r
                } else {
                    let (win_w, win_h) = ui.window_size();
                    cpui::Rect::new(
                        0.0,
                        0.0,
                        if win_w > 100.0 { win_w } else { 1280.0 },
                        if win_h > 100.0 { win_h } else { 800.0 },
                    )
                }
            } else {
                let (win_w, win_h) = ui.window_size();
                cpui::Rect::new(
                    0.0,
                    0.0,
                    if win_w > 100.0 { win_w } else { 1280.0 },
                    if win_h > 100.0 { win_h } else { 800.0 },
                )
            };
            render_scoped_drawer(
                rctx,
                path_hash,
                node,
                None,
                target_rect,
                false,
                page_state,
                ui,
                out_action,
            );
        }
        PluginUiNode::Dropdown {
            id,
            label,
            variant,
            icon,
            icon_only,
            disabled,
            tooltip,
            items,
        } => {
            let mut btn = ui.button(label.as_str()).small();
            if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                btn = btn.icon(ic);
            } else if *icon_only {
                btn = btn.icon(IconName::More);
            }
            if *icon_only {
                let tip = tooltip
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(label.as_str());
                btn = btn.icon_only().tooltip(tip);
            } else if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                btn = btn.tooltip(tip);
            }
            btn = btn.disabled(*disabled);
            let resp = match variant {
                PluginUiButtonVariant::Primary => btn.primary().response(),
                PluginUiButtonVariant::Outline => btn.outline().response(),
                PluginUiButtonVariant::Ghost => btn.ghost().response(),
                PluginUiButtonVariant::Danger => btn.danger().response(),
            };
            if !*disabled && !items.is_empty() {
                ui.key(("pdrop", id.as_str(), path_hash), |ui| {
                    ui.dropdown_menu(&resp).children(|ui| {
                        mark_page_overlay_open(page_state);
                        render_custom_menu_items(plugin_id, items, 1, ui, out_action);
                    });
                });
            }
        }
        PluginUiNode::Popover {
            id,
            label,
            variant,
            icon,
            icon_only,
            tooltip,
            width,
            side,
            children,
        } => {
            let mut btn = ui.button(label.as_str()).small();
            if let Some(ic) = icon.as_deref().and_then(resolve_plugin_icon) {
                btn = btn.icon(ic);
            } else if *icon_only {
                btn = btn.icon(IconName::More);
            }
            if *icon_only {
                let tip = tooltip
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(label.as_str());
                btn = btn.icon_only().tooltip(tip);
            } else if let Some(tip) = tooltip.as_deref().filter(|s| !s.trim().is_empty()) {
                btn = btn.tooltip(tip);
            }
            let resp = match variant {
                PluginUiButtonVariant::Primary => btn.primary().response(),
                PluginUiButtonVariant::Outline => btn.outline().response(),
                PluginUiButtonVariant::Ghost => btn.ghost().response(),
                PluginUiButtonVariant::Danger => btn.danger().response(),
            };
            ui.key(("ppop", id.as_str(), path_hash), |ui| {
                let mut pop = ui.popover(&resp);
                if let Some(s) = *side {
                    pop = pop.side(to_cpui_side(s));
                }
                if let Some(w) = *width {
                    pop = pop.w(w.clamp(140.0, 640.0));
                }
                pop.children(|ui| {
                    mark_page_overlay_open(page_state);
                    ui.column().w_fill().min_w(0).p(6).gap(8).children(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_POPOVER, i);
                            ui.key(("ppop_c", id.as_str(), sub), |ui| {
                                render_node(rctx, sub, true, child, page_state, ui, out_action);
                            });
                        }
                    });
                });
            });
        }
        PluginUiNode::HoverCard {
            id: _,
            trigger,
            width,
            side,
            children,
        } => {
            let (_, resp) = ui.row().gap(4).items_center().children_with_response(|ui| {
                for (i, child) in trigger.iter().enumerate() {
                    let sub = mix_node_hash(path_hash, TAG_HOVER_TRIGGER, i);
                    ui.key(("phov_t", sub), |ui| {
                        render_node(rctx, sub, in_centered_scroll, child, page_state, ui, out_action);
                    });
                }
            });
            let mut hc = ui.hover_card(&resp);
            if let Some(s) = *side {
                hc = hc.side(to_cpui_side(s));
            }
            let card_w = width.unwrap_or(280.0).clamp(140.0, 560.0);
            hc.children(|ui| {
                ui.column()
                    .w(card_w)
                    .min_w(0)
                    .p(8)
                    .gap(6)
                    .children(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_HOVER_BODY, i);
                            ui.key(("phov_b", sub), |ui| {
                                render_node(rctx, sub, true, child, page_state, ui, out_action);
                            });
                        }
                    });
            });
        }
        PluginUiNode::Accordion {
            id,
            multiple,
            active,
            items,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            if items.is_empty() {
                return;
            }
            if *multiple {
                let mut open_ids: Vec<String> = match page_state.values.get(id) {
                    Some(serde_json::Value::Array(arr)) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                    Some(serde_json::Value::String(s)) if !s.is_empty() => vec![s.clone()],
                    Some(serde_json::Value::Null) => Vec::new(),
                    _ => active
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| vec![s.to_owned()])
                        .unwrap_or_default(),
                };
                let mut toggled_id: Option<String> = None;
                ui.key(("pacc_m", id.as_str(), path_hash), |ui| {
                    ui.column()
                        .w_fill()
                        .min_w(0)
                        .rounded(8)
                        .bg(t.background)
                        .border(1, t.border)
                        .children(|ui| {
                            for (idx, it) in items.iter().enumerate() {
                                if idx > 0 {
                                    ui.separator();
                                }
                                let is_open = open_ids.iter().any(|x| x == &it.id);
                                ui.key(("pacc_mi", id.as_str(), it.id.as_str(), idx), |ui| {
                                    ui.column().w_fill().min_w(0).px(10).py(6).children(|ui| {
                                        let (_, hdr_resp) = ui
                                            .row()
                                            .w_fill()
                                            .min_w(0)
                                            .gap(6)
                                            .py(2)
                                            .items_center()
                                            .children_with_response(|ui| {
                                                ui.icon(if is_open {
                                                    IconName::ChevronDown
                                                } else {
                                                    IconName::ChevronRight
                                                })
                                                .size(13)
                                                .text_color(t.muted_foreground);
                                                ui.text(it.title.as_str())
                                                    .text_size(12.5)
                                                    .font_semibold()
                                                    .truncate();
                                                if let Some(b) = it
                                                    .badge
                                                    .as_deref()
                                                    .filter(|b| !b.is_empty())
                                                {
                                                    ui.badge(b).tone(Tone::Neutral);
                                                }
                                            });
                                        if hdr_resp.clicked() {
                                            toggled_id = Some(it.id.clone());
                                        }
                                        if is_open {
                                            ui.column()
                                                .w_fill()
                                                .min_w(0)
                                                .pt(6)
                                                .pb(4)
                                                .gap(8)
                                                .children(|ui| {
                                                    for (ci, child) in
                                                        it.children.iter().enumerate()
                                                    {
                                                        let sub = mix_node_hash(
                                                            mix_node_hash(
                                                                path_hash,
                                                                TAG_ACCORDION,
                                                                idx,
                                                            ),
                                                            TAG_ACCORDION,
                                                            ci,
                                                        );
                                                        ui.key(("pacc_c", id.as_str(), sub), |ui| {
                                                            render_node(
                                                                rctx,
                                                                sub,
                                                                in_centered_scroll,
                                                                child,
                                                                page_state,
                                                                ui,
                                                                out_action,
                                                            );
                                                        });
                                                    }
                                                });
                                        }
                                    });
                                });
                            }
                        });
                });
                if let Some(tid) = toggled_id {
                    if let Some(pos) = open_ids.iter().position(|x| x == &tid) {
                        open_ids.remove(pos);
                    } else {
                        open_ids.push(tid);
                    }
                    let next_val = serde_json::json!(open_ids);
                    page_state.values.insert(id.clone(), next_val.clone());
                    if let Some(ev) = event
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .or(eff_state_key.map(|_| id.as_str()))
                    {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev.to_owned(),
                            payload: build_control_event_payload(id, next_val, eff_state_key),
                        });
                    }
                }
            } else {
                let current_active_id = match page_state.values.get(id) {
                    Some(v) => v.as_str(),
                    None => active.as_deref(),
                };
                let mut open_idx = current_active_id
                    .and_then(|cur| items.iter().position(|it| it.id == cur));
                let before_idx = open_idx;
                ui.key(("pacc_s", id.as_str(), path_hash), |ui| {
                    ui.accordion().value(&mut open_idx).children(|acc| {
                        for (idx, it) in items.iter().enumerate() {
                            let label = match it.badge.as_deref().filter(|b| !b.is_empty()) {
                                Some(b) => format!("{} ({b})", it.title),
                                None => it.title.clone(),
                            };
                            acc.item(label.as_str()).children(|ui| {
                                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                                    for (ci, child) in it.children.iter().enumerate() {
                                        let sub = mix_node_hash(
                                            mix_node_hash(path_hash, TAG_ACCORDION, idx),
                                            TAG_ACCORDION,
                                            ci,
                                        );
                                        ui.key(("pacc_sc", id.as_str(), sub), |ui| {
                                            render_node(
                                                rctx,
                                                sub,
                                                in_centered_scroll,
                                                child,
                                                page_state,
                                                ui,
                                                out_action,
                                            );
                                        });
                                    }
                                });
                            });
                        }
                    });
                });
                if open_idx != before_idx {
                    let next_val = open_idx
                        .and_then(|i| items.get(i))
                        .map(|it| serde_json::Value::String(it.id.clone()))
                        .unwrap_or(serde_json::Value::Null);
                    page_state.values.insert(id.clone(), next_val.clone());
                    if let Some(ev) = event.as_deref().filter(|s| !s.trim().is_empty())
                        .or(eff_state_key.map(|_| id.as_str()))
                    {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev.to_owned(),
                            payload: build_control_event_payload(id, next_val, eff_state_key),
                        });
                    }
                }
            }
        }
        PluginUiNode::Breadcrumb { id, items, event } => {
            if items.is_empty() {
                return;
            }
            let last = items.len().saturating_sub(1);
            let mut clicked_item: Option<(usize, String, serde_json::Value)> = None;
            ui.breadcrumb().children(|b| {
                for (idx, it) in items.iter().enumerate() {
                    let mut el = if idx == last {
                        b.current(it.label.as_str())
                    } else {
                        b.item(it.label.as_str())
                    };
                    if let Some(ic) = it.icon.as_deref().and_then(resolve_plugin_icon) {
                        el = el.icon(ic);
                    }
                    if el.clicked() && idx < last {
                        let ev = it
                            .event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| event.as_deref().filter(|s| !s.trim().is_empty()))
                            .or(id.as_deref())
                            .unwrap_or("breadcrumb")
                            .to_owned();
                        let payload = if it.payload.is_null() {
                            serde_json::json!({ "index": idx, "label": it.label })
                        } else {
                            it.payload.clone()
                        };
                        clicked_item = Some((idx, ev, payload));
                    }
                }
            });
            if let Some((_, ev, payload)) = clicked_item {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload,
                });
            }
        }
        PluginUiNode::Pagination {
            id,
            page,
            pages,
            siblings,
            simple,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let total_pages = (*pages).max(1);
            let cur_one = page_state
                .values
                .get(id)
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(*page)
                .clamp(1, total_pages);
            // `cpui::Pagination` is 0-based while the plugin SDK uses 1-based page numbers.
            let mut cur_zero = cur_one.saturating_sub(1);
            let before_zero = cur_zero;
            let mut pg = ui.pagination(&mut cur_zero, total_pages);
            if let Some(sib) = *siblings {
                pg = pg.siblings(sib.clamp(0, 4));
            }
            if *simple {
                pg = pg.simple();
            }
            let changed = pg.changed();
            if changed && cur_zero != before_zero {
                let next_one = (cur_zero + 1).clamp(1, total_pages);
                let val = serde_json::json!(next_one);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                let mut payload = build_control_event_payload(id, val, eff_state_key);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("page".to_owned(), serde_json::json!(next_one));
                }
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload,
                });
            }
        }
        PluginUiNode::Steps {
            current,
            vertical,
            items,
        } => {
            if items.is_empty() {
                return;
            }
            let mut st = ui.steps(*current);
            if *vertical {
                st = st.vertical();
            }
            st.children(|s| {
                for it in items {
                    let mut el = s.item(it.title.as_str());
                    if let Some(desc) = it.description.as_deref().filter(|d| !d.trim().is_empty()) {
                        el = el.description(desc);
                    }
                    if let Some(ic) = it.icon.as_deref().and_then(resolve_plugin_icon) {
                        el = el.icon(ic);
                    }
                    if it.failed {
                        el = el.failed(true);
                    }
                    let _ = el;
                }
            });
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn render_node_controls_b(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    _in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let _is_dark = t.is_dark();
    let plugin_id = rctx.plugin_id;

    match node {
        PluginUiNode::NumberInput {
            id,
            label,
            value,
            min,
            max,
            step,
            decimals,
            no_steppers,
            width,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let (lo, hi) = if min <= max { (*min, *max) } else { (*max, *min) };
            let mut cur = page_state
                .values
                .get(id)
                .and_then(|v| v.as_f64())
                .unwrap_or(*value)
                .clamp(lo, hi);
            let before = cur;
            let mut changed = false;
            let mut col = ui.column().min_w(0).gap(4);
            if width.is_none() {
                col = col.w_fill();
            } else {
                col = col.items_start();
            }
            col.children(|ui| {
                    if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                        ui.text(lbl).text_size(12.0).muted();
                    }
                    let mut ni = ui
                        .number_input(&mut cur, lo..=hi)
                        .small()
                        .aria_label(label.as_deref().unwrap_or(id.as_str()));
                    if let Some(st) = *step
                        && st.is_finite()
                        && st > 0.0
                    {
                        ni = ni.step(st);
                    }
                    if let Some(dec) = *decimals {
                        ni = ni.decimals(dec.min(8));
                    }
                    if *no_steppers {
                        ni = ni.no_steppers();
                    }
                    if let Some(w) = *width {
                        ni = ni.w(w.clamp(60.0, 600.0));
                    } else {
                        ni = ni.w_fill();
                    }
                    if ni.changed() {
                        changed = true;
                    }
                });
            if changed && (cur - before).abs() > f64::EPSILON {
                let val = serde_json::json!(cur);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload: build_control_event_payload(id, val, eff_state_key),
                });
            }
        }
        PluginUiNode::Combobox {
            id,
            label,
            value,
            values,
            multiple,
            options,
            placeholder,
            width,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let pairs: Vec<(String, String)> = options
                .iter()
                .map(|o| (o.value.clone(), o.label.clone()))
                .collect();
            let mut col = ui.column().min_w(0).gap(4);
            if width.is_none() {
                col = col.w_fill();
            }
            col.children(|ui| {
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
                if *multiple {
                    let mut cur_vals: Vec<String> = page_state
                        .values
                        .get(id)
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_else(|| values.clone());
                    let mut cb = ui
                        .multi_combobox(&mut cur_vals, &pairs)
                        .small()
                        .aria_label(label.as_deref().unwrap_or(id.as_str()));
                    if let Some(ph) = placeholder.as_deref() {
                        cb = cb.placeholder(ph);
                    }
                    if let Some(w) = *width {
                        cb = cb.w(w.clamp(100.0, 640.0));
                    } else {
                        cb = cb.w_fill();
                    }
                    let cb_resp = cb.response();
                    if cb_resp.pressed() || cb_resp.clicked() || cb_resp.changed() {
                        arm_native_popup_guard(page_state);
                    }
                    if cb_resp.changed() {
                        let val = serde_json::json!(cur_vals);
                        page_state.values.insert(id.clone(), val.clone());
                        let ev = event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(id.as_str())
                            .to_owned();
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev,
                            payload: build_control_event_payload(id, val, eff_state_key),
                        });
                    }
                } else {
                    let mut cur_val = match page_state.values.get(id) {
                        Some(v) => v.as_str().unwrap_or_default().to_owned(),
                        None => value.clone().unwrap_or_default(),
                    };
                    let mut cb = ui
                        .combobox(&mut cur_val, &pairs)
                        .small()
                        .aria_label(label.as_deref().unwrap_or(id.as_str()));
                    if let Some(ph) = placeholder.as_deref() {
                        cb = cb.placeholder(ph);
                    }
                    if let Some(w) = *width {
                        cb = cb.w(w.clamp(100.0, 640.0));
                    } else {
                        cb = cb.w_fill();
                    }
                    let cb_resp = cb.response();
                    if cb_resp.pressed() || cb_resp.clicked() {
                        arm_native_popup_guard(page_state);
                    }
                    if cb_resp.changed() {
                        let val = serde_json::Value::String(cur_val);
                        page_state.values.insert(id.clone(), val.clone());
                        let ev = event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(id.as_str())
                            .to_owned();
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev,
                            payload: build_control_event_payload(id, val, eff_state_key),
                        });
                    }
                }
            });
        }
        PluginUiNode::ToggleGroup {
            id,
            label,
            value,
            values,
            multiple,
            outline,
            options,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            ui.column().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
                if *multiple {
                    let mut cur_vals: Vec<String> = page_state
                        .values
                        .get(id)
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_else(|| values.clone());
                    let mut grp = ui.multi_toggle_group(&mut cur_vals).small();
                    if *outline {
                        grp = grp.outline();
                    }
                    let changed = grp.children(|g| {
                        for opt in options {
                            let mut item = g.item(opt.value.clone(), opt.label.as_str());
                            if let Some(ic) = opt.icon.as_deref().and_then(resolve_plugin_icon) {
                                item = item.icon(ic);
                            }
                            if opt.icon_only {
                                item = item.icon_only();
                            }
                            let _ = item;
                        }
                    });
                    if changed {
                        let val = serde_json::json!(cur_vals);
                        page_state.values.insert(id.clone(), val.clone());
                        let ev = event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(id.as_str())
                            .to_owned();
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev,
                            payload: build_control_event_payload(id, val, eff_state_key),
                        });
                    }
                } else {
                    let mut cur_val: Option<String> = match page_state.values.get(id) {
                        Some(v) => v.as_str().map(str::to_owned),
                        None => value.clone(),
                    };
                    let mut grp = ui.toggle_group(&mut cur_val).small();
                    if *outline {
                        grp = grp.outline();
                    }
                    let changed = grp.children(|g| {
                        for opt in options {
                            let mut item = g.item(opt.value.clone(), opt.label.as_str());
                            if let Some(ic) = opt.icon.as_deref().and_then(resolve_plugin_icon) {
                                item = item.icon(ic);
                            }
                            if opt.icon_only {
                                item = item.icon_only();
                            }
                            let _ = item;
                        }
                    });
                    if changed {
                        let val = cur_val
                            .map(serde_json::Value::String)
                            .unwrap_or(serde_json::Value::Null);
                        page_state.values.insert(id.clone(), val.clone());
                        let ev = event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(id.as_str())
                            .to_owned();
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev,
                            payload: build_control_event_payload(id, val, eff_state_key),
                        });
                    }
                }
            });
        }
        PluginUiNode::RangeSlider {
            id,
            label,
            low,
            high,
            min,
            max,
            step,
            suffix,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let (lo_bound, hi_bound) = if min <= max { (*min, *max) } else { (*max, *min) };
            let (mut cur_low, mut cur_high) = page_state
                .values
                .get(id)
                .and_then(|v| {
                    if let Some(arr) = v.as_array()
                        && arr.len() >= 2
                    {
                        Some((arr[0].as_f64()?, arr[1].as_f64()?))
                    } else {
                        Some((v.get("low")?.as_f64()?, v.get("high")?.as_f64()?))
                    }
                })
                .unwrap_or((*low, *high));
            cur_low = cur_low.clamp(lo_bound, hi_bound);
            cur_high = cur_high.clamp(cur_low, hi_bound);
            let before = (cur_low, cur_high);
            let mut changed = false;
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                        ui.text(lbl).text_size(12.0).muted();
                    }
                    let suf = suffix.as_deref().unwrap_or("");
                    let lo_s = if cur_low.fract().abs() < 1e-6 {
                        format!("{cur_low:.0}{suf}")
                    } else {
                        format!("{cur_low:.2}{suf}")
                    };
                    let hi_s = if cur_high.fract().abs() < 1e-6 {
                        format!("{cur_high:.0}{suf}")
                    } else {
                        format!("{cur_high:.2}{suf}")
                    };
                    ui.text(format_args!("{lo_s} – {hi_s}"))
                        .text_size(11.5)
                        .mono()
                        .tabular_nums(true)
                        .muted();
                });
                let mut rs = ui
                    .range_slider(&mut cur_low, &mut cur_high, lo_bound..=hi_bound)
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(st) = *step
                    && st.is_finite()
                    && st > 0.0
                {
                    rs = rs.step(st);
                }
                if rs.w_fill().changed() {
                    changed = true;
                }
            });
            if changed
                && ((cur_low - before.0).abs() > f64::EPSILON
                    || (cur_high - before.1).abs() > f64::EPSILON)
            {
                let val = serde_json::json!([cur_low, cur_high]);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload: build_control_event_payload(id, val, eff_state_key),
                });
            }
        }
        PluginUiNode::DatePicker {
            id,
            label,
            value,
            min,
            max,
            placeholder,
            width,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut cur_date = match page_state.values.get(id) {
                Some(v) => v.as_str(),
                None => value.as_deref(),
            }
            .and_then(parse_ymd_date);
            let mut changed = false;
            ui.column().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut dp = ui
                    .date_picker(&mut cur_date)
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(m) = min.as_deref().and_then(parse_ymd_date) {
                    dp = dp.min(m);
                }
                if let Some(m) = max.as_deref().and_then(parse_ymd_date) {
                    dp = dp.max(m);
                }
                if let Some(ph) = placeholder.as_deref() {
                    dp = dp.placeholder(ph);
                }
                if let Some(w) = *width {
                    dp = dp.w(w.clamp(120.0, 420.0));
                }
                let dp_resp = dp.response();
                if dp_resp.pressed() || dp_resp.clicked() {
                    arm_native_popup_guard(page_state);
                }
                if dp_resp.changed() {
                    changed = true;
                }
            });
            if changed {
                let val = cur_date
                    .map(|d| serde_json::Value::String(format_ymd_date(d)))
                    .unwrap_or(serde_json::Value::Null);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload: build_control_event_payload(id, val, eff_state_key),
                });
            }
        }
        PluginUiNode::TimeInput {
            id,
            label,
            value,
            min,
            max,
            step,
            width,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut cur_time = match page_state.values.get(id) {
                Some(v) => v.as_str(),
                None => value.as_deref(),
            }
            .and_then(parse_hm_time);
            let mut changed = false;
            ui.column().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut ti = ui
                    .time_input(&mut cur_time)
                    .small()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(m) = min.as_deref().and_then(parse_hm_time) {
                    ti = ti.min(m);
                }
                if let Some(m) = max.as_deref().and_then(parse_hm_time) {
                    ti = ti.max(m);
                }
                if let Some(st) = *step
                    && st > 0
                {
                    ti = ti.step(st);
                }
                if let Some(w) = *width {
                    ti = ti.w(w.clamp(90.0, 320.0));
                }
                if ti.changed() {
                    changed = true;
                }
            });
            if changed {
                let val = cur_time
                    .map(|tm| serde_json::Value::String(format_hm_time(tm)))
                    .unwrap_or(serde_json::Value::Null);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload: build_control_event_payload(id, val, eff_state_key),
                });
            }
        }
        PluginUiNode::ColorPicker {
            id,
            label,
            value,
            alpha,
            presets,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let raw_hex = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .unwrap_or(value.as_str());
            let mut cur_color = parse_hex_color(raw_hex).unwrap_or(t.accent);
            let preset_colors: Vec<Color> = presets
                .iter()
                .filter_map(|p| parse_hex_color(p))
                .collect();
            let mut changed = false;
            ui.column().min_w(0).gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut cp = ui
                    .color_picker(&mut cur_color)
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if *alpha {
                    cp = cp.alpha();
                }
                if !preset_colors.is_empty() {
                    cp = cp.presets(&preset_colors);
                }
                let cp_resp = cp.response();
                if cp_resp.pressed() || cp_resp.clicked() {
                    arm_native_popup_guard(page_state);
                }
                if cp_resp.changed() {
                    changed = true;
                }
            });
            if changed {
                let hex = format_hex_color(cur_color, *alpha);
                let val = serde_json::Value::String(hex);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload: build_control_event_payload(id, val, eff_state_key),
                });
            }
        }
        PluginUiNode::Image {
            src,
            alt,
            width,
            height,
            radius,
        } => {
            let img_key = Some((src.len(), fast_str_sample_hash(src)));
            let decoded: Option<Bitmap> = ui.local_mut(
                ("pimg", plugin_id, path_hash),
                CachedBitmap::default,
                |cache| {
                    if cache.key != img_key {
                        cache.bitmap = decode_data_url_bitmap(src);
                        cache.key = img_key;
                    }
                    cache.bitmap.clone()
                },
            );
            if let Some(bmp) = decoded {
                let (bw, bh) = bmp.size();
                let (img_w, img_h) = match (*width, *height) {
                    (Some(w), Some(h)) => (w.clamp(16.0, 1200.0), h.clamp(16.0, 900.0)),
                    (Some(w), None) => {
                        let w = w.clamp(16.0, 1200.0);
                        let h = if bw > 0 {
                            (w * (bh as f32 / bw as f32)).clamp(16.0, 900.0)
                        } else {
                            w
                        };
                        (w, h)
                    }
                    (None, Some(h)) => {
                        let h = h.clamp(16.0, 900.0);
                        let w = if bh > 0 {
                            (h * (bw as f32 / bh as f32)).clamp(16.0, 1200.0)
                        } else {
                            h
                        };
                        (w, h)
                    }
                    (None, None) => {
                        let w = (bw as f32).clamp(16.0, 640.0);
                        let h = if bw > 0 {
                            (w * (bh as f32 / bw as f32)).clamp(16.0, 480.0)
                        } else {
                            120.0
                        };
                        (w, h)
                    }
                };
                let render_img = |ui: &mut Ui<'_>| {
                    let mut img = ui.image(&bmp).size(img_w, img_h);
                    if let Some(a) = alt.as_deref() {
                        img = img.alt(a);
                    }
                    let _ = img;
                };
                if let Some(rad) = radius.filter(|r| r.is_finite() && *r > 0.0) {
                    ui.row()
                        .w(img_w)
                        .h(img_h)
                        .rounded(rad.clamp(0.0, 32.0))
                        .overflow_hidden()
                        .children(render_img);
                } else {
                    render_img(ui);
                }
            } else {
                ui.row()
                    .px(10)
                    .py(8)
                    .gap(6)
                    .items_center()
                    .rounded(6)
                    .border(1, t.border)
                    .children(|ui| {
                        ui.icon(IconName::File).size(13).text_color(t.muted_foreground);
                        ui.text(alt.as_deref().unwrap_or("图片仅支持 data:image/{png,jpeg,webp};base64,..."))
                            .text_size(11.5)
                            .muted();
                    });
            }
        }
        PluginUiNode::Spinner { label, size } => {
            ui.row().gap(6).items_center().children(|ui| {
                let mut sp = ui.spinner();
                if let Some(sz) = size.filter(|s| s.is_finite() && *s > 0.0) {
                    sp = sp.size(sz.clamp(10.0, 64.0));
                }
                drop(sp);
                if let Some(lbl) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(lbl).text_size(12.0).muted();
                }
            });
        }
        PluginUiNode::Skeleton {
            width,
            height,
            radius,
            lines,
        } => {
            let line_count = lines.unwrap_or(1).clamp(1, 12);
            let h = height.unwrap_or(16.0).clamp(6.0, 400.0);
            let r = radius.unwrap_or(6.0).clamp(0.0, 24.0);
            if line_count == 1 {
                let mut sk = ui.skeleton().h(h).rounded(r);
                if let Some(w) = *width {
                    sk = sk.w(w.clamp(12.0, 1200.0));
                } else {
                    sk = sk.w_fill();
                }
                sk.children(|_| {});
            } else {
                ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                    for i in 0..line_count {
                        let mut sk = ui.skeleton().h(h).rounded(r);
                        if i + 1 == line_count && width.is_none() {
                            sk = sk.w_fill().max_w(180);
                        } else if let Some(w) = *width {
                            sk = sk.w(w.clamp(12.0, 1200.0));
                        } else {
                            sk = sk.w_fill();
                        }
                        sk.children(|_| {});
                    }
                });
            }
        }
        PluginUiNode::Kbd { keys } => {
            ui.row().gap(4).items_center().children(|ui| {
                for k in keys {
                    if !k.trim().is_empty() {
                        ui.kbd(k.as_str());
                    }
                }
            });
        }
        PluginUiNode::Avatar {
            name,
            src,
            size,
            tone,
        } => {
            let decoded = src.as_deref().and_then(|s| {
                let av_key = Some((s.len(), fast_str_sample_hash(s)));
                ui.local_mut(
                    ("pavt", plugin_id, path_hash),
                    CachedBitmap::default,
                    |cache| {
                        if cache.key != av_key {
                            cache.bitmap = decode_data_url_bitmap(s);
                            cache.key = av_key;
                        }
                        cache.bitmap.clone()
                    },
                )
            });
            let av_bg = (*tone != PluginUiTone::Default).then(|| tone_color(*tone, ui));
            let mut av = ui.avatar(name.as_str());
            if let Some(sz) = *size {
                av = av.size(sz.clamp(16.0, 96.0));
            }
            if let Some(bg) = av_bg {
                av = av.bg(bg);
            }
            if let Some(ref bmp) = decoded {
                av = av.image(bmp);
            }
            let _ = av;
        }
        PluginUiNode::Reorderable {
            id,
            direction,
            gap,
            items,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            // Apply any persisted local order from `page_state.values` so reordering survives
            // intermediate frames before async plugin re-render returns.
            let mut working: Vec<usize> = if let Some(saved_ids) = page_state
                .values
                .get(id)
                .and_then(|v| v.as_array())
            {
                let mut used = vec![false; items.len()];
                let mut ordered = Vec::with_capacity(items.len());
                for sv in saved_ids {
                    if let Some(sid) = sv.as_str()
                        && let Some((pos, _)) = items
                            .iter()
                            .enumerate()
                            .find(|(idx, it)| !used[*idx] && it.id == sid)
                    {
                        used[pos] = true;
                        ordered.push(pos);
                    }
                }
                for (idx, flag) in used.iter().enumerate() {
                    if !*flag {
                        ordered.push(idx);
                    }
                }
                ordered
            } else {
                (0..items.len()).collect()
            };
            // Precompute per-index duplicate occurrence so duplicate `it.id` values never panic
            // `cpui::reorderable` in debug builds.
            let mut occ_counts: HashMap<&str, usize> = HashMap::with_capacity(items.len());
            let unique_keys: Vec<String> = items
                .iter()
                .map(|it| {
                    let slot = occ_counts.entry(it.id.as_str()).or_insert(0);
                    let occ = *slot;
                    *slot += 1;
                    if occ == 0 {
                        it.id.clone()
                    } else {
                        format!("{}#{}", it.id, occ)
                    }
                })
                .collect();
            let is_row_dir = matches!(direction, PluginUiBoxDirection::Row);
            let mut reord = ui.reorderable(&mut working, |idx| unique_keys[*idx].clone());
            if is_row_dir {
                reord = reord.row();
            } else {
                reord = reord.w_fill();
            }
            if let Some(g) = *gap {
                reord = reord.gap(g.clamp(0.0, 32.0));
            }
            let moved = reord.show(|ui, idx, _handle| {
                let it = &items[*idx];
                let mut row = ui
                    .row()
                    .min_w(0)
                    .px(10)
                    .py(7)
                    .gap(8)
                    .items_center()
                    .rounded(7)
                    .bg(t.background)
                    .border(1, t.border);
                if !is_row_dir {
                    row = row.w_fill();
                }
                row.children(|ui| {
                    ui.icon(IconName::More)
                        .size(12)
                        .text_color(t.muted_foreground);
                    if !it.children.is_empty() {
                        ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                            for (ci, child) in it.children.iter().enumerate() {
                                let sub = mix_node_hash(
                                    mix_node_hash(path_hash, TAG_REORDER, *idx),
                                    TAG_REORDER,
                                    ci,
                                );
                                ui.key(("preord_c", id.as_str(), unique_keys[*idx].as_str(), ci), |ui| {
                                    render_node(
                                        rctx,
                                        sub,
                                        true,
                                        child,
                                        page_state,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                    } else {
                        let mut lbl = ui
                            .text(it.label.as_deref().unwrap_or(it.id.as_str()))
                            .text_size(12.5)
                            .truncate();
                        if !is_row_dir {
                            lbl = lbl.w_fill();
                        }
                        drop(lbl);
                    }
                });
            });
            if let Some((from, to)) = moved {
                let new_ids: Vec<String> = working
                    .iter()
                    .map(|&i| items[i].id.clone())
                    .collect();
                let val = serde_json::json!(new_ids);
                page_state.values.insert(id.clone(), val.clone());
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str())
                    .to_owned();
                let mut payload = build_control_event_payload(id, val, eff_state_key);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("from".to_owned(), serde_json::json!(from));
                    obj.insert("to".to_owned(), serde_json::json!(to));
                    obj.insert("order".to_owned(), serde_json::json!(new_ids));
                }
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev,
                    payload,
                });
            }
        }
        _ => {}
    }
}

fn attach_container_tooltip(ui: &mut Ui<'_>, resp: &cpui::Response, tooltip: Option<&str>) {
    if let Some(tip) = tooltip.map(str::trim).filter(|s| !s.is_empty()) {
        let t = ui.theme();
        ui.hover_card(resp).side(Side::Bottom).children(|ui| {
            ui.column()
                .max_w(320)
                .px(8)
                .py(5)
                .bg(t.background)
                .children(|ui| {
                    ui.text(tip).text_size(11.5);
                });
        });
    }
}

fn table_row_plain_map(
    cells: &HashMap<String, PluginUiCellValue>,
) -> HashMap<String, String> {
    cells
        .iter()
        .map(|(k, v)| (k.clone(), v.plain_text()))
        .collect()
}

const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;

fn render_highlighted_code_block(
    ui: &mut Ui<'_>,
    path_hash: u64,
    code: &str,
    syn_lang: SyntaxLang,
    is_dark: bool,
) {
    let content_fp = fast_str_sample_hash(code);
    let cache_key = Some((path_hash, code.len(), content_fp, syn_lang));
    let cached_spans = ui.local_mut(
        ("pcode_hl", path_hash),
        CachedHighlightedCode::default,
        |cache| {
            if cache.key != cache_key {
                let mut built = Vec::new();
                for line in code.split('\n') {
                    let mut spans = Vec::<HighlightSpan>::new();
                    if !line.is_empty() && line.len() <= MAX_HIGHLIGHT_LINE_BYTES {
                        highlight_line(syn_lang, line, &mut spans);
                    }
                    built.push(spans);
                }
                cache.line_spans = Arc::new(built);
                cache.key = cache_key;
            }
            Arc::clone(&cache.line_spans)
        },
    );

    ui.column().w_fill().min_w(0).px(10).py(8).children(|ui| {
        ui.rich_text::<()>(|rt| {
            for (line_idx, line) in code.split('\n').enumerate() {
                if line_idx > 0 {
                    rt.text("\n").mono();
                }
                if line.is_empty() {
                    continue;
                }
                let spans = cached_spans
                    .get(line_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut cursor = 0usize;
                for span in spans {
                    let s = span.range.start.min(line.len());
                    let e = span.range.end.min(line.len());
                    if s > cursor {
                        rt.text(&line[cursor..s]).mono();
                    }
                    if e > s {
                        let (color, italic) = token_style(span.kind, is_dark);
                        let run = rt.text(&line[s..e]).mono().text_color(color);
                        if italic {
                            run.italic();
                        }
                    }
                    cursor = cursor.max(e);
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
}

#[allow(clippy::too_many_arguments)]
fn render_http_view_node(
    rctx: PageRenderCtx<'_>,
    path_hash: u64,
    id: Option<&str>,
    title: Option<&str>,
    raw: Option<&str>,
    method: Option<&str>,
    path: Option<&str>,
    status: Option<u16>,
    headers: &HashMap<String, serde_json::Value>,
    body: Option<&str>,
    default_mode: PluginUiHttpMode,
    max_height: Option<f32>,
    context_menu: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    page_state: &mut PluginPageState,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let header_bg = if is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xf0f2f6)
    };
    let body_bg = if is_dark {
        Color::hex(0x161a22)
    } else {
        Color::hex(0xf7f8fb)
    };

    let mut fallback_key_buf = [0u8; 32];
    let view_key: &str = match id {
        Some(s) => s,
        None => format_hex_prefixed(b"http_", path_hash, &mut fallback_key_buf),
    };
    let stored_mode = page_state.http_modes.get(view_key).copied();
    let mut mode = stored_mode.unwrap_or(default_mode);

    let raw_non_empty = raw.filter(|s| !s.is_empty());
    let synthesized_raw_arc: Option<Arc<String>> = if raw_non_empty.is_some() {
        None
    } else {
        let raw_key = (
            page_state.page_render_seq,
            headers.len(),
            body.map_or(0, str::len),
            status,
        );
        Some(ui.local_mut(
            ("phttp_synth", rctx.plugin_id, path_hash),
            CachedHttpViewSynth::default,
            |cache| {
                if cache.raw_key != Some(raw_key) || cache.synthesized_raw.is_none() {
                    let flat_headers = flatten_json_headers(headers);
                    let mut s = String::new();
                    if let Some(st) = status {
                        use std::fmt::Write;
                        let _ = writeln!(s, "HTTP/1.1 {st}");
                    } else if method.is_some() || path.is_some() {
                        use std::fmt::Write;
                        let _ = writeln!(
                            s,
                            "{} {} HTTP/1.1",
                            method.unwrap_or("GET"),
                            path.unwrap_or("/")
                        );
                    }
                    for (k, v) in &flat_headers {
                        s.push_str(k);
                        s.push_str(": ");
                        s.push_str(v);
                        s.push('\n');
                    }
                    if let Some(b) = body.filter(|b| !b.is_empty()) {
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s.push_str(b);
                    }
                    cache.synthesized_raw = Some(Arc::new(s));
                    cache.raw_key = Some(raw_key);
                }
                Arc::clone(
                    cache
                        .synthesized_raw
                        .as_ref()
                        .expect("synthesized_raw initialized"),
                )
            },
        ))
    };
    let raw_text: &str = match (raw_non_empty, synthesized_raw_arc.as_deref()) {
        (Some(r), _) => r,
        (None, Some(s)) => s.as_str(),
        (None, None) => "",
    };

    let has_json_headers = if mode == PluginUiHttpMode::Raw {
        false
    } else {
        has_non_null_json_headers(headers)
    };
    let body_str: &str = if mode == PluginUiHttpMode::Pretty {
        if !has_json_headers && raw.is_some() {
            raw_text
                .split_once("\r\n\r\n")
                .or_else(|| raw_text.split_once("\n\n"))
                .map(|(_, b)| b)
                .unwrap_or("")
        } else {
            body.unwrap_or("")
        }
    } else {
        ""
    };

    let parsed_headers: Option<Arc<Vec<(String, String)>>> = if mode == PluginUiHttpMode::Headers {
        let headers_key = (
            page_state.page_render_seq,
            headers.len(),
            raw.map_or(0, str::len),
        );
        Some(ui.local_mut(
            ("phttp_synth", rctx.plugin_id, path_hash),
            CachedHttpViewSynth::default,
            |cache| {
                if cache.headers_key != Some(headers_key) {
                    let pairs = if !has_json_headers && raw.is_some() {
                        let head = raw_text
                            .split_once("\r\n\r\n")
                            .or_else(|| raw_text.split_once("\n\n"))
                            .map(|(h, _)| h)
                            .unwrap_or(raw_text);
                        head.lines()
                            .skip(1)
                            .filter_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                Some((k.trim().to_owned(), v.trim().to_owned()))
                            })
                            .collect()
                    } else {
                        flatten_json_headers(headers)
                    };
                    cache.parsed_headers = Arc::new(pairs);
                    cache.headers_key = Some(headers_key);
                }
                Arc::clone(&cache.parsed_headers)
            },
        ))
    } else {
        None
    };

    // Cache Pretty JSON formatting per `(plugin_id, path_hash)` so large JSON HTTP bodies are
    // not re-parsed & re-serialized up to 4x per frame.
    let cached_pretty: Option<Arc<String>> = if mode == PluginUiHttpMode::Pretty {
        let trimmed = body_str.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            let key = (trimmed.len(), fast_str_sample_hash(trimmed));
            let mut out = None;
            ui.local_mut(
                ("phttp_pretty", rctx.plugin_id, path_hash),
                CachedHttpPretty::default,
                |cache| {
                    if cache.key != key {
                        cache.pretty = serde_json::from_str::<serde_json::Value>(trimmed)
                            .ok()
                            .and_then(|v| serde_json::to_string_pretty(&v).ok())
                            .map(Arc::new);
                        cache.key = key;
                    }
                    out = cache.pretty.clone();
                },
            );
            out
        } else {
            None
        }
    } else {
        None
    };

    let label = title.unwrap_or(if status.is_some() {
        "HTTP 响应"
    } else {
        "HTTP 请求"
    });
    let (_, resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .rounded(8)
        .bg(body_bg)
        .border(1, t.border)
        .children_with_response(|ui| {
        ui.row()
            .w_fill()
            .min_w(0)
            .h(30)
            .px(10)
            .gap(8)
            .items_center()
            .rounded_t(7)
            .bg(header_bg)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .children(|ui| {
                        ui.text(label).text_size(11.5).muted().truncate();
                    });
                ui.segmented(&mut mode)
                    .small()
                    .aria_label(format_args!("HTTP 视图模式 {label}"))
                    .children(|s| {
                        s.item(PluginUiHttpMode::Raw, "Raw");
                        s.item(PluginUiHttpMode::Pretty, "Pretty");
                        s.item(PluginUiHttpMode::Headers, "Headers");
                    });
                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("复制")
                        .icon(IconName::Copy)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label(format_args!("复制报文 {label}"))
                        .tooltip("复制完整报文")
                        .clicked()
                    {
                        *out_action = Some(PluginPageAction::CopyText(raw_text.to_owned()));
                    }
                });
            });

        let mh = max_height.unwrap_or(280.0).clamp(80.0, 1000.0);
        ui.scroll()
            .w_fill()
            .min_w(0)
            .max_h(mh)
            .scrollbar_gutter()
            .children(|ui| match mode {
                PluginUiHttpMode::Raw => {
                    render_highlighted_code_block(
                        ui,
                        mix_node_hash(path_hash, 0x101, 0),
                        raw_text,
                        SyntaxLang::Http,
                        is_dark,
                    );
                }
                PluginUiHttpMode::Pretty => {
                    if let Some(pretty) = cached_pretty.as_deref() {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x102, 0),
                            pretty.as_str(),
                            SyntaxLang::Json,
                            is_dark,
                        );
                    } else if !body_str.is_empty() {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x103, 0),
                            body_str,
                            SyntaxLang::Plain,
                            is_dark,
                        );
                    } else {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x104, 0),
                            raw_text,
                            SyntaxLang::Http,
                            is_dark,
                        );
                    }
                }
                PluginUiHttpMode::Headers => {
                    let hdrs = parsed_headers.as_deref().map(Vec::as_slice).unwrap_or(&[]);
                    if hdrs.is_empty() {
                        ui.column().w_fill().p(12).children(|ui| {
                            ui.text("无请求/响应头").text_size(12.0).muted();
                        });
                    } else {
                        ui.column().w_fill().min_w(0).p(10).gap(4).children(|ui| {
                            for (idx, (k, v)) in hdrs.iter().enumerate() {
                                ui.key(("phttp_hdr", path_hash, idx), |ui| {
                                    ui.row().w_fill().min_w(0).gap(8).items_start().children(|ui| {
                                        ui.text(k.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .text_color(t.accent);
                                        ui.text(v.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                }
            });
    });

    if stored_mode != Some(mode) {
        page_state.http_modes.insert(view_key.to_owned(), mode);
    }
    let has_any_menu = !context_menu.is_empty()
        || context.is_some_and(|c| !c.is_empty())
        || !raw_text.is_empty()
        || method.is_some()
        || path.is_some()
        || status.is_some();
    if has_any_menu {
        ui.context_menu(&resp).children(|ui| {
            let synthesized_ctx = synthesize_http_view_context(
                context,
                raw_text,
                method,
                path,
                status,
                headers,
                body,
            );
            render_plugin_page_context_menu_contents(
                rctx,
                context_menu,
                Some(&synthesized_ctx),
                page_state,
                ui,
                out_action,
            );
        });
    }
}

/// Ensures every plugin `http_view` packet node has a rich [`PluginUiItemContext`] even when the
/// plugin author only passed `raw` or `(method, path, headers, body)` / `(status, headers, body)`
/// without an explicit `context` field, so right-click "发送到 Repeater" & plugin actions work
/// uniformly on every rendered HTTP message.
fn synthesize_http_view_context(
    explicit: Option<&PluginUiItemContext>,
    raw_text: &str,
    method: Option<&str>,
    path: Option<&str>,
    status: Option<u16>,
    headers: &HashMap<String, serde_json::Value>,
    body: Option<&str>,
) -> PluginUiItemContext {
    let mut ctx = explicit.cloned().unwrap_or_default();
    let trimmed = raw_text.trim_start();
    let is_response = status.is_some() || trimmed.starts_with("HTTP/");

    if is_response {
        if ctx.response.is_none() {
            let (head, raw_body) = raw_text
                .split_once("\r\n\r\n")
                .or_else(|| raw_text.split_once("\n\n"))
                .unwrap_or((raw_text, ""));
            let first_line = head.lines().next().unwrap_or("").trim();
            let mut parts = first_line.splitn(3, ' ');
            let _ver = parts.next();
            let parsed_status = status.or_else(|| parts.next().and_then(|s| s.parse::<u16>().ok()));
            let parsed_reason = parts
                .next()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let resp_headers = if !headers.is_empty() {
                headers.clone()
            } else {
                let mut map = HashMap::new();
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        map.insert(
                            k.trim().to_owned(),
                            serde_json::Value::String(v.trim().to_owned()),
                        );
                    }
                }
                map
            };
            ctx.response = Some(floatsuite_plugin::PluginUiResponseRef {
                status: parsed_status,
                reason: parsed_reason,
                headers: resp_headers,
                body: body
                    .map(str::to_owned)
                    .or_else(|| (!raw_body.is_empty()).then(|| raw_body.to_owned())),
            });
        }
    } else if ctx.request.is_none() {
        let fallback_target = ctx
            .host
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|h| floatsuite_core::http_wire::TargetEndpoint {
                scheme: if ctx
                    .url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://"))
                {
                    "http".to_owned()
                } else {
                    "https".to_owned()
                },
                host: h.to_owned(),
                port: if ctx
                    .url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://"))
                {
                    80
                } else {
                    443
                },
            });
        if let Some(doc) =
            crate::state::parse_raw_http_request_to_doc(raw_text, fallback_target)
        {
            let first = doc.head_text.lines().next().unwrap_or("").trim();
            let mut parts = first.split_whitespace();
            let parsed_method = parts.next().unwrap_or("GET").to_owned();
            let parsed_target = parts.next().unwrap_or("/");
            let (p, q) = match parsed_target.split_once('?') {
                Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
                None => (parsed_target.to_owned(), None),
            };
            let mut hdr_map = HashMap::new();
            for line in doc.head_text.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    hdr_map.insert(
                        k.trim().to_owned(),
                        serde_json::Value::String(v.trim().to_owned()),
                    );
                }
            }
            let body_str = match doc.body {
                floatsuite_core::http_wire::RequestBody::Utf8(s) if !s.is_empty() => Some(s),
                _ => None,
            };
            ctx.request = Some(floatsuite_plugin::PluginUiRequestRef {
                scheme: Some(doc.target.scheme),
                host: Some(doc.target.host),
                port: Some(doc.target.port),
                method: Some(parsed_method),
                path: Some(p),
                query: q,
                headers: hdr_map,
                body: body_str,
                name: None,
            });
        } else if method.is_some() || path.is_some() {
            ctx.request = Some(floatsuite_plugin::PluginUiRequestRef {
                scheme: Some("https".to_owned()),
                host: ctx.host.clone(),
                port: None,
                method: method.map(str::to_owned),
                path: path.map(str::to_owned),
                query: None,
                headers: headers.clone(),
                body: body.map(str::to_owned),
                name: None,
            });
        }
    }

    if ctx.text.is_none() && !raw_text.is_empty() {
        ctx.text = Some(raw_text.to_owned());
    }
    ctx
}

fn render_plugin_markdown(
    plugin_id: &str,
    path_hash: u64,
    content: &str,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let md_id = mix_node_hash(fast_str_sample_hash(plugin_id), 0x4d44, path_hash as usize);
    let mut md_action: Option<MarkdownAction> = None;
    show_markdown(ui, md_id, content, &mut md_action);
    if let Some(act) = md_action {
        match act {
            MarkdownAction::CopyCode(code) => {
                *out_action = Some(PluginPageAction::CopyText(code));
            }
            MarkdownAction::OpenLink(href) => {
                *out_action = Some(PluginPageAction::OpenLink(href));
            }
            MarkdownAction::SavePlugin { file_name, source } => {
                *out_action = Some(PluginPageAction::SavePlugin { file_name, source });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_plugin_button_with_confirm(
    ui: &mut Ui<'_>,
    plugin_id: &str,
    label: &str,
    variant: PluginUiButtonVariant,
    disabled: bool,
    icon: Option<&str>,
    icon_only: bool,
    tooltip: Option<&str>,
    loading: bool,
    confirm: Option<&str>,
    event_id: &str,
    payload: &serde_json::Value,
    page_state: &mut PluginPageState,
    out_action: &mut Option<PluginPageAction>,
) {
    let trig = styled_plugin_button(ui, label, variant, disabled, icon, icon_only, tooltip, loading);
    let Some(prompt) = confirm.map(str::trim).filter(|s| !s.is_empty()) else {
        if trig.clicked() {
            *out_action = Some(PluginPageAction::DispatchEvent {
                plugin_id: plugin_id.to_owned(),
                event_id: event_id.to_owned(),
                payload: payload.clone(),
            });
        }
        return;
    };
    if disabled {
        return;
    }
    let t = ui.theme();
    ui.popover(&trig)
        .side(Side::Bottom)
        .children(|ui| {
            mark_page_overlay_open(page_state);
            ui.column()
                .w(240)
                .p(12)
                .gap(10)
                .bg(t.background)
                .children(|ui| {
                    ui.text(prompt).text_size(12.5);
                    ui.row().w_fill().justify_end().gap(6).children(|ui| {
                        if ui.button("取消").small().ghost().clicked() {
                            ui.close_popover();
                        }
                        let confirm_btn = ui.button("确认").small();
                        let confirmed = if variant == PluginUiButtonVariant::Danger {
                            confirm_btn.danger().clicked()
                        } else {
                            confirm_btn.primary().clicked()
                        };
                        if confirmed {
                            *out_action = Some(PluginPageAction::DispatchEvent {
                                plugin_id: plugin_id.to_owned(),
                                event_id: event_id.to_owned(),
                                payload: payload.clone(),
                            });
                            ui.close_popover();
                        }
                    });
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_task_list_node(
    plugin_id: &str,
    path_hash: u64,
    title: Option<&str>,
    empty_text: Option<&str>,
    show_finished: bool,
    max_items: usize,
    tasks: &[PluginTaskSummary],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let active_count = tasks
        .iter()
        .filter(|tk| matches!(tk.status, PluginTaskStatus::Queued | PluginTaskStatus::Running))
        .count();
    let finished_count = tasks.len().saturating_sub(active_count);
    let visible: Vec<&PluginTaskSummary> = tasks
        .iter()
        .filter(|tk| {
            show_finished
                || matches!(tk.status, PluginTaskStatus::Queued | PluginTaskStatus::Running)
        })
        .take(max_items)
        .collect();

    ui.column()
        .w_fill()
        .min_w(0)
        .p(12)
        .gap(8)
        .rounded(10)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            // Header sits directly on card surface (Winc no-grey-bar rule)
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(title.unwrap_or("后台任务")).text_size(13.0);
                if active_count > 0 {
                    ui.badge(format_args!("{active_count} 运行中"))
                        .tone(Tone::Accent);
                }
                ui.spacer();
                if finished_count > 0
                    && ui
                        .button("清理已完成")
                        .small()
                        .ghost()
                        .aria_label("清理已完成后台任务")
                        .clicked()
                {
                    *out_action =
                        Some(PluginPageAction::ClearFinishedTasks(plugin_id.to_owned()));
                }
            });

            if visible.is_empty() {
                ui.text(empty_text.unwrap_or("暂无后台任务"))
                    .text_size(12.0)
                    .muted();
            } else {
                for task in visible {
                    ui.key(("ptask", plugin_id, path_hash, task.id.as_str()), |ui| {
                        ui.separator();
                        ui.column().w_fill().min_w(0).gap(4).pt(4).children(|ui| {
                            ui.row().w_fill().min_w(0).gap(8).items_center().children(|ui| {
                                ui.row().w_fill().min_w(0).children(|ui| {
                                    ui.text(task.title.as_str())
                                        .text_size(12.5)
                                        .truncate();
                                });
                                let (st_label, st_tone) = match task.status {
                                    PluginTaskStatus::Queued => ("排队中", Tone::Neutral),
                                    PluginTaskStatus::Running => ("运行中", Tone::Accent),
                                    PluginTaskStatus::Done => ("已完成", Tone::Success),
                                    PluginTaskStatus::Error => ("失败", Tone::Danger),
                                    PluginTaskStatus::Cancelled => ("已取消", Tone::Neutral),
                                };
                                ui.badge(st_label).tone(st_tone);
                                if task.total > 0 {
                                    ui.text(format_args!("{}/{}", task.progress, task.total))
                                        .text_size(11.5)
                                        .tabular_nums(true)
                                        .muted();
                                }
                                if matches!(
                                    task.status,
                                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                                ) && ui
                                    .button("取消")
                                    .small()
                                    .ghost()
                                    .danger()
                                    .aria_label(format_args!("取消任务 {}", task.title))
                                    .clicked()
                                {
                                    *out_action = Some(PluginPageAction::CancelTask {
                                        plugin_id: plugin_id.to_owned(),
                                        task_id: task.id.clone(),
                                    });
                                }
                            });
                            if task.total > 0 {
                                let frac =
                                    (task.progress as f64 / task.total as f64).clamp(0.0, 1.0);
                                ui.progress(frac);
                            }
                            if let Some(err) = task.error.as_deref().filter(|s| !s.is_empty()) {
                                ui.text(err).text_size(11.5).text_color(t.danger);
                            } else if !task.message.is_empty() {
                                ui.text(task.message.as_str()).text_size(11.5).muted();
                            }
                        });
                    });
                }
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn styled_plugin_button(
    ui: &mut Ui<'_>,
    label: &str,
    variant: PluginUiButtonVariant,
    disabled: bool,
    icon: Option<&str>,
    icon_only: bool,
    tooltip: Option<&str>,
    loading: bool,
) -> cpui::Response {
    let mut btn = ui.button(label).small().disabled(disabled).loading(loading);
    if let Some(ic) = icon.and_then(resolve_plugin_icon) {
        btn = btn.icon(ic);
        if icon_only {
            btn = btn.icon_only().aria_label(label);
            if tooltip.filter(|s| !s.trim().is_empty()).is_none() {
                btn = btn.tooltip(label);
            }
        }
    }
    if let Some(tip) = tooltip.filter(|s| !s.trim().is_empty()) {
        btn = btn.tooltip(tip);
    }
    match variant {
        PluginUiButtonVariant::Primary => btn.primary().response(),
        PluginUiButtonVariant::Outline => btn.outline().response(),
        PluginUiButtonVariant::Ghost => btn.ghost().response(),
        PluginUiButtonVariant::Danger => btn.danger().response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Same,
    Added,
    Removed,
}

fn compute_line_diff<'a>(left: &'a str, right: &'a str) -> Vec<(DiffKind, &'a str)> {
    const MAX_DIFF_LINES: usize = 300;
    let a: Vec<&str> = left.lines().take(MAX_DIFF_LINES).collect();
    let b: Vec<&str> = right.lines().take(MAX_DIFF_LINES).collect();
    let n = a.len();
    let m = b.len();
    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if a[i] == b[j] {
                dp[(i + 1) * stride + j + 1] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + j + 1])
            };
        }
    }
    let mut out = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push((DiffKind::Same, a[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + j + 1] {
            out.push((DiffKind::Removed, a[i]));
            i += 1;
        } else {
            out.push((DiffKind::Added, b[j]));
            j += 1;
        }
    }
    while i < n {
        out.push((DiffKind::Removed, a[i]));
        i += 1;
    }
    while j < m {
        out.push((DiffKind::Added, b[j]));
        j += 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_plugin_diff_node(
    plugin_id: &str,
    path_hash: u64,
    page_render_seq: u64,
    title: Option<&str>,
    left_title: Option<&str>,
    right_title: Option<&str>,
    left: &str,
    right: &str,
    max_height: Option<f32>,
    is_dark: bool,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let diff_key = Some((
        page_render_seq,
        fast_str_sample_hash(left),
        left.len(),
        fast_str_sample_hash(right),
        right.len(),
    ));
    let (lines, added, removed) = ui.local_mut(
        ("pdiff_cache", plugin_id, path_hash),
        CachedLineDiff::default,
        |cache| {
            if cache.key != diff_key {
                let raw = compute_line_diff(left, right);
                let mut added_cnt = 0usize;
                let mut removed_cnt = 0usize;
                let owned: Vec<(DiffKind, String)> = raw
                    .into_iter()
                    .map(|(k, s)| {
                        match k {
                            DiffKind::Added => added_cnt += 1,
                            DiffKind::Removed => removed_cnt += 1,
                            DiffKind::Same => {}
                        }
                        (k, s.to_owned())
                    })
                    .collect();
                cache.lines = Arc::new(owned);
                cache.added = added_cnt;
                cache.removed = removed_cnt;
                cache.key = diff_key;
            }
            (Arc::clone(&cache.lines), cache.added, cache.removed)
        },
    );
    let add_bg = t.success.alpha(if is_dark { 0.18 } else { 0.12 });
    let rem_bg = t.danger.alpha(if is_dark { 0.18 } else { 0.12 });

    ui.column()
        .w_fill()
        .min_w(0)
        .rounded(8)
        .bg(t.background)
        .border(1, t.border)
        .children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .px(10)
                .py(6)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::Compare)
                        .size(13)
                        .text_color(t.muted_foreground);
                    let hdr = title.unwrap_or("差异对比");
                    if !hdr.is_empty() {
                        ui.text(hdr).text_size(12.0).font_semibold();
                    }
                    match (
                        left_title.map(str::trim).filter(|s| !s.is_empty()),
                        right_title.map(str::trim).filter(|s| !s.is_empty()),
                    ) {
                        (Some(lt), Some(rt)) => {
                            ui.row().w_fill().min_w(0).children(|ui| {
                                ui.text(format_args!("{lt} → {rt}"))
                                    .text_size(11.0)
                                    .muted()
                                    .truncate();
                            });
                        }
                        (Some(lt), None) => {
                            ui.row().w_fill().min_w(0).children(|ui| {
                                ui.text(lt).text_size(11.0).muted().truncate();
                            });
                        }
                        (None, Some(rt)) => {
                            ui.row().w_fill().min_w(0).children(|ui| {
                                ui.text(rt).text_size(11.0).muted().truncate();
                            });
                        }
                        (None, None) => {
                            ui.spacer();
                        }
                    }
                    ui.badge(format_args!("+{added}")).tone(Tone::Success);
                    ui.badge(format_args!("-{removed}")).tone(Tone::Danger);
                });
            ui.separator();
            let row_h = 19.0_f32;
            let mh = max_height.unwrap_or(320.0).clamp(80.0, 900.0);
            let list_h = ((lines.len().max(1) as f32) * row_h + 8.0).min(mh);
            ui.list(lines.len())
                .row_height(row_h)
                .w(cpui::Sizing::FILL)
                .h(list_h)
                .scrollbar_gutter()
                .show(|ui, idx| {
                    let (kind, ref line) = lines[idx];
                    let (prefix, bg, fg) = match kind {
                        DiffKind::Added => ("+", Some(add_bg), t.success),
                        DiffKind::Removed => ("-", Some(rem_bg), t.danger),
                        DiffKind::Same => (" ", None, t.foreground),
                    };
                    ui.key(("pdiff", idx), |ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(row_h)
                            .px(10)
                            .gap(8)
                            .items_center()
                            .when_some(bg, |r, c| r.bg(c))
                            .children(|ui| {
                                ui.text(prefix)
                                    .text_size(11.5)
                                    .mono()
                                    .text_color(fg);
                                ui.text(line.as_str())
                                    .text_size(11.5)
                                    .mono()
                                    .text_color(fg)
                                    .w_fill()
                                    .truncate();
                            });
                    });
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_plugin_tree_node(
    plugin_id: &str,
    tree_id: &str,
    items: &[PluginUiTreeItem],
    selected_id: Option<&str>,
    select_event: Option<&str>,
    max_height: Option<f32>,
    page_state: &mut PluginPageState,
    is_dark: bool,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let active_sel = match selected_id {
        Some("") => None,
        Some(s) => Some(s.to_owned()),
        None => page_state.selected_rows.get(tree_id).cloned(),
    };
    let mut picked: Option<(String, serde_json::Value)> = None;
    let mut toggled_key: Option<(String, bool)> = None;

    #[allow(clippy::too_many_arguments)]
    fn render_items(
        items: &[PluginUiTreeItem],
        depth: usize,
        tree_id: &str,
        active_sel: Option<&str>,
        page_state: &PluginPageState,
        is_dark: bool,
        ui: &mut Ui<'_>,
        picked: &mut Option<(String, serde_json::Value)>,
        toggled_key: &mut Option<(String, bool)>,
    ) {
        let t = ui.theme();
        for (item_idx, item) in items.iter().enumerate() {
            let exp_key = format!("{tree_id}::{}", item.id);
            let is_expanded = page_state
                .tree_expanded
                .get(&exp_key)
                .copied()
                .unwrap_or(item.expanded);
            let has_children = !item.children.is_empty();
            let is_sel = active_sel == Some(item.id.as_str());
            let indent = (depth as f32) * 16.0;
            let row_bg = is_sel.then(|| t.accent.alpha(if is_dark { 0.20 } else { 0.11 }));
            ui.key(("ptree", tree_id, depth, item.id.as_str(), item_idx), |ui| {
                let (_, resp) = ui
                    .row()
                    .w_fill()
                    .min_w(0)
                    .pl(8.0 + indent)
                    .pr(8.0)
                    .py(4)
                    .gap(6)
                    .rounded(6)
                    .items_center()
                    .when_some(row_bg, |r, c| r.bg(c))
                    .children_with_response(|ui| {
                        if has_children {
                            let chev = if is_expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            };
                            let chev_tip = if is_expanded { "折叠" } else { "展开" };
                            if ui
                                .button(chev_tip)
                                .icon(chev)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label(format_args!("展开或折叠 {}", item.label))
                                .tooltip(chev_tip)
                                .clicked()
                            {
                                *toggled_key = Some((exp_key.clone(), !is_expanded));
                            }
                        } else {
                            ui.row().w(20).children(|_| {});
                        }
                        if let Some(ic) = item.icon.as_deref().and_then(resolve_plugin_icon) {
                            let color = if item.tone == PluginUiTone::Default {
                                t.muted_foreground
                            } else {
                                tone_color(item.tone, ui)
                            };
                            ui.icon(ic).size(13).text_color(color);
                        }
                        let text_color = if item.tone != PluginUiTone::Default {
                            Some(tone_color(item.tone, ui))
                        } else if is_sel {
                            Some(t.accent)
                        } else {
                            None
                        };
                        let mut txt = ui.text(item.label.as_str()).text_size(12.0).truncate();
                        if let Some(c) = text_color {
                            txt = txt.text_color(c);
                        }
                        drop(txt);
                        ui.spacer();
                        if let Some(b) = item.badge.as_deref().filter(|s| !s.is_empty()) {
                            ui.badge(b).tone(tone_to_cpui(item.tone));
                        }
                    });
                if resp.clicked() && toggled_key.is_none() {
                    if has_children {
                        *toggled_key = Some((exp_key.clone(), !is_expanded));
                    }
                    *picked = Some((
                        item.id.clone(),
                        serde_json::json!({
                            "id": item.id,
                            "label": item.label,
                            "payload": item.payload,
                        }),
                    ));
                }
                if has_children && is_expanded {
                    render_items(
                        &item.children,
                        depth + 1,
                        tree_id,
                        active_sel,
                        page_state,
                        is_dark,
                        ui,
                        picked,
                        toggled_key,
                    );
                }
            });
        }
    }

    let mh = max_height.unwrap_or(320.0).clamp(80.0, 900.0);
    ui.column()
        .w_fill()
        .min_w(0)
        .p(6)
        .rounded(8)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            ui.scroll()
                .w_fill()
                .min_w(0)
                .max_h(mh)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                        render_items(
                            items,
                            0,
                            tree_id,
                            active_sel.as_deref(),
                            page_state,
                            is_dark,
                            ui,
                            &mut picked,
                            &mut toggled_key,
                        );
                    });
                });
        });

    if let Some((k, v)) = toggled_key {
        page_state.tree_expanded.insert(k, v);
    }
    if let Some((sel_id, payload)) = picked {
        page_state
            .selected_rows
            .insert(tree_id.to_owned(), sel_id.clone());
        page_state
            .values
            .insert(tree_id.to_owned(), serde_json::Value::String(sel_id));
        if let Some(ev) = select_event.filter(|s| !s.trim().is_empty()) {
            *out_action = Some(PluginPageAction::DispatchEvent {
                plugin_id: plugin_id.to_owned(),
                event_id: ev.to_owned(),
                payload,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_plugin_bar_chart_node(
    plugin_id: &str,
    path_hash: u64,
    title: Option<&str>,
    items: &[PluginUiBarChartItem],
    explicit_max: Option<f64>,
    show_values: bool,
    is_dark: bool,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let max_val = explicit_max
        .filter(|m| *m > 0.0)
        .unwrap_or_else(|| {
            items
                .iter()
                .map(|i| i.value.max(0.0))
                .fold(0.0_f64, f64::max)
                .max(1.0)
        });
    let track_bg = if is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xedf0f5)
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(12)
        .gap(8)
        .rounded(9)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            if let Some(tl) = title {
                ui.text(tl).text_size(12.5).font_semibold();
            }
            for (idx, item) in items.iter().enumerate() {
                let frac = (item.value.max(0.0) / max_val).clamp(0.0, 1.0) as f32;
                let bar_color = if item.tone == PluginUiTone::Default {
                    t.accent
                } else {
                    tone_color(item.tone, ui)
                };
                let clickable = item.event.as_deref().is_some_and(|s| !s.trim().is_empty());
                ui.key(("pbar", path_hash, item.label.as_str(), idx), |ui| {
                    let (_, resp) = ui
                        .row()
                        .w_fill()
                        .min_w(0)
                        .gap(10)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.row().w(120).min_w(0).children(|ui| {
                                ui.text(item.label.as_str()).text_size(11.5).truncate();
                            });
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .h(10)
                                .rounded(5)
                                .bg(track_bg)
                                .overflow_hidden()
                                .children(|ui| {
                                    let track_w = ui.available_width().max(0.0);
                                    let fill_w = (track_w * frac)
                                        .max(if item.value > 0.0 && track_w > 0.0 {
                                            4.0_f32.min(track_w)
                                        } else {
                                            0.0
                                        });
                                    if fill_w > 0.0 {
                                        ui.row()
                                            .w(fill_w)
                                            .h(10)
                                            .rounded(5)
                                            .bg(bar_color)
                                            .children(|_| {});
                                    }
                                });
                            if show_values {
                                ui.row().w(52).justify_end().children(|ui| {
                                    if let Some(disp) = item.display.as_deref() {
                                        ui.text(disp)
                                            .text_size(11.5)
                                            .mono()
                                            .tabular_nums(true)
                                            .muted();
                                    } else if item.value.fract().abs() < 1e-6 {
                                        ui.text(format_args!("{:.0}", item.value))
                                            .text_size(11.5)
                                            .mono()
                                            .tabular_nums(true)
                                            .muted();
                                    } else {
                                        ui.text(format_args!("{:.1}", item.value))
                                            .text_size(11.5)
                                            .mono()
                                            .tabular_nums(true)
                                            .muted();
                                    }
                                });
                            }
                        });
                    if clickable && resp.clicked()
                        && let Some(ev) = item.event.as_deref()
                    {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev.to_owned(),
                            payload: item.payload.clone(),
                        });
                    }
                });
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_usize_stack_matches_to_string_for_boundary_values() {
        let mut buf = [0u8; 20];
        for n in [0usize, 1, 9, 10, 42, 999_999, usize::MAX] {
            assert_eq!(format_usize_stack(n, &mut buf), n.to_string());
        }
    }

    #[test]
    fn resolve_plugin_icon_zero_alloc_stack_buffer_matches_mixed_case_and_rejects_long_names() {
        assert_eq!(resolve_plugin_icon("  Search  "), Some(IconName::Search));
        assert_eq!(
            resolve_plugin_icon("External-Link"),
            Some(IconName::ExternalLink)
        );
        assert_eq!(resolve_plugin_icon("CHEVRON-DOWN"), Some(IconName::ChevronDown));
        assert_eq!(resolve_plugin_icon(""), None);
        assert_eq!(resolve_plugin_icon("搜索"), None);
        assert_eq!(
            resolve_plugin_icon("this-icon-name-is-definitely-over-thirty-two-bytes-long"),
            None
        );

        let mut hex_buf = [0u8; 32];
        assert_eq!(
            format_hex_prefixed(b"http_", 0x0123_4567_89ab_cdef, &mut hex_buf),
            "http_0123456789abcdef"
        );
    }
}
