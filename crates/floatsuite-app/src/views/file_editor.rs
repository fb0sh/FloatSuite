//! Winc-style frameless code & text editor view:
//! - Seamless full-bleed surface (zero textarea box border, zero blue focus ring)
//! - Right-aligned line-number gutter with active-line highlight
//! - Soft current-line background tint (`#F5F8FE` light / `#222733` dark)
//! - Winc Light & Dark syntax highlighting (TOML, JSON, JS/TS, Rust, Python, YAML, Shell, MD, HTTP)
//! - Full native editing: mouse drag/word/line selection, Undo/Redo, auto-indent, Tab/Shift+Tab,
//!   word/line navigation, IME preedit, virtualized viewport, and thin overlay scrollbar

use std::collections::HashMap;
use std::hash::Hasher as _;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, IconName, Key, KeyCode, Rect, Sizing, Ui};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::clipboard::Clipboard;
use crate::state::{EditorSnapshot, FileTabState};
use crate::views::find_bar::{
    self, FIND_BAR_HEIGHT_DOUBLE, FIND_BAR_HEIGHT_SINGLE, FIND_BAR_WIDTH,
};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::syntax::{
    HighlightSpan, SyntaxLang, TokenKind, detect_http_body_section, highlight_http_document_line,
    highlight_line, token_style,
};

static EDITOR_FOCUS_TICK: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_focus_tick() -> u64 {
    EDITOR_FOCUS_TICK.fetch_add(1, Ordering::Relaxed)
}

#[inline]
fn content_fp_pair(content: &str) -> (usize, u64) {
    let fp = ContentFingerprint::compute(content, 0, 0);
    (fp.len, fp.hash)
}

/// Quick AI consultation / analysis action emitted from any HTTP packet, list row,
/// rendered response, or code editor right-click menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiContextAction {
    /// Attach selection (or full packet/file) to the AI composer and focus input.
    Attach {
        selection: Option<String>,
        line_range: Option<(usize, usize)>,
    },
    /// One-click AI security / vulnerability analysis (auto-sends immediately).
    AnalyzeSecurity {
        selection: Option<String>,
        line_range: Option<(usize, usize)>,
    },
    /// One-click AI explanation / encoding & token inspection (auto-sends immediately).
    Explain {
        selection: Option<String>,
        line_range: Option<(usize, usize)>,
    },
    /// One-click AI reproduction script generation (Python / cURL) for HTTP packets.
    GeneratePoc { selection: Option<String> },
}

/// Renders a consistent `AI 助手 ▸` submenu inside any HTTP packet or code editor context menu.
pub(crate) fn show_ai_context_submenu(
    ui: &mut Ui<'_>,
    is_http_message: bool,
    selection: Option<&str>,
    line_range: Option<(usize, usize)>,
    separator_before: bool,
) -> Option<AiContextAction> {
    let has_sel = selection.is_some_and(|s| !s.trim().is_empty());
    if separator_before {
        ui.menu_separator();
    }
    let mut chosen: Option<AiContextAction> = None;
    let menu_title = if has_sel {
        "咨询 AI（选中内容）"
    } else if is_http_message {
        "AI 分析报文"
    } else {
        "咨询 AI"
    };
    ui.submenu(menu_title)
        .icon(IconName::Sparkle)
        .children(|ui| {
            let sel_owned = has_sel.then(|| selection.unwrap_or_default().to_owned());
            if has_sel {
                if ui
                    .menu_item("附带选中内容到对话")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Attach {
                        selection: sel_owned.clone(),
                        line_range,
                    });
                }
                if ui
                    .menu_item(if is_http_message {
                        "分析选中内容（编码 / 漏洞）"
                    } else {
                        "审查选中代码"
                    })
                    .icon(IconName::Shield)
                    .clicked()
                {
                    chosen = Some(AiContextAction::AnalyzeSecurity {
                        selection: sel_owned.clone(),
                        line_range,
                    });
                }
                if ui
                    .menu_item("解释选中内容")
                    .icon(IconName::Sparkle)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Explain {
                        selection: sel_owned,
                        line_range,
                    });
                }
            } else if is_http_message {
                if ui
                    .menu_item("附带报文到对话")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Attach {
                        selection: None,
                        line_range: None,
                    });
                }
                if ui
                    .menu_item("安全与漏洞分析")
                    .icon(IconName::Shield)
                    .clicked()
                {
                    chosen = Some(AiContextAction::AnalyzeSecurity {
                        selection: None,
                        line_range: None,
                    });
                }
                if ui
                    .menu_item("解释此报文")
                    .icon(IconName::Sparkle)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Explain {
                        selection: None,
                        line_range: None,
                    });
                }
                if ui
                    .menu_item("生成复现脚本 (Python / cURL)")
                    .icon(IconName::Terminal)
                    .clicked()
                {
                    chosen = Some(AiContextAction::GeneratePoc { selection: None });
                }
            } else {
                if ui
                    .menu_item("附带当前文件到对话")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Attach {
                        selection: None,
                        line_range: None,
                    });
                }
                if ui
                    .menu_item("审查与分析此文件")
                    .icon(IconName::Shield)
                    .clicked()
                {
                    chosen = Some(AiContextAction::AnalyzeSecurity {
                        selection: None,
                        line_range: None,
                    });
                }
                if ui
                    .menu_item("解释此文件")
                    .icon(IconName::Sparkle)
                    .clicked()
                {
                    chosen = Some(AiContextAction::Explain {
                        selection: None,
                        line_range: None,
                    });
                }
            }
        });
    chosen
}

/// Result emitted by [`show_file_editor`] and [`show_code_canvas`].
#[derive(Debug, Default)]
pub struct EditorCanvasOutcome {
    pub dirty_changed: Option<bool>,
    pub edited: bool,
    pub focused: bool,
    /// Exact window-space rect of the caret (`(x, y, 1.5, line_h)`) when visible in the viewport,
    /// used by floating VS Code / Winc-style inline completion overlays.
    pub caret_screen_rect: Option<Rect>,
    /// Window-space rect of the editor canvas viewport.
    pub canvas_rect: Rect,
    pub save_clicked: bool,
    pub send_to_repeater_clicked: bool,
    pub ai_action: Option<AiContextAction>,
    pub plugin_action: Option<(PluginMenuInvocation, Option<String>)>,
    pub plugin_selection_range: Option<Range<usize>>,
    pub markdown_link: Option<String>,
}

/// Returns `true` if `text` starts with a `.http` header or raw HTTP/1.x-3 request line
/// (e.g. `GET /api HTTP/1.1` or `### target: https://...`).
pub(crate) fn looks_like_http_request_text(text: &str) -> bool {
    for raw_line in text.lines().take(24) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("###") {
            if rest.trim().to_ascii_lowercase().starts_with("target:") {
                return true;
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target), Some(ver)) = (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let valid_method = !method.is_empty()
            && method.len() <= 16
            && method.bytes().all(|b| b.is_ascii_uppercase());
        let valid_target = target.starts_with('/')
            || target.starts_with("http://")
            || target.starts_with("https://")
            || target == "*";
        let valid_ver = ver.starts_with("HTTP/");
        return valid_method && valid_target && valid_ver;
    }
    false
}

/// Returns `true` if `text` starts with an HTTP response status line (`HTTP/1.1 200 ...`).
pub(crate) fn looks_like_http_response_text(text: &str) -> bool {
    let Some(line) = text.lines().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let line = line.trim();
    let Some(rest) = line.strip_prefix("HTTP/") else {
        return false;
    };
    let mut parts = rest.split_whitespace();
    let (Some(_ver), Some(code)) = (parts.next(), parts.next()) else {
        return false;
    };
    code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit())
}

const EDITOR_FONT_SIZE: f32 = 13.0;
const EDITOR_LINE_HEIGHT: f32 = 20.0;
const TOP_PAD: f32 = 10.0;
const BOTTOM_PAD: f32 = 40.0;
const GUTTER_RIGHT_PAD: f32 = 14.0;
const GUTTER_LEFT_PAD: f32 = 12.0;
const TEXT_LEFT_GAP: f32 = 4.0;
const SCROLLBAR_TRACK_W: f32 = 12.0;
const FALLBACK_CHAR_W: f32 = 7.8;
const MAX_UNDO_HISTORY: usize = 200;
const MAX_CACHED_HIGHLIGHT_LINES: usize = 512;
const MAX_SYNTAX_LEX_LINE_BYTES: usize = 16_384;
const PLAIN_LONG_LINE_CHUNK_BYTES: usize = 256;
const UNDO_COALESCE_WINDOW: Duration = Duration::from_millis(300);

/// O(1) content fingerprint for large editor/document buffers:
/// - Exact full-buffer 64-bit word hash for buffers `<= 16 KiB` (< 0.8 µs).
/// - Head/tail + 32 strided 32-byte samples + `(len, ptr)` for larger buffers (< 0.5 µs even on
///   multi-megabyte documents), combined with explicit invalidation on every in-editor mutation.
/// - NEVER hashes cursor/anchor positions so cursor & selection moves never invalidate snapshots
///   or syntax caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ContentFingerprint {
    len: usize,
    ptr: usize,
    hash: u64,
}

impl ContentFingerprint {
    pub(crate) fn compute(content: &str, _cursor: usize, _anchor: usize) -> Self {
        let bytes = content.as_bytes();
        let len = bytes.len();
        let ptr = bytes.as_ptr() as usize;
        let mut h: u64 = 0xcbf29ce484222325 ^ (len as u64);

        #[inline]
        fn mix_slice(acc: &mut u64, chunk: &[u8]) {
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
        }

        if len <= 16_384 {
            mix_slice(&mut h, bytes);
            Self { len, ptr: 0, hash: h }
        } else {
            mix_slice(&mut h, &bytes[..1024]);
            mix_slice(&mut h, &bytes[len - 1024..]);
            let stride = len / 32;
            for step in 1..32 {
                let s = step * stride;
                let e = (s + 32).min(len);
                mix_slice(&mut h, &bytes[s..e]);
            }
            Self { len, ptr, hash: h }
        }
    }
}

struct EditorDocSnapshot {
    line_starts: Vec<usize>,
    max_line_units: f32,
    #[allow(dead_code)]
    has_crlf: bool,
    lang: SyntaxLang,
    http_body_section: (usize, SyntaxLang),
    fuzz_marker_ranges: Vec<Range<usize>>,
    line_spans: Mutex<HashMap<usize, Vec<HighlightSpan>>>,
}

fn find_fuzz_marker_ranges(content: &str) -> Vec<Range<usize>> {
    const MARKER: &str = "§";
    if !content.contains(MARKER) {
        return Vec::new();
    }
    let mlen = MARKER.len();
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = content[cursor..].find(MARKER) {
        let open = cursor + rel_open;
        let after_open = open + mlen;
        let Some(rel_close) = content[after_open..].find(MARKER) else {
            break;
        };
        let end = after_open + rel_close + mlen;
        ranges.push(open..end);
        cursor = end;
    }
    ranges
}

#[derive(Default)]
struct EditorDocCacheSlot {
    fp: ContentFingerprint,
    path_hash: u64,
    is_http_message: bool,
    valid: bool,
    rev: u64,
    snapshot: Option<Arc<EditorDocSnapshot>>,
}

type EditorAuxCacheKey = (ContentFingerprint, u64, usize, usize, bool);

#[derive(Default)]
struct EditorAuxCacheSlot {
    key: Option<EditorAuxCacheKey>,
    matching_brackets: Option<(usize, usize)>,
    occurrences: Arc<Vec<Range<usize>>>,
    active_indent_block: Option<(usize, usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndoBurstKind {
    InsertChar,
    Backspace,
    Delete,
}

#[derive(Debug, Clone, Copy, Default)]
struct UndoCoalesceSlot {
    active: Option<(UndoBurstKind, Instant, usize, usize)>,
}

/// Splits an oversized line (`> 16 KiB`, e.g. minified JSON/JS) into char-boundary plain chunks
/// so the paint loop can measure only the visible viewport slice and `break` at `pen_x >= w`.
fn chunk_plain_long_line(line: &str, out: &mut Vec<HighlightSpan>) {
    let mut start = 0usize;
    while start < line.len() {
        let mut end = (start + PLAIN_LONG_LINE_CHUNK_BYTES).min(line.len());
        while end < line.len() && !line.is_char_boundary(end) {
            end += 1;
        }
        out.push(HighlightSpan {
            range: start..end,
            kind: TokenKind::Normal,
        });
        start = end;
    }
}

fn hash_u64<T: std::hash::Hash>(val: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    val.hash(&mut h);
    h.finish()
}

/// Formats a positive `usize` line number into a stack buffer with zero heap allocation.
#[inline]
fn fmt_usize_stack(mut n: usize, buf: &mut [u8; 20]) -> &str {
    let mut i = buf.len();
    if n == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    // SAFETY: digits '0'..='9' are valid ASCII/UTF-8.
    std::str::from_utf8(&buf[i..]).unwrap_or("0")
}

/// Counts decimal digits of `n` without heap allocation.
#[inline]
fn decimal_digits(mut n: usize) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

/// Single linear pass over `content` computing `line_starts`, `max_line_units` (in `char_w`
/// units, independent of font pixel width), and `has_crlf`.
fn scan_document_layout(content: &str) -> (Vec<usize>, f32, bool) {
    let bytes = content.as_bytes();
    let mut starts = Vec::with_capacity((bytes.len() / 48).clamp(16, 4096));
    starts.push(0usize);
    let mut max_units = 0.0_f32;
    let mut has_crlf = false;
    let mut line_start = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let line_end = if i > line_start && bytes[i - 1] == b'\r' {
                has_crlf = true;
                i - 1
            } else {
                i
            };
            let units = line_visual_units(&content[line_start..line_end]);
            if units > max_units {
                max_units = units;
            }
            line_start = i + 1;
            starts.push(line_start);
        }
    }
    let tail_end = if bytes.len() > line_start && bytes[bytes.len() - 1] == b'\r' {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    let tail_units = line_visual_units(&content[line_start..tail_end]);
    if tail_units > max_units {
        max_units = tail_units;
    }

    (starts, max_units, has_crlf)
}

/// Renders a Winc-style code/text file editor (or dual-mode visual/source editor for `.toml`).
pub fn show_file_editor(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    if file.load_failed {
        let msg = file
            .error
            .as_deref()
            .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
        ui.column().fill().bg(t.background).p(16).children(|ui| {
            ui.alert(format_args!("{msg}"))
                .title("无法读取文件")
                .danger();
        });
        return EditorCanvasOutcome::default();
    }

    if file.uses_visual_toml_editor() {
        return super::toml_editor::show_toml_editor(
            file,
            title,
            clipboard,
            editor_plugin_actions,
            ui,
        );
    }

    if file.is_markdown() {
        return super::markdown_doc::show_markdown_editor(
            file,
            title,
            clipboard,
            editor_plugin_actions,
            ui,
        );
    }

    show_code_canvas(file, title, clipboard, editor_plugin_actions, ui)
}

/// Renders a syntax-highlighted HTTP message canvas (editable for Repeater Request, read-only
/// for Repeater Response) with HTTP start-line, header, and content-type-aware body coloring.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show_http_pane_canvas(
    editor: &mut FileTabState,
    text: &mut String,
    aria_label: &str,
    read_only: bool,
    copy_all_label: &str,
    send_to_repeater_label: Option<&str>,
    plugin_target: ActionTarget,
    plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    show_http_pane_canvas_with_menu(
        editor,
        text,
        aria_label,
        read_only,
        copy_all_label,
        send_to_repeater_label,
        plugin_target,
        plugin_actions,
        clipboard,
        ui,
        |_| {},
    )
}

/// Same as [`show_http_pane_canvas`], while allowing the caller to inject domain-specific packet
/// actions (e.g., Proxy Forward/Drop/Don't-intercept/Copy-URL/cURL, History Capture-to-Site/cURL)
/// so right-clicking the packet editor exposes the exact same actions as right-clicking its list row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show_http_pane_canvas_with_menu(
    editor: &mut FileTabState,
    text: &mut String,
    aria_label: &str,
    read_only: bool,
    copy_all_label: &str,
    send_to_repeater_label: Option<&str>,
    plugin_target: ActionTarget,
    plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
    mut extra_menu: impl FnMut(&mut Ui<'_>),
) -> EditorCanvasOutcome {
    std::mem::swap(&mut editor.content, text);
    let outcome = show_code_canvas_core(
        editor,
        "",
        aria_label,
        read_only,
        true,
        false,
        None,
        copy_all_label,
        send_to_repeater_label,
        plugin_target,
        plugin_actions,
        clipboard,
        ui,
        &mut extra_menu,
    );
    std::mem::swap(&mut editor.content, text);
    outcome
}

/// Renders an embedded Winc JavaScript code canvas (line numbers, JS syntax highlighting,
/// selection, auto-indent, undo/redo, bracket matching, optional inline ghost completion text,
/// and right-click context menu) backed by `text` and `editor` (whose virtual `path` should end in `.js`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn show_js_pane_canvas_with_menu(
    editor: &mut FileTabState,
    text: &mut String,
    aria_label: &str,
    read_only: bool,
    ghost_suffix: Option<&str>,
    plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
    mut extra_menu: impl FnMut(&mut Ui<'_>),
) -> EditorCanvasOutcome {
    std::mem::swap(&mut editor.content, text);
    let outcome = show_code_canvas_core(
        editor,
        "",
        aria_label,
        read_only,
        false,
        false,
        ghost_suffix,
        "复制",
        None,
        ActionTarget::Editor,
        plugin_actions,
        clipboard,
        ui,
        &mut extra_menu,
    );
    std::mem::swap(&mut editor.content, text);
    outcome
}

/// Renders the Winc-style frameless syntax-highlighted code canvas directly.
pub(crate) fn show_code_canvas(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let ext_is_http = file
        .path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("http") || e.eq_ignore_ascii_case("resp"));
    let is_http_req = ext_is_http || looks_like_http_request_text(&file.content);
    let send_label = is_http_req.then_some("保存为 Request");
    let mut noop = |_: &mut Ui<'_>| {};
    show_code_canvas_core(
        file,
        "文件内容 ",
        title,
        false,
        ext_is_http || is_http_req || looks_like_http_response_text(&file.content),
        true,
        None,
        "复制",
        send_label,
        ActionTarget::Editor,
        editor_plugin_actions,
        clipboard,
        ui,
        &mut noop,
    )
}

#[allow(clippy::too_many_arguments)]
fn show_code_canvas_core(
    file: &mut FileTabState,
    aria_prefix: &str,
    aria_title: &str,
    read_only: bool,
    is_http_message: bool,
    show_save_item: bool,
    ghost_suffix: Option<&str>,
    copy_all_label: &str,
    send_to_repeater_label: Option<&str>,
    plugin_target: ActionTarget,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &Clipboard,
    ui: &mut Ui<'_>,
    extra_menu: &mut dyn FnMut(&mut Ui<'_>),
) -> EditorCanvasOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();

    file.clamp_offsets();
    if read_only {
        file.find.replace_open = false;
    }

    // Sync pending Find commands (open seed, F3/Shift+F3 step, match recomputation) while
    // `file.content` holds the active buffer (including swapped HTTP Request/Response panes!).
    let find_fp_before = content_fp_pair(&file.content);
    if file.find.pending_open_seed {
        file.find.pending_open_seed = false;
        find_bar::seed_find_query(file);
        find_bar::sync_find_matches(file, find_fp_before);
        if !file.find.matches.is_empty() {
            find_bar::select_current_match(file);
            file.find.pending_reveal_current = true;
        }
    } else if file.find.open {
        find_bar::sync_find_matches(file, find_fp_before);
    }
    if file.find.pending_step != 0 {
        let step = file.find.pending_step;
        file.find.pending_step = 0;
        find_bar::sync_find_matches(file, find_fp_before);
        find_bar::step_find_match(file, step);
    }

    let path_hash = hash_u64(&file.path);
    let sub_hash = hash_u64(&(aria_prefix, aria_title, is_http_message));
    let cache_key = ("editor_doc_cache", path_hash, sub_hash);
    let aux_cache_key = ("editor_aux_cache", path_hash, sub_hash);
    let hscroll_drag_key = ("editor_hscroll_drag", path_hash, sub_hash);
    let undo_coalesce_key = ("editor_undo_coalesce", path_hash, sub_hash);
    let fp = ContentFingerprint::compute(&file.content, 0, 0);
    let (doc_snap, doc_rev): (Arc<EditorDocSnapshot>, u64) = ui.local_mut(
        cache_key,
        EditorDocCacheSlot::default,
        |slot| {
            let hit = slot.valid
                && slot.fp == fp
                && slot.path_hash == path_hash
                && slot.is_http_message == is_http_message
                && slot.snapshot.is_some();
            if !hit {
                let (line_starts, max_line_units, has_crlf) = scan_document_layout(&file.content);
                let lang = if is_http_message {
                    SyntaxLang::Http
                } else {
                    SyntaxLang::from_path(&file.path)
                };
                let http_body_section = if is_http_message {
                    detect_http_body_section(&file.content)
                } else {
                    (usize::MAX, SyntaxLang::Plain)
                };
                let fuzz_marker_ranges = if is_http_message {
                    find_fuzz_marker_ranges(&file.content)
                } else {
                    Vec::new()
                };
                slot.fp = fp;
                slot.path_hash = path_hash;
                slot.is_http_message = is_http_message;
                slot.valid = true;
                slot.rev = slot.rev.wrapping_add(1);
                slot.snapshot = Some(Arc::new(EditorDocSnapshot {
                    line_starts,
                    max_line_units,
                    has_crlf,
                    lang,
                    http_body_section,
                    fuzz_marker_ranges,
                    line_spans: Mutex::new(HashMap::with_capacity(64)),
                }));
            }
            (
                Arc::clone(slot.snapshot.as_ref().expect("editor snapshot initialized")),
                slot.rev,
            )
        },
    );
    let lang = doc_snap.lang;
    let (http_body_start_line, http_body_lang) = doc_snap.http_body_section;
    let line_starts = doc_snap.line_starts.as_slice();
    let max_line_units = doc_snap.max_line_units;
    let bg_color = if is_dark {
        Color::hex(0x181c23)
    } else {
        Color::hex(0xffffff)
    };
    let current_line_bg = if is_dark {
        Color::hex(0x222733)
    } else {
        Color::hex(0xf5f8fe)
    };
    let gutter_fg = if is_dark {
        Color::hex(0x4b5059)
    } else {
        Color::hex(0xaeb3c2)
    };
    let gutter_active_fg = if is_dark {
        Color::hex(0xa1a3ab)
    } else {
        Color::hex(0x767a8a)
    };
    let caret_color = if is_dark {
        Color::hex(0xdfe1e5)
    } else {
        Color::hex(0x1e1f22)
    };
    let selection_bg = if is_dark {
        Color::hex(0x214283).alpha(0.85)
    } else {
        Color::hex(0xa6d2ff).alpha(0.50)
    };
    let selection_inactive_bg = if is_dark {
        Color::hex(0x4b5563).alpha(0.45)
    } else {
        Color::hex(0xcbd5e1).alpha(0.55)
    };
    // Exact Winc highlight & overview-ruler tokens
    let search_match_bg = if is_dark {
        Color::hex(0xe8b34a).alpha(0.18)
    } else {
        Color::hex(0xf5c542).alpha(0.24)
    };
    let search_current_bg = Color::hex(0xff9f1c).alpha(if is_dark { 0.50 } else { 0.62 });
    let search_ruler_col = if is_dark {
        Color::hex(0xffa726).alpha(0.88)
    } else {
        Color::hex(0xf08c00).alpha(0.85)
    };
    let occurrence_bg = t.accent.alpha(if is_dark { 0.14 } else { 0.10 });
    let fuzz_marker_bg = t.accent.alpha(if is_dark { 0.24 } else { 0.14 });
    let fuzz_marker_border = t.accent.alpha(if is_dark { 0.45 } else { 0.34 });
    let ruler_occurrence_col = t.accent.alpha(if is_dark { 0.55 } else { 0.45 });
    let ruler_caret_col = if is_dark {
        Color::hex(0x94a3b8).alpha(0.75)
    } else {
        Color::hex(0x64748b).alpha(0.65)
    };
    let match_brace_bg = if is_dark {
        Color::hex(0xdfe1e5).alpha(0.12)
    } else {
        Color::hex(0x1e1f22).alpha(0.10)
    };
    let indent_guide_col = if is_dark {
        Color::hex(0xdfe1e5).alpha(0.07)
    } else {
        Color::hex(0x1e1f22).alpha(0.08)
    };
    let indent_guide_active_col = if is_dark {
        Color::hex(0xdfe1e5).alpha(0.20)
    } else {
        Color::hex(0x1e1f22).alpha(0.24)
    };

    let mut save_clicked = false;
    let mut send_to_repeater_clicked = false;
    let mut dirty_update: Option<bool> = None;

    let line_count = line_starts.len().max(1);
    let digits = decimal_digits(line_count).max(2);

    let (cursor_line_idx, _) = byte_to_line_col(&file.content, line_starts, file.cursor);
    let sel_range = ordered_selection(file.anchor, file.cursor);
    let aux_key: EditorAuxCacheKey = (fp, doc_rev, file.cursor, file.anchor, file.find.open);
    let (matching_brackets, occurrences, active_indent_block) = ui.local_mut(
        aux_cache_key,
        EditorAuxCacheSlot::default,
        |slot| {
            if slot.key != Some(aux_key) {
                slot.matching_brackets = find_matching_bracket(&file.content, file.cursor);
                slot.occurrences = if !file.find.open {
                    Arc::new(compute_word_occurrences(
                        &file.content,
                        file.anchor,
                        file.cursor,
                        sel_range.as_ref(),
                    ))
                } else {
                    Arc::new(Vec::new())
                };
                slot.active_indent_block =
                    compute_active_indent_block(&file.content, line_starts, cursor_line_idx);
                slot.key = Some(aux_key);
            }
            (
                slot.matching_brackets,
                Arc::clone(&slot.occurrences),
                slot.active_indent_block,
            )
        },
    );
    let mut measured_metrics: Option<(f32, f32)> = None;
    let mut measured_viewport: (f32, f32) = (0.0, 0.0);
    let mut measured_caret_local: Option<(f32, f32, f32)> = None;
    let mut canvas_res: Option<cpui::Response> = None;
    let mut find_out = find_bar::FindBarOutcome::default();
    let pointer_now = ui.pointer();
    let scroll_x = file.scroll_x;
    let scroll_y = file.scroll_y;
    let scrollbar_drag = file.scrollbar_drag_y;
    let mut scrollbar_drag_x = ui.local(hscroll_drag_key, || false);
    let hscroll_drag_paint = scrollbar_drag_x;
    let find_open = file.find.open;
    let avail_w = ui.available_width();

    ui.stack().fill().children(|ui| {
    ui.column().fill().bg(bg_color).children(|ui| {
        if let Some(err) = &file.error {
            ui.row().w_fill().px(14).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        let mut canvas_theme = ui.theme();
        canvas_theme.ring = canvas_theme.ring.alpha(0.0);
        let snap_for_paint = Arc::clone(&doc_snap);
        let res = ui.with_theme(canvas_theme, |ui| {
            ui.canvas(Sizing::FILL, Sizing::FILL)
                .focusable()
                .keys(&[
                    Key::Tab,
                    Key::Enter,
                    Key::Backspace,
                    Key::Delete,
                    Key::Left,
                    Key::Right,
                    Key::Up,
                    Key::Down,
                    Key::WordLeft,
                    Key::WordRight,
                    Key::Home,
                    Key::End,
                    Key::PageUp,
                    Key::PageDown,
                    Key::SelectAll,
                    Key::Copy,
                    Key::Cut,
                    Key::Undo,
                    Key::Redo,
                ])
                .ime()
                .aria_role(Role::MultilineTextInput)
                .aria_label(format_args!("{aria_prefix}{aria_title}"))
                .paint(|p| {
                p.opaque();
                let (w, h) = p.size();
                measured_viewport = (w, h);
                p.rect(Rect::new(0.0, 0.0, w, h), bg_color);

                let base_font = Font::mono(EDITOR_FONT_SIZE);
                let char_w = p.measure(base_font, "M").max(FALLBACK_CHAR_W);
                let digit_w = p.measure(base_font, "0").max(FALLBACK_CHAR_W);
                let line_h = EDITOR_LINE_HEIGHT;
                measured_metrics = Some((char_w, line_h));

                let gutter_w = gutter_width(digits, char_w);
                let text_origin_x = gutter_w + TEXT_LEFT_GAP;
                let text_y_off = ((line_h - EDITOR_FONT_SIZE) * 0.42).floor();

                let first_vis = ((scroll_y - TOP_PAD).max(0.0) / line_h).floor() as usize;
                let vis_rows = (h / line_h).ceil() as usize + 2;
                let last_vis = (first_vis + vis_rows).min(line_count);
                let focused = p.response().focused();
                let preedit = if focused {
                    p.ime().map(|ime| ime.preedit()).unwrap_or("")
                } else {
                    ""
                };
                let active_sel_bg = if focused {
                    selection_bg
                } else {
                    selection_inactive_bg
                };

                // 1) Current line subtle rounded pill highlight (exact Winc `#F5F8FE` / `#222733`)
                const LINE_HL_INSET: f32 = 6.0;
                if cursor_line_idx >= first_vis && cursor_line_idx < last_vis {
                    let cy = TOP_PAD + (cursor_line_idx as f32) * line_h - scroll_y;
                    if cy + line_h > 0.0 && cy < h {
                        p.rounded(
                            Rect::new(
                                LINE_HL_INSET,
                                cy,
                                (w - LINE_HL_INSET * 2.0).max(0.0),
                                line_h,
                            ),
                            4.0,
                            current_line_bg,
                        );
                    }
                }

                // 2) Visible lines: indent guides, occurrences, matching brackets, find matches,
                //    active/inactive selection, cached syntax-highlighted text, and gutter
                let mut span_cache = snap_for_paint
                    .line_spans
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut num_buf = [0u8; 20];
                let indent_step_w = char_w * 2.0;

                for line_idx in first_vis..last_vis {
                    let y = TOP_PAD + (line_idx as f32) * line_h - scroll_y;
                    if y + line_h < 0.0 || y > h {
                        continue;
                    }
                    let (ls, le) = line_byte_bounds(&file.content, line_starts, line_idx);
                    let line_str = &file.content[ls..le];

                    // 2a) Subtle 1px Winc indent guides (with active block highlight)
                    let line_indent_cols = leading_indent_cols(line_str);
                    if line_indent_cols >= 2 {
                        let guides = line_indent_cols / 2;
                        for g in 1..=guides {
                            let gx = text_origin_x + (g as f32) * indent_step_w - scroll_x;
                            if gx > gutter_w + 1.0 && gx < w - SCROLLBAR_TRACK_W {
                                let is_active_guide = active_indent_block.is_some_and(
                                    |(blk_level, blk_s, blk_e)| {
                                        g == blk_level && line_idx >= blk_s && line_idx <= blk_e
                                    },
                                );
                                p.rect(
                                    Rect::new(gx.round(), y, 1.0, line_h),
                                    if is_active_guide {
                                        indent_guide_active_col
                                    } else {
                                        indent_guide_col
                                    },
                                );
                            }
                        }
                    }

                    // 2a-bis) Fuzz `§...§` insertion-point soft accent highlight pills
                    if !snap_for_paint.fuzz_marker_ranges.is_empty() {
                        let start_fm = snap_for_paint
                            .fuzz_marker_ranges
                            .partition_point(|r| r.end <= ls);
                        for fm in &snap_for_paint.fuzz_marker_ranges[start_fm..] {
                            if fm.start > le {
                                break;
                            }
                            let mut s_in = fm.start.saturating_sub(ls).min(line_str.len());
                            let mut e_in = fm.end.saturating_sub(ls).min(line_str.len());
                            while s_in > 0 && !line_str.is_char_boundary(s_in) {
                                s_in -= 1;
                            }
                            while e_in < line_str.len() && !line_str.is_char_boundary(e_in) {
                                e_in += 1;
                            }
                            if e_in > s_in {
                                let x0 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..s_in])
                                    - scroll_x;
                                let x1 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..e_in])
                                    - scroll_x;
                                let dx0 = (x0 - 1.5).max(gutter_w);
                                let dx1 = (x1 + 1.5).min(w);
                                if dx1 > dx0 {
                                    let pill = Rect::new(dx0, y + 1.0, dx1 - dx0, line_h - 2.0);
                                    p.rounded(pill, 4.0, fuzz_marker_bg);
                                    if dx1 - dx0 > 4.0 {
                                        p.rect(
                                            Rect::new(dx0 + 2.0, y + line_h - 2.0, dx1 - dx0 - 4.0, 1.5),
                                            fuzz_marker_border,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    // 2b) Word/selection occurrence highlights (skipped while Find bar is open)
                    if !occurrences.is_empty() {
                        let start_occ = occurrences.partition_point(|r| r.end <= ls);
                        for occ in &occurrences[start_occ..] {
                            if occ.start > le {
                                break;
                            }
                            let s_in = occ.start.saturating_sub(ls).min(line_str.len());
                            let e_in = occ.end.saturating_sub(ls).min(line_str.len());
                            if e_in > s_in {
                                let x0 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..s_in])
                                    - scroll_x;
                                let x1 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..e_in])
                                    - scroll_x;
                                let dx0 = x0.max(gutter_w);
                                let dx1 = x1.min(w);
                                if dx1 > dx0 {
                                    p.rounded(
                                        Rect::new(dx0, y + 1.0, dx1 - dx0, line_h - 2.0),
                                        3.0,
                                        occurrence_bg,
                                    );
                                }
                            }
                        }
                    }

                    // 2c) Matching bracket pill (`()`, `[]`, `{}`)
                    if let Some((b0, b1)) = matching_brackets {
                        for bpos in [b0, b1] {
                            if bpos >= ls && bpos < le {
                                let rel = bpos - ls;
                                let x0 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..rel])
                                    - scroll_x;
                                if x0 + char_w > gutter_w && x0 < w {
                                    p.rounded(
                                        Rect::new(x0, y + 1.0, char_w, line_h - 2.0),
                                        2.5,
                                        match_brace_bg,
                                    );
                                }
                            }
                        }
                    }

                    // 2d) In-file Find match highlights (Winc pale yellow + bright amber current)
                    if find_open && !file.find.matches.is_empty() {
                        let start_m = file.find.matches.partition_point(|r| r.end <= ls);
                        for (off, mr) in file.find.matches[start_m..].iter().enumerate() {
                            if mr.start > le {
                                break;
                            }
                            let match_idx = start_m + off;
                            let s_in = mr.start.saturating_sub(ls).min(line_str.len());
                            let e_in = mr.end.saturating_sub(ls).min(line_str.len());
                            if e_in > s_in {
                                let x0 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..s_in])
                                    - scroll_x;
                                let x1 = text_origin_x
                                    + measure_prefix(p, base_font, &line_str[..e_in])
                                    - scroll_x;
                                let dx0 = x0.max(gutter_w);
                                let dx1 = x1.min(w);
                                if dx1 > dx0 {
                                    let fill = if file.find.current == Some(match_idx) {
                                        search_current_bg
                                    } else {
                                        search_match_bg
                                    };
                                    p.rounded(
                                        Rect::new(dx0, y + 1.0, dx1 - dx0, line_h - 2.0),
                                        3.0,
                                        fill,
                                    );
                                }
                            }
                        }
                    }

                    // 2e) Selection highlight on this line (dimmed when focus leaves editor)
                    if let Some(ref sel) = sel_range
                        && sel.end > ls
                        && sel.start <= le
                    {
                        let s_in_line = sel.start.saturating_sub(ls).min(line_str.len());
                        let e_in_line = sel.end.saturating_sub(ls).min(line_str.len());
                        let x0 = text_origin_x
                            + measure_prefix(p, base_font, &line_str[..s_in_line])
                            - scroll_x;
                        let mut x1 = text_origin_x
                            + measure_prefix(p, base_font, &line_str[..e_in_line])
                            - scroll_x;
                        if sel.end > le {
                            x1 += char_w * 0.6;
                        }
                        let draw_x0 = x0.max(gutter_w);
                        let draw_x1 = x1.max(draw_x0);
                        if draw_x1 > draw_x0 {
                            p.rect(
                                Rect::new(draw_x0, y, draw_x1 - draw_x0, line_h),
                                active_sel_bg,
                            );
                        }
                    }

                    // 2f) Cached syntax-highlighted spans (O(1) hit on unchanged lines; cap lexing >16 KiB)
                    if !span_cache.contains_key(&line_idx) {
                        if span_cache.len() >= MAX_CACHED_HIGHLIGHT_LINES {
                            span_cache.clear();
                        }
                        let mut spans = Vec::with_capacity(16);
                        if line_str.len() > MAX_SYNTAX_LEX_LINE_BYTES {
                            chunk_plain_long_line(line_str, &mut spans);
                        } else if is_http_message {
                            highlight_http_document_line(
                                line_idx,
                                line_str,
                                http_body_start_line,
                                http_body_lang,
                                &mut spans,
                            );
                        } else {
                            highlight_line(lang, line_str, &mut spans);
                        }
                        span_cache.insert(line_idx, spans);
                    }
                    if let Some(spans) = span_cache.get(&line_idx) {
                        let mut pen_x = text_origin_x - scroll_x;
                        for span in spans {
                            if pen_x >= w {
                                break;
                            }
                            let Some(slice) = line_str.get(span.range.clone()) else {
                                continue;
                            };
                            let adv = measure_prefix(p, base_font, slice);
                            if pen_x + adv > gutter_w {
                                let (color, italic) = token_style(span.kind, is_dark);
                                let mut font = base_font;
                                font.italic = italic;
                                p.text(font, (pen_x, y + text_y_off), slice, color);
                            }
                            pen_x += adv;
                        }
                    }

                    // Repaint gutter background behind line numbers so scrolled text never bleeds into gutter
                    p.rect(Rect::new(0.0, y, gutter_w, line_h), bg_color);
                    if line_idx == cursor_line_idx && gutter_w > LINE_HL_INSET + 4.0 {
                        // Preserve the 6px rounded left edge of Winc's active-line highlight pill
                        p.rounded(
                            Rect::new(LINE_HL_INSET, y, gutter_w - LINE_HL_INSET, line_h),
                            4.0,
                            current_line_bg,
                        );
                        p.rect(Rect::new(gutter_w - 4.0, y, 4.0, line_h), current_line_bg);
                    }

                    let num_str = fmt_usize_stack(line_idx + 1, &mut num_buf);
                    let num_w = (num_str.len() as f32) * digit_w;
                    let num_x = (gutter_w - GUTTER_RIGHT_PAD - num_w).max(GUTTER_LEFT_PAD * 0.5);
                    let num_color = if line_idx == cursor_line_idx {
                        gutter_active_fg
                    } else {
                        gutter_fg
                    };
                    p.text(base_font, (num_x, y + text_y_off), num_str, num_color);
                }
                drop(span_cache);

                // 3) Caret, inline ghost completion preview & IME preedit on active line (editable mode only)
                if !read_only {
                    let cy = TOP_PAD + (cursor_line_idx as f32) * line_h - scroll_y;
                    if cy + line_h > 0.0 && cy < h {
                        let (ls, le) = line_byte_bounds(&file.content, line_starts, cursor_line_idx);
                        let col_bytes = file.cursor.saturating_sub(ls).min(le - ls);
                        let cx = text_origin_x
                            + measure_prefix(p, base_font, &file.content[ls..ls + col_bytes])
                            - scroll_x;
                        if cx >= gutter_w - 2.0 && cx <= w {
                            measured_caret_local = Some((cx, cy, line_h));
                            if focused {
                                if !preedit.is_empty() {
                                    let pw = p.measure(base_font, preedit).max(char_w);
                                    let pre_bg = if is_dark {
                                        Color::hex(0x283040)
                                    } else {
                                        Color::hex(0xeef4ff)
                                    };
                                    p.rounded(
                                        Rect::new(cx, cy + 1.0, pw + 4.0, line_h - 2.0),
                                        3.0,
                                        pre_bg,
                                    );
                                    p.text(
                                        base_font,
                                        (cx + 2.0, cy + text_y_off),
                                        preedit,
                                        caret_color,
                                    );
                                    p.line(
                                        (cx, cy + line_h - 1.5),
                                        (cx + pw + 4.0, cy + line_h - 1.5),
                                        1.5,
                                        t.accent,
                                    );
                                    p.ime_caret(Rect::new(cx + pw + 4.0, cy, 2.0, line_h));
                                } else {
                                    if let Some(ghost) =
                                        ghost_suffix.filter(|g| !g.is_empty() && !g.contains('\n'))
                                        && file.anchor == file.cursor
                                        && col_bytes == (le - ls)
                                    {
                                        let ghost_col = t.muted_foreground.alpha(if is_dark {
                                            0.50
                                        } else {
                                            0.55
                                        });
                                        p.text(
                                            base_font,
                                            (cx + 1.5, cy + text_y_off),
                                            ghost,
                                            ghost_col,
                                        );
                                    }
                                    p.rect(Rect::new(cx, cy + 2.0, 1.5, line_h - 4.0), caret_color);
                                    p.ime_caret(Rect::new(cx, cy, 2.0, line_h));
                                }
                            }
                        }
                    }
                }

                // 4) Scrollbar Overview Ruler Ticks (search matches, occurrences, caret) + Overlay Scrollbar
                let content_h = TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD;
                let track_top = 6.0;
                let track_h = (h - 12.0).max(16.0);
                let denom_lines = line_count.max(1) as f32;
                let tick_x = w - SCROLLBAR_TRACK_W + 2.0;
                let tick_w = (SCROLLBAR_TRACK_W - 4.0).max(4.0);

                if h > 24.0 && w > SCROLLBAR_TRACK_W * 2.0 {
                    // 4a) Caret tick
                    if content_h > h + 1.0 || find_open {
                        let caret_y =
                            track_top + ((cursor_line_idx as f32 + 0.5) / denom_lines) * track_h;
                        p.rect(
                            Rect::new(tick_x, caret_y.round(), tick_w, 1.5),
                            ruler_caret_col,
                        );
                    }
                    // 4b) Occurrence ticks (when Find bar is closed)
                    if !find_open && !occurrences.is_empty() {
                        for_each_bounded_ruler_tick(
                            &occurrences,
                            line_starts,
                            track_top,
                            track_h,
                            denom_lines,
                            |ty| {
                                p.rounded(
                                    Rect::new(tick_x, ty, tick_w, 2.0),
                                    1.0,
                                    ruler_occurrence_col,
                                );
                            },
                        );
                    }
                    // 4c) Bright amber Find match ruler ticks (bounded to <=300 iterations via
                    // partition_point step-skipping regardless of match count)
                    if find_open && !file.find.matches.is_empty() {
                        for_each_bounded_ruler_tick(
                            &file.find.matches,
                            line_starts,
                            track_top,
                            track_h,
                            denom_lines,
                            |ty| {
                                p.rounded(
                                    Rect::new(tick_x, ty, tick_w, 2.5),
                                    1.0,
                                    search_ruler_col,
                                );
                            },
                        );
                    }
                }

                if content_h > h + 1.0 && h > 24.0 {
                    let canvas_rect = p.response().rect();
                    let over_sb = pointer_now.is_some_and(|(px, _)| {
                        px >= canvas_rect.x + w - SCROLLBAR_TRACK_W && px <= canvas_rect.x + w
                    });
                    let active_sb = scrollbar_drag || over_sb;
                    let thumb_w = if active_sb { 6.0 } else { 4.0 };
                    let thumb_h = (track_h * (h / content_h)).max(26.0).min(track_h);
                    let max_scroll = (content_h - h).max(1.0);
                    let ratio = (scroll_y / max_scroll).clamp(0.0, 1.0);
                    let thumb_y = track_top + ratio * (track_h - thumb_h);
                    let thumb_x = w - thumb_w - 3.0;
                    let thumb_color = if active_sb {
                        t.muted_foreground.alpha(if is_dark { 0.55 } else { 0.45 })
                    } else {
                        t.muted_foreground.alpha(if is_dark { 0.25 } else { 0.20 })
                    };
                    p.rounded(
                        Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                        thumb_w * 0.5,
                        thumb_color,
                    );
                }

                // 5) Thin Winc overlay horizontal scrollbar when longest line overflows viewport
                let visible_text_w = (w - text_origin_x - SCROLLBAR_TRACK_W).max(0.0);
                let max_line_w = max_line_units * char_w;
                if max_line_w > visible_text_w + 1.0 && visible_text_w > 32.0 {
                    let canvas_rect = p.response().rect();
                    let over_hsb = pointer_now.is_some_and(|(px, py)| {
                        px >= canvas_rect.x + text_origin_x
                            && px <= canvas_rect.x + w - SCROLLBAR_TRACK_W
                            && py >= canvas_rect.y + h - SCROLLBAR_TRACK_W
                            && py <= canvas_rect.y + h
                    });
                    let active_hsb = hscroll_drag_paint || over_hsb;
                    let total_w = max_line_w + char_w * 3.0;
                    let max_sx = (total_w - visible_text_w).max(1.0);
                    let track_left = text_origin_x;
                    let track_w = (w - track_left - SCROLLBAR_TRACK_W).max(24.0);
                    let thumb_w = (track_w * (visible_text_w / total_w))
                        .max(28.0)
                        .min(track_w);
                    let ratio = (scroll_x / max_sx).clamp(0.0, 1.0);
                    let thumb_x = track_left + ratio * (track_w - thumb_w);
                    let thumb_h = if active_hsb { 6.0 } else { 4.0 };
                    let thumb_y = h - thumb_h - 3.0;
                    let thumb_color = if active_hsb {
                        t.muted_foreground.alpha(if is_dark { 0.55 } else { 0.45 })
                    } else {
                        t.muted_foreground.alpha(if is_dark { 0.25 } else { 0.20 })
                    };
                    p.rounded(
                        Rect::new(thumb_x, thumb_y, thumb_w, thumb_h),
                        thumb_h * 0.5,
                        thumb_color,
                    );
                }
            })
        });
        ui.grab(&res);
        canvas_res = Some(res);
    });

    if file.find.open {
        find_out = find_bar::show_find_bar(file, read_only, avail_w, content_fp_pair, ui);
    }
    });

    let Some(res) = canvas_res else {
        return EditorCanvasOutcome::default();
    };

    if file.pending_focus_editor {
        file.pending_focus_editor = false;
        ui.focus(&res);
    }
    if res.focused() || res.pressed() || find_out.focused_any {
        file.last_focus_tick = next_focus_tick();
    }

    if let Some(m) = measured_metrics {
        file.last_metrics = m;
    }
    let (char_w, line_h) = file.last_metrics;
    let rect = res.rect();
    let (vw, vh) = if measured_viewport.0 > 0.0 {
        measured_viewport
    } else {
        (rect.w, rect.h)
    };
    let gutter_w = gutter_width(digits, char_w);
    let text_origin_x = gutter_w + TEXT_LEFT_GAP;
    let content_h = TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD;
    let max_scroll_y = (content_h - vh).max(0.0);
    let visible_text_w = (vw - text_origin_x - SCROLLBAR_TRACK_W).max(0.0);
    let max_line_w = max_line_units * char_w;
    let max_scroll_x = if max_line_w > visible_text_w + 1.0 {
        (max_line_w - visible_text_w + char_w * 3.0).max(0.0)
    } else {
        0.0
    };
    file.scroll_y = file.scroll_y.clamp(0.0, max_scroll_y);
    file.scroll_x = file.scroll_x.clamp(0.0, max_scroll_x);

    // Pointer cursor, vertical & horizontal scrollbar drag, and mouse selection
    let in_scrollbar = |px: f32| {
        max_scroll_y > 0.0
            && vw > SCROLLBAR_TRACK_W
            && px >= rect.x + vw - SCROLLBAR_TRACK_W
            && px <= rect.x + vw
    };
    let h_track_w = (vw - text_origin_x - SCROLLBAR_TRACK_W).max(24.0);
    let in_h_scrollbar = |px: f32, py: f32| {
        max_scroll_x > 0.0
            && vh > SCROLLBAR_TRACK_W
            && px >= rect.x + text_origin_x
            && px <= rect.x + vw - SCROLLBAR_TRACK_W
            && py >= rect.y + vh - SCROLLBAR_TRACK_W
            && py <= rect.y + vh
    };

    if file.scrollbar_drag_y {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            file.scrollbar_drag_y = false;
        } else if let Some((_, py)) = ui.pointer()
            && vh > 12.0
        {
            let frac = ((py - rect.y - 6.0) / (vh - 12.0)).clamp(0.0, 1.0);
            file.scroll_y = (frac * max_scroll_y).round();
        }
    } else if scrollbar_drag_x {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            scrollbar_drag_x = false;
        } else if let Some((px, _)) = ui.pointer()
            && h_track_w > 1.0
        {
            let frac = ((px - rect.x - text_origin_x) / h_track_w).clamp(0.0, 1.0);
            file.scroll_x = (frac * max_scroll_x).round();
        }
    } else if res.hovered()
        && let Some((px, py)) = ui.pointer()
    {
        if in_scrollbar(px) || in_h_scrollbar(px, py) || px < rect.x + gutter_w {
            ui.set_cursor(CursorIcon::Default);
        } else {
            ui.set_cursor(CursorIcon::Text);
        }
    }

    let point_to_byte =
        |px: f32, py: f32, scroll_x: f32, scroll_y: f32, content: &str, starts: &[usize]| -> usize {
            let rel_y = py - rect.y + scroll_y - TOP_PAD;
            let max_line = starts.len().saturating_sub(1);
            let raw_line = (rel_y / line_h).floor();
            if raw_line > max_line as f32 {
                // Clicking below the last line places caret at EOF (matches Winc & tests).
                return content.len();
            }
            let line_idx = raw_line.clamp(0.0, max_line as f32) as usize;
            let (ls, le) = line_byte_bounds(content, starts, line_idx);
            let line_str = &content[ls..le];
            let rel_x = (px - rect.x - text_origin_x + scroll_x).max(0.0);
            ls + byte_offset_for_x(line_str, rel_x, char_w)
        };

    // Press handling (vertical/horizontal scrollbar, gutter line select, Shift extend, or caret/drag)
    if res.pressed()
        && ui.input().pressed
        && let Some((px, py)) = ui.pointer()
    {
        if in_scrollbar(px) {
            file.scrollbar_drag_y = true;
            if vh > 12.0 {
                let frac = ((py - rect.y - 6.0) / (vh - 12.0)).clamp(0.0, 1.0);
                file.scroll_y = (frac * max_scroll_y).round();
            }
        } else if in_h_scrollbar(px, py) {
            scrollbar_drag_x = true;
            if h_track_w > 1.0 {
                let frac = ((px - rect.x - text_origin_x) / h_track_w).clamp(0.0, 1.0);
                file.scroll_x = (frac * max_scroll_x).round();
            }
        } else if px < rect.x + gutter_w {
            let rel_y = (py - rect.y + file.scroll_y - TOP_PAD).max(0.0);
            let line_idx = (rel_y / line_h)
                .floor()
                .clamp(0.0, line_starts.len().saturating_sub(1) as f32)
                as usize;
            let ls = line_starts[line_idx];
            let next_start = line_starts
                .get(line_idx + 1)
                .copied()
                .unwrap_or(file.content.len());
            file.anchor = ls;
            file.cursor = next_start;
            file.dragging = false;
            file.preferred_col = None;
        } else {
            let byte_pos = point_to_byte(
                px,
                py,
                file.scroll_x,
                file.scroll_y,
                &file.content,
                line_starts,
            );
            file.cursor = byte_pos;
            if !ui.input().shift {
                file.anchor = byte_pos;
            }
            file.dragging = true;
            file.preferred_col = None;
        }
    }

    if file.dragging {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            file.dragging = false;
        } else if let Some((px, py)) = ui.pointer() {
            ui.set_cursor(CursorIcon::Text);
            file.cursor = point_to_byte(
                px,
                py,
                file.scroll_x,
                file.scroll_y,
                &file.content,
                line_starts,
            );
            file.preferred_col = None;
        }
    }

    // Persist horizontal scrollbar drag state in `ui.local_mut`.
    ui.local_mut(hscroll_drag_key, || false, |slot| *slot = scrollbar_drag_x);

    // Double-click selects word; triple-click selects entire line (preserving CRLF boundary).
    if res.clicks() >= 2
        && let Some((px, py)) = ui.pointer()
        && !in_scrollbar(px)
        && !in_h_scrollbar(px, py)
        && px >= rect.x + gutter_w
    {
        let byte_pos = point_to_byte(
            px,
            py,
            file.scroll_x,
            file.scroll_y,
            &file.content,
            line_starts,
        );
        let (line_idx, _) = byte_to_line_col(&file.content, line_starts, byte_pos);
        let (ls, le) = line_byte_bounds(&file.content, line_starts, line_idx);
        if res.clicks() >= 3 {
            file.anchor = ls;
            file.cursor = line_starts
                .get(line_idx + 1)
                .copied()
                .unwrap_or(file.content.len());
        } else {
            let (ws, we) = word_range_in_line(&file.content[ls..le], byte_pos.saturating_sub(ls));
            file.anchor = ls + ws;
            file.cursor = ls + we;
        }
        file.dragging = false;
        file.preferred_col = None;
    }

    // Smooth wheel / trackpad scrolling (cpui: scroll > 0 = down, scroll_x > 0 = right)
    if res.hovered() {
        let sy = ui.input().scroll;
        let sx = ui.input().scroll_x;
        if sy.abs() > f32::EPSILON && max_scroll_y > 0.0 {
            file.scroll_y = (file.scroll_y + sy).clamp(0.0, max_scroll_y);
        }
        if sx.abs() > f32::EPSILON && max_scroll_x > 0.0 {
            file.scroll_x = (file.scroll_x + sx).clamp(0.0, max_scroll_x);
        }
    }

    // Keyboard / IME / Context Menu actions
    let now = ui.input().time.unwrap_or_else(Instant::now);
    let mut undo_coalesce = ui.local(undo_coalesce_key, UndoCoalesceSlot::default);
    let mut edited = find_out.edited;
    let mut moved = false;
    let mut want_copy = false;
    let mut want_cut = false;
    let mut want_paste = false;
    let mut want_select_all = false;
    let mut want_undo = false;
    let mut want_redo = false;
    let mut want_toggle_comment = false;
    let mut want_move_lines: isize = 0;
    let mut want_delete_lines = false;
    let mut want_dup_or_next = false;

    if find_out.edited {
        undo_coalesce.active = None;
    }

    if res.focused() {
        if file.find.open && ui.take_key(Key::Escape) {
            file.find.open = false;
        }

        let mut ime_pasted = false;
        if !read_only
            && let Some(ime) = ui.ime_on(&res)
        {
            ime_pasted = ime.pasted();
            if !ime.text().is_empty() {
                let normalized = ime.text().replace("\r\n", "\n").replace('\r', "\n");
                let single_char_typing = !ime_pasted
                    && ordered_selection(file.anchor, file.cursor).is_none()
                    && normalized.chars().count() == 1
                    && !normalized.chars().next().is_some_and(char::is_whitespace);
                if !ime_pasted && normalized.len() == 1 {
                    let ch = normalized.as_bytes()[0] as char;
                    if try_auto_pair_input(file, ch) {
                        undo_coalesce.active = None;
                        edited = true;
                        moved = true;
                    } else {
                        if single_char_typing {
                            push_undo_coalesced(
                                file,
                                &mut undo_coalesce,
                                UndoBurstKind::InsertChar,
                                now,
                            );
                        } else {
                            undo_coalesce.active = None;
                            push_undo(file);
                        }
                        replace_selection(file, &normalized);
                        if single_char_typing {
                            record_undo_burst(
                                &mut undo_coalesce,
                                UndoBurstKind::InsertChar,
                                now,
                                file.cursor,
                                file.content.len(),
                            );
                        }
                        edited = true;
                        moved = true;
                    }
                } else {
                    if single_char_typing {
                        push_undo_coalesced(
                            file,
                            &mut undo_coalesce,
                            UndoBurstKind::InsertChar,
                            now,
                        );
                    } else {
                        undo_coalesce.active = None;
                        push_undo(file);
                    }
                    replace_selection(file, &normalized);
                    if single_char_typing {
                        record_undo_burst(
                            &mut undo_coalesce,
                            UndoBurstKind::InsertChar,
                            now,
                            file.cursor,
                            file.content.len(),
                        );
                    }
                    edited = true;
                    moved = true;
                }
            }
        }

        // Check Alt+Up / Alt+Down and Mod+/, Mod+Shift+K, Mod+D before plain arrow handling.
        for sc in &ui.input().shortcuts {
            let cmd = if cfg!(target_os = "macos") {
                sc.mods.cmd && !sc.mods.ctrl && !sc.mods.alt
            } else {
                sc.mods.ctrl && !sc.mods.cmd && !sc.mods.alt
            };
            let plain_alt = sc.mods.alt && !sc.mods.ctrl && !sc.mods.cmd && !sc.mods.shift;
            if plain_alt && !read_only {
                match sc.key {
                    KeyCode::Named(Key::Up) => want_move_lines = -1,
                    KeyCode::Named(Key::Down) => want_move_lines = 1,
                    _ => {}
                }
                continue;
            }
            if !cmd {
                continue;
            }
            if let KeyCode::Char(c) = sc.key {
                match (c.to_ascii_lowercase(), sc.mods.shift) {
                    ('a', false) => want_select_all = true,
                    ('c', false) => want_copy = true,
                    ('x', false) if !read_only => want_cut = true,
                    ('v', false) if !read_only && !ime_pasted => want_paste = true,
                    ('z', false) if !read_only => want_undo = true,
                    ('z', true) | ('y', false) if !read_only => want_redo = true,
                    ('/', false) if !read_only => want_toggle_comment = true,
                    ('k', true) if !read_only => want_delete_lines = true,
                    ('d', false) if !read_only => want_dup_or_next = true,
                    _ => {}
                }
            }
        }

        let shift = ui.input().shift;
        if !read_only && ui.take_key(Key::Tab) {
            undo_coalesce.active = None;
            if shift {
                if unindent_selected_lines(file) {
                    edited = true;
                    moved = true;
                }
            } else if ordered_selection(file.anchor, file.cursor)
                .is_some_and(|r| file.content[r].contains('\n'))
            {
                push_undo(file);
                indent_selected_lines(file);
                edited = true;
                moved = true;
            } else {
                push_undo(file);
                replace_selection(file, "  ");
                edited = true;
                moved = true;
            }
        }

        if !read_only && ui.key_pressed_on(&res, Key::Enter) {
            undo_coalesce.active = None;
            push_undo(file);
            let indent = current_line_indent(&file.content, file.cursor.min(file.anchor));
            let mut insertion = String::with_capacity(1 + indent.len());
            insertion.push('\n');
            insertion.push_str(indent);
            replace_selection(file, &insertion);
            edited = true;
            moved = true;
        }

        if !read_only && ui.key_pressed_on(&res, Key::Backspace) {
            let word_del = ui.input().command || ui.input().shortcuts.iter().any(|s| {
                matches!(s.key, KeyCode::Named(Key::Backspace)) && (s.mods.alt || s.mods.ctrl)
            });
            if word_del && cfg!(target_os = "macos") && ui.input().command {
                // Cmd+Backspace deletes to line start
                let (li, _) = byte_to_line_col(&file.content, line_starts, file.cursor);
                let ls = line_starts[li];
                if file.cursor > ls || file.anchor != file.cursor {
                    undo_coalesce.active = None;
                    push_undo(file);
                    if file.anchor == file.cursor {
                        file.anchor = ls;
                    }
                    replace_selection(file, "");
                    edited = true;
                    moved = true;
                }
            } else if ordered_selection(file.anchor, file.cursor).is_some() {
                undo_coalesce.active = None;
                push_undo(file);
                replace_selection(file, "");
                edited = true;
                moved = true;
            } else if !word_del && try_backspace_pair(file) {
                undo_coalesce.active = None;
                edited = true;
                moved = true;
            } else if file.cursor > 0 {
                if word_del {
                    undo_coalesce.active = None;
                    push_undo(file);
                } else {
                    push_undo_coalesced(file, &mut undo_coalesce, UndoBurstKind::Backspace, now);
                }
                let prev = if word_del {
                    prev_word_boundary(&file.content, file.cursor)
                } else {
                    prev_char_boundary(&file.content, file.cursor)
                };
                file.anchor = prev;
                replace_selection(file, "");
                if !word_del {
                    record_undo_burst(
                        &mut undo_coalesce,
                        UndoBurstKind::Backspace,
                        now,
                        file.cursor,
                        file.content.len(),
                    );
                }
                edited = true;
                moved = true;
            }
        }

        if !read_only && ui.key_pressed_on(&res, Key::Delete) {
            if ordered_selection(file.anchor, file.cursor).is_some() {
                undo_coalesce.active = None;
                push_undo(file);
                replace_selection(file, "");
                edited = true;
                moved = true;
            } else if file.cursor < file.content.len() {
                push_undo_coalesced(file, &mut undo_coalesce, UndoBurstKind::Delete, now);
                let next = next_char_boundary(&file.content, file.cursor);
                file.anchor = next;
                replace_selection(file, "");
                record_undo_burst(
                    &mut undo_coalesce,
                    UndoBurstKind::Delete,
                    now,
                    file.cursor,
                    file.content.len(),
                );
                edited = true;
                moved = true;
            }
        }

        if ui.key_pressed_on(&res, Key::Left) {
            if !shift && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
                file.cursor = sel.start;
                file.anchor = sel.start;
            } else {
                file.cursor = prev_char_boundary(&file.content, file.cursor);
                if !shift {
                    file.anchor = file.cursor;
                }
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Right) {
            if !shift && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
                file.cursor = sel.end;
                file.anchor = sel.end;
            } else {
                file.cursor = next_char_boundary(&file.content, file.cursor);
                if !shift {
                    file.anchor = file.cursor;
                }
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::WordLeft) {
            file.cursor = prev_word_boundary(&file.content, file.cursor);
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::WordRight) {
            file.cursor = next_word_boundary(&file.content, file.cursor);
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::Home) {
            let (li, _) = byte_to_line_col(&file.content, line_starts, file.cursor);
            let (ls, le) = line_byte_bounds(&file.content, line_starts, li);
            let first_non_ws = ls
                + file.content[ls..le]
                    .bytes()
                    .position(|b| !b.is_ascii_whitespace())
                    .unwrap_or(0);
            file.cursor = if file.cursor == first_non_ws { ls } else { first_non_ws };
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::End) {
            let (li, _) = byte_to_line_col(&file.content, line_starts, file.cursor);
            let (_, le) = line_byte_bounds(&file.content, line_starts, li);
            file.cursor = le;
            if !shift {
                file.anchor = file.cursor;
            }
            file.preferred_col = None;
            moved = true;
        }
        if want_move_lines == 0 && ui.key_pressed_on(&res, Key::Up) {
            move_vertical(file, line_starts, -1, shift);
            moved = true;
        }
        if want_move_lines == 0 && ui.key_pressed_on(&res, Key::Down) {
            move_vertical(file, line_starts, 1, shift);
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::PageUp) {
            let step = ((vh / line_h).floor() as isize).max(1);
            move_vertical(file, line_starts, -step, shift);
            moved = true;
        }
        if ui.key_pressed_on(&res, Key::PageDown) {
            let step = ((vh / line_h).floor() as isize).max(1);
            move_vertical(file, line_starts, step, shift);
            moved = true;
        }

        if ui.key_pressed_on(&res, Key::SelectAll) {
            want_select_all = true;
        }
        if ui.key_pressed_on(&res, Key::Copy) {
            want_copy = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Cut) {
            want_cut = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Undo) {
            want_undo = true;
        }
        if !read_only && ui.key_pressed_on(&res, Key::Redo) {
            want_redo = true;
        }
    }

    // Never eagerly clone selected_text on every pass: only slice & clone when a plugin action is
    // actually clicked inside the context menu.
    let current_sel = ordered_selection(file.anchor, file.cursor);
    let has_sel = current_sel.is_some();
    let can_undo = !read_only && !file.undo_stack.is_empty();
    let can_redo = !read_only && !file.redo_stack.is_empty();
    let mut ai_action: Option<AiContextAction> = None;
    let mut plugin_action: Option<(PluginMenuInvocation, Option<String>)> = None;
    let mut plugin_selection_range: Option<Range<usize>> = None;
    let sel_line_range = current_sel.as_ref().map(|r| {
        let (start_line, _) = byte_to_line_col(&file.content, line_starts, r.start);
        let end_byte = if r.end > r.start {
            prev_char_boundary(&file.content, r.end).max(r.start)
        } else {
            r.start
        };
        let (end_line, _) = byte_to_line_col(&file.content, line_starts, end_byte);
        (start_line + 1, end_line + 1)
    });
    ui.context_menu(&res).children(|ui| {
        if read_only
            && let Some(rep_label) = send_to_repeater_label
        {
            if ui.menu_item(rep_label).icon(IconName::Send).clicked() {
                send_to_repeater_clicked = true;
            }
            ui.menu_separator();
        }
        if !read_only {
            if ui.menu_item("撤销").disabled(!can_undo).clicked() {
                want_undo = true;
            }
            if ui.menu_item("重做").disabled(!can_redo).clicked() {
                want_redo = true;
            }
            ui.menu_separator();
            if ui
                .menu_item("剪切")
                .icon(IconName::Scissors)
                .disabled(!has_sel)
                .clicked()
            {
                want_cut = true;
            }
        }
        let copy_label = if has_sel {
            "复制选中内容"
        } else {
            copy_all_label
        };
        if ui.menu_item(copy_label).icon(IconName::Copy).clicked() {
            want_copy = true;
        }
        if !read_only && ui.menu_item("粘贴").icon(IconName::Clipboard).clicked() {
            want_paste = true;
        }
        if ui.menu_item("全选").clicked() {
            want_select_all = true;
        }
        if !read_only
            && let Some(rep_label) = send_to_repeater_label
        {
            ui.menu_separator();
            if ui.menu_item(rep_label).icon(IconName::Send).clicked() {
                send_to_repeater_clicked = true;
            }
        }
        extra_menu(ui);
        if let Some(inv) = show_plugin_menu_items(
            ui,
            plugin_target,
            editor_plugin_actions,
            has_sel,
            true,
        ) {
            let sel_text = current_sel.clone().map(|r| file.content[r].to_owned());
            if !read_only {
                plugin_selection_range = current_sel.clone();
            }
            plugin_action = Some((inv, sel_text));
        }
        let sel_slice = current_sel.as_ref().map(|r| &file.content[r.clone()]);
        if let Some(act) = show_ai_context_submenu(ui, is_http_message, sel_slice, sel_line_range, true) {
            ai_action = Some(act);
        }
        if show_save_item {
            ui.menu_separator();
            if ui
                .menu_item("保存")
                .icon(IconName::Save)
                .disabled(!file.dirty)
                .clicked()
            {
                save_clicked = true;
            }
        }
    });

    if want_select_all {
        file.anchor = 0;
        file.cursor = file.content.len();
        file.preferred_col = None;
    }
    if want_copy {
        if let Some(sel) = ordered_selection(file.anchor, file.cursor) {
            clipboard.write_text(ui, &file.content[sel]);
        } else if is_http_message {
            clipboard.write_text(ui, &file.content);
        } else {
            // Winc/VSCode convention: copy current line when no selection.
            let (li, _) = byte_to_line_col(&file.content, line_starts, file.cursor);
            let (ls, le) = line_byte_bounds(&file.content, line_starts, li);
            let mut line_copy = file.content[ls..le].to_owned();
            line_copy.push('\n');
            clipboard.write_text(ui, &line_copy);
        }
    }
    if want_cut && let Some(sel) = ordered_selection(file.anchor, file.cursor) {
        clipboard.write_text(ui, &file.content[sel]);
        undo_coalesce.active = None;
        push_undo(file);
        replace_selection(file, "");
        edited = true;
        moved = true;
    }
    if want_paste
        && let Some(text) = clipboard.read_text(ui)
        && !text.is_empty()
    {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        undo_coalesce.active = None;
        push_undo(file);
        replace_selection(file, &normalized);
        edited = true;
        moved = true;
    }
    if want_undo && let Some(prev) = file.undo_stack.pop() {
        undo_coalesce.active = None;
        file.redo_stack.push(EditorSnapshot {
            content: file.content.clone(),
            cursor: file.cursor,
            anchor: file.anchor,
        });
        file.content = prev.content;
        file.cursor = prev.cursor;
        file.anchor = prev.anchor;
        file.clamp_offsets();
        file.preferred_col = None;
        edited = true;
        moved = true;
    }
    if want_redo && let Some(next) = file.redo_stack.pop() {
        undo_coalesce.active = None;
        file.undo_stack.push(EditorSnapshot {
            content: file.content.clone(),
            cursor: file.cursor,
            anchor: file.anchor,
        });
        file.content = next.content;
        file.cursor = next.cursor;
        file.anchor = next.anchor;
        file.clamp_offsets();
        file.preferred_col = None;
        edited = true;
        moved = true;
    }

    if want_toggle_comment && toggle_line_comment(file, lang) {
        undo_coalesce.active = None;
        edited = true;
        moved = true;
    }
    if want_move_lines != 0 && move_selected_lines(file, want_move_lines) {
        undo_coalesce.active = None;
        edited = true;
        moved = true;
    }
    if want_delete_lines && delete_selected_lines(file) {
        undo_coalesce.active = None;
        edited = true;
        moved = true;
    }
    if want_dup_or_next {
        let (did_edit, did_move) = duplicate_or_select_next(file);
        if did_edit {
            undo_coalesce.active = None;
            edited = true;
        }
        if did_move {
            moved = true;
        }
    }

    if !edited && moved {
        // Explicit caret navigation breaks typing-burst coalescing.
        undo_coalesce.active = None;
    }
    ui.local_mut(undo_coalesce_key, UndoCoalesceSlot::default, |slot| {
        *slot = undo_coalesce;
    });

    let need_center = file.pending_center_caret;
    let need_reveal_find = file.find.pending_reveal_current || find_out.navigated;
    let need_scroll_caret = file.pending_scroll_to_caret;
    let need_caret_scroll = vh > 0.0
        && vw > 0.0
        && (need_center || need_reveal_find || need_scroll_caret || moved);

    if edited {
        file.find.cache_valid = false;
        let now_dirty = file.content != file.saved_content;
        if now_dirty != file.dirty {
            file.dirty = now_dirty;
            dirty_update = Some(now_dirty);
        }
        if need_caret_scroll {
            // Re-scan once for caret scrolling and immediately warm `EditorDocCacheSlot` with the
            // resulting layout snapshot so the follow-up convergence pass does ZERO redundant full
            // document scan.
            let (fresh_starts, fresh_max_units, fresh_crlf) = scan_document_layout(&file.content);
            file.pending_center_caret = false;
            file.find.pending_reveal_current = false;
            file.pending_scroll_to_caret = false;
            if need_center {
                center_caret_in_viewport(
                    file,
                    &fresh_starts,
                    fresh_max_units,
                    vw,
                    vh,
                    char_w,
                    line_h,
                );
            } else if need_reveal_find && file.find.open {
                reveal_match_with_occlusion(
                    file,
                    &fresh_starts,
                    fresh_max_units,
                    vw,
                    vh,
                    char_w,
                    line_h,
                );
            } else {
                ensure_caret_visible(
                    file,
                    &fresh_starts,
                    fresh_max_units,
                    vw,
                    vh,
                    char_w,
                    line_h,
                );
            }
            let fresh_fp = ContentFingerprint::compute(&file.content, 0, 0);
            let fresh_http_body = if is_http_message {
                detect_http_body_section(&file.content)
            } else {
                (usize::MAX, SyntaxLang::Plain)
            };
            let fresh_fuzz = if is_http_message {
                find_fuzz_marker_ranges(&file.content)
            } else {
                Vec::new()
            };
            ui.local_mut(cache_key, EditorDocCacheSlot::default, |slot| {
                slot.fp = fresh_fp;
                slot.path_hash = path_hash;
                slot.is_http_message = is_http_message;
                slot.valid = true;
                slot.rev = slot.rev.wrapping_add(1);
                slot.snapshot = Some(Arc::new(EditorDocSnapshot {
                    line_starts: fresh_starts,
                    max_line_units: fresh_max_units,
                    has_crlf: fresh_crlf,
                    lang,
                    http_body_section: fresh_http_body,
                    fuzz_marker_ranges: fresh_fuzz,
                    line_spans: Mutex::new(HashMap::with_capacity(64)),
                }));
            });
        } else {
            ui.local_mut(cache_key, EditorDocCacheSlot::default, |slot| {
                slot.valid = false;
            });
        }
    } else if need_caret_scroll {
        file.pending_center_caret = false;
        file.find.pending_reveal_current = false;
        file.pending_scroll_to_caret = false;
        if need_center {
            center_caret_in_viewport(file, line_starts, max_line_units, vw, vh, char_w, line_h);
        } else if need_reveal_find && file.find.open {
            reveal_match_with_occlusion(file, line_starts, max_line_units, vw, vh, char_w, line_h);
        } else {
            ensure_caret_visible(file, line_starts, max_line_units, vw, vh, char_w, line_h);
        }
    }

    let caret_screen_rect = measured_caret_local
        .map(|(cx, cy, lh)| Rect::new(rect.x + cx, rect.y + cy, 1.5, lh));
    EditorCanvasOutcome {
        dirty_changed: dirty_update,
        edited,
        focused: res.focused(),
        caret_screen_rect,
        canvas_rect: rect,
        save_clicked,
        send_to_repeater_clicked,
        ai_action,
        plugin_action,
        plugin_selection_range,
        markdown_link: None,
    }
}

fn gutter_width(digits: usize, char_w: f32) -> f32 {
    (GUTTER_LEFT_PAD + (digits as f32) * char_w + GUTTER_RIGHT_PAD).max(46.0)
}

fn measure_prefix(p: &cpui::Painter<'_>, font: Font, s: &str) -> f32 {
    if s.is_empty() {
        0.0
    } else {
        p.measure(font, s)
    }
}

fn line_byte_bounds(content: &str, starts: &[usize], line_idx: usize) -> (usize, usize) {
    let start = starts[line_idx];
    let mut end = if line_idx + 1 < starts.len() {
        starts[line_idx + 1].saturating_sub(1)
    } else {
        content.len()
    };
    if end > start && content.as_bytes().get(end - 1) == Some(&b'\r') {
        end -= 1;
    }
    (start, end)
}

fn byte_to_line_col(content: &str, starts: &[usize], byte_pos: usize) -> (usize, usize) {
    let mut pos = byte_pos.min(content.len());
    while pos > 0 && !content.is_char_boundary(pos) {
        pos -= 1;
    }
    let line_idx = match starts.binary_search(&pos) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let ls = starts[line_idx];
    let col = content[ls..pos].chars().count();
    (line_idx, col)
}

fn ordered_selection(anchor: usize, cursor: usize) -> Option<Range<usize>> {
    if anchor == cursor {
        None
    } else if anchor < cursor {
        Some(anchor..cursor)
    } else {
        Some(cursor..anchor)
    }
}

/// Returns `true` for East Asian Wide / Fullwidth / Emoji characters that occupy 2 monospace cells
/// (whereas Latin accented letters `é`, box drawing `─`, arrows `→`, and punctuation `—` are 1 cell).
#[inline]
fn is_wide_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFF
    )
}

#[inline]
fn char_visual_units(ch: char) -> f32 {
    if ch == '\t' {
        2.0
    } else if ch.is_ascii() || !is_wide_char(ch) {
        1.0
    } else {
        2.0
    }
}

fn line_visual_units(line: &str) -> f32 {
    if line.is_ascii() && !line.contains('\t') {
        return line.len() as f32;
    }
    let mut acc = 0.0f32;
    for ch in line.chars() {
        acc += char_visual_units(ch);
    }
    acc
}

fn line_visual_width(line: &str, char_w: f32) -> f32 {
    line_visual_units(line) * char_w
}

fn byte_offset_for_x(line: &str, rel_x: f32, char_w: f32) -> usize {
    let mut acc = 0.0f32;
    for (idx, ch) in line.char_indices() {
        let w = char_visual_units(ch) * char_w;
        if rel_x < acc + w * 0.5 {
            return idx;
        }
        acc += w;
    }
    line.len()
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_range_in_line(line: &str, byte_in_line: usize) -> (usize, usize) {
    if line.is_empty() {
        return (0, 0);
    }
    let pos = byte_in_line.min(line.len());
    let mut cur = pos;
    if cur == line.len() {
        cur = prev_char_boundary(line, cur);
    }
    let Some(ch) = line[cur..].chars().next() else {
        return (pos, pos);
    };
    let want_word = is_word_char(ch);
    let mut start = cur;
    while start > 0 {
        let prev = prev_char_boundary(line, start);
        if line[prev..start]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            start = prev;
        } else {
            break;
        }
    }
    let mut end = next_char_boundary(line, cur);
    while end < line.len() {
        if line[end..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            end = next_char_boundary(line, end);
        } else {
            break;
        }
    }
    (start, end)
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    if i >= s.len() {
        return s.len();
    }
    i += 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = prev_char_boundary(s, idx);
    while i > 0 && s[i..].chars().next().is_some_and(char::is_whitespace) {
        i = prev_char_boundary(s, i);
    }
    let want_word = s[i..].chars().next().is_some_and(is_word_char);
    while i > 0 {
        let p = prev_char_boundary(s, i);
        if s[p..i]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            i = p;
        } else {
            break;
        }
    }
    i
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i < s.len() && s[i..].chars().next().is_some_and(char::is_whitespace) {
        i = next_char_boundary(s, i);
    }
    let want_word = s[i..].chars().next().is_some_and(is_word_char);
    while i < s.len() {
        if s[i..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && is_word_char(c) == want_word)
        {
            i = next_char_boundary(s, i);
        } else {
            break;
        }
    }
    i
}

fn push_undo(file: &mut FileTabState) {
    if file.undo_stack.len() >= MAX_UNDO_HISTORY {
        file.undo_stack.remove(0);
    }
    file.undo_stack.push(EditorSnapshot {
        content: file.content.clone(),
        cursor: file.cursor,
        anchor: file.anchor,
    });
    file.redo_stack.clear();
}

/// Pushes an undo snapshot unless we are continuing a rapid (`< 300ms`) single-character typing
/// or deletion burst at the exact adjacent cursor position, avoiding repeated full-file clones
/// per keystroke while preserving exact `EditorSnapshot` compatibility.
fn push_undo_coalesced(
    file: &mut FileTabState,
    slot: &mut UndoCoalesceSlot,
    kind: UndoBurstKind,
    now: Instant,
) {
    if let Some((prev_kind, prev_at, exp_cursor, exp_len)) = slot.active
        && prev_kind == kind
        && now.saturating_duration_since(prev_at) <= UNDO_COALESCE_WINDOW
        && file.cursor == exp_cursor
        && file.content.len() == exp_len
        && !file.undo_stack.is_empty()
    {
        file.redo_stack.clear();
        return;
    }
    push_undo(file);
}

#[inline]
fn record_undo_burst(
    slot: &mut UndoCoalesceSlot,
    kind: UndoBurstKind,
    now: Instant,
    cursor_after: usize,
    len_after: usize,
) {
    slot.active = Some((kind, now, cursor_after, len_after));
}

fn replace_selection(file: &mut FileTabState, replacement: &str) {
    let (start, end) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    file.content.replace_range(start..end, replacement);
    let next = start + replacement.len();
    file.cursor = next;
    file.anchor = next;
    file.preferred_col = None;
}

fn current_line_indent(content: &str, pos: usize) -> &str {
    let clamped = pos.min(content.len());
    let ls = content[..clamped].rfind('\n').map_or(0, |i| i + 1);
    let rest = &content[ls..clamped];
    let ws_len = rest
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &rest[..ws_len]
}

fn indent_selected_lines(file: &mut FileTabState) {
    let reversed = file.anchor > file.cursor;
    let (sel_start, sel_end) = if reversed {
        (file.cursor, file.anchor)
    } else {
        (file.anchor, file.cursor)
    };
    let line_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    // When selection ends right after a `\n` (col 0 of the next line, e.g. gutter or triple-click),
    // do not indent that trailing unselected line.
    let effective_end =
        if sel_end > line_start && file.content.as_bytes()[sel_end - 1] == b'\n' {
            sel_end - 1
        } else {
            sel_end
        };
    let mut out = String::with_capacity(file.content.len() + 32);
    out.push_str(&file.content[..line_start]);
    let mut added_before_start = 0usize;
    let mut total_added = 0usize;
    for (idx, seg) in file.content[line_start..effective_end].split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("  ");
        out.push_str(seg);
        if idx == 0 {
            added_before_start = 2;
        }
        total_added += 2;
    }
    out.push_str(&file.content[effective_end..]);
    file.content = out;
    let new_start = sel_start + added_before_start;
    let new_end = sel_end + total_added;
    if reversed {
        file.cursor = new_start;
        file.anchor = new_end;
    } else {
        file.anchor = new_start;
        file.cursor = new_end;
    }
}

/// Unindents the selected lines (or the current line when there is no selection).
/// Returns `true` only if at least one byte was removed (avoiding no-op undo snapshots).
fn unindent_selected_lines(file: &mut FileTabState) -> bool {
    let reversed = file.anchor > file.cursor;
    let (sel_start, sel_end) = if reversed {
        (file.cursor, file.anchor)
    } else {
        (file.anchor, file.cursor)
    };
    let line_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    let ends_at_next_line_col0 =
        sel_end > sel_start && file.content.as_bytes()[sel_end - 1] == b'\n';
    let block_end = if ends_at_next_line_col0 {
        sel_end - 1
    } else {
        file.content[sel_end..]
            .find('\n')
            .map_or(file.content.len(), |p| sel_end + p)
    };

    let mut out = String::with_capacity(file.content.len());
    out.push_str(&file.content[..line_start]);
    let mut removed_first = 0usize;
    let mut removed_before_end = 0usize;
    let mut total_removed = 0usize;
    let mut cur_line_start = line_start;

    for (idx, seg) in file.content[line_start..block_end].split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let strip = if seg.starts_with("  ") {
            2
        } else if seg.starts_with(' ') || seg.starts_with('\t') {
            1
        } else {
            0
        };
        out.push_str(&seg[strip..]);
        if idx == 0 {
            removed_first = strip;
        }
        let seg_end = cur_line_start + seg.len();
        if sel_end > cur_line_start {
            if sel_end <= seg_end {
                removed_before_end += strip.min(sel_end - cur_line_start);
            } else {
                removed_before_end += strip;
            }
        }
        total_removed += strip;
        cur_line_start = seg_end + 1;
    }

    if total_removed == 0 {
        return false;
    }

    out.push_str(&file.content[block_end..]);
    push_undo(file);
    file.content = out;
    let new_start = sel_start.saturating_sub(removed_first.min(sel_start - line_start));
    let new_end = if ends_at_next_line_col0 {
        sel_end.saturating_sub(total_removed)
    } else {
        sel_end.saturating_sub(removed_before_end)
    };
    if reversed {
        file.cursor = new_start;
        file.anchor = new_end;
    } else {
        file.anchor = new_start;
        file.cursor = new_end;
    }
    true
}

fn move_vertical(file: &mut FileTabState, starts: &[usize], delta: isize, extend: bool) {
    let (cur_line, cur_col) = byte_to_line_col(&file.content, starts, file.cursor);
    let target_col = file.preferred_col.unwrap_or(cur_col);
    file.preferred_col = Some(target_col);
    let max_line = starts.len().saturating_sub(1) as isize;
    let next_line = (cur_line as isize + delta).clamp(0, max_line) as usize;
    let (ls, le) = line_byte_bounds(&file.content, starts, next_line);
    let line_str = &file.content[ls..le];
    let byte_off = line_str
        .char_indices()
        .nth(target_col)
        .map_or(line_str.len(), |(idx, _)| idx);
    file.cursor = ls + byte_off;
    if !extend {
        file.anchor = file.cursor;
    }
}

fn ensure_caret_visible(
    file: &mut FileTabState,
    starts: &[usize],
    max_line_units: f32,
    vw: f32,
    vh: f32,
    char_w: f32,
    line_h: f32,
) {
    let line_count = starts.len().max(1);
    let (li, _) = byte_to_line_col(&file.content, starts, file.cursor);
    let cy = TOP_PAD + (li as f32) * line_h;
    if cy < file.scroll_y + TOP_PAD {
        file.scroll_y = (cy - TOP_PAD).max(0.0);
    } else if cy + line_h > file.scroll_y + vh - 8.0 {
        let max_scroll = (TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD - vh).max(0.0);
        file.scroll_y = (cy + line_h - vh + 12.0).clamp(0.0, max_scroll);
    }

    let gutter_w = gutter_width(decimal_digits(line_count).max(2), char_w);
    let text_w = (vw - gutter_w - TEXT_LEFT_GAP - SCROLLBAR_TRACK_W).max(40.0);
    let (ls, le) = line_byte_bounds(&file.content, starts, li);
    let col_bytes = file.cursor.saturating_sub(ls).min(le - ls);
    let cx = line_visual_width(&file.content[ls..ls + col_bytes], char_w);
    let max_line_w = max_line_units * char_w;
    let max_scroll_x = if max_line_w > text_w + 1.0 {
        (max_line_w - text_w + char_w * 3.0).max(0.0)
    } else {
        0.0
    };
    if cx < file.scroll_x {
        file.scroll_x = (cx - char_w * 4.0).clamp(0.0, max_scroll_x);
    } else if cx > file.scroll_x + text_w - char_w * 2.0 {
        file.scroll_x = (cx - text_w + char_w * 6.0).clamp(0.0, max_scroll_x);
    } else {
        file.scroll_x = file.scroll_x.clamp(0.0, max_scroll_x);
    }
}

/// Centers the active caret vertically in the viewport (used on search jump / Quick Open / Go to Line).
fn center_caret_in_viewport(
    file: &mut FileTabState,
    starts: &[usize],
    max_line_units: f32,
    vw: f32,
    vh: f32,
    char_w: f32,
    line_h: f32,
) {
    let line_count = starts.len().max(1);
    let (li, _) = byte_to_line_col(&file.content, starts, file.cursor);
    let cy = TOP_PAD + (li as f32) * line_h;
    let max_scroll = (TOP_PAD + (line_count as f32) * line_h + BOTTOM_PAD - vh).max(0.0);
    file.scroll_y = (cy - vh * 0.42).clamp(0.0, max_scroll);
    ensure_caret_visible(file, starts, max_line_units, vw, vh, char_w, line_h);
}

/// Occlusion-aware scroll reveal for in-file Find navigation: if the active match is off-screen
/// OR sits underneath the top-right floating Find/Replace bar, centers it vertically in the viewport.
fn reveal_match_with_occlusion(
    file: &mut FileTabState,
    starts: &[usize],
    max_line_units: f32,
    vw: f32,
    vh: f32,
    char_w: f32,
    line_h: f32,
) {
    let line_count = starts.len().max(1);
    let (li, _) = byte_to_line_col(&file.content, starts, file.cursor);
    let cy = TOP_PAD + (li as f32) * line_h;
    let bar_w = FIND_BAR_WIDTH.min((vw - 28.0).max(280.0));
    let narrow_find_bar = bar_w < 430.0;
    let bar_h = if file.find.replace_open {
        FIND_BAR_HEIGHT_DOUBLE
    } else {
        FIND_BAR_HEIGHT_SINGLE
    } + if narrow_find_bar { 30.0 } else { 0.0 };
    let bar_left = (vw - bar_w - 14.0).max(0.0);
    let gutter_w = gutter_width(decimal_digits(line_count).max(2), char_w);
    let text_origin_x = gutter_w + TEXT_LEFT_GAP;
    let (ls, le) = line_byte_bounds(&file.content, starts, li);
    let col_bytes = file.cursor.saturating_sub(ls).min(le - ls);
    let match_right_x =
        text_origin_x + line_visual_width(&file.content[ls..ls + col_bytes], char_w) - file.scroll_x;
    let rel_y = cy - file.scroll_y;
    let off_screen = rel_y < TOP_PAD || rel_y + line_h > vh - 8.0;
    let occluded = match_right_x > bar_left - 8.0 && rel_y < bar_h + 16.0;
    if off_screen || occluded {
        center_caret_in_viewport(file, starts, max_line_units, vw, vh, char_w, line_h);
    } else {
        ensure_caret_visible(file, starts, max_line_units, vw, vh, char_w, line_h);
    }
}

/// Counts leading indentation columns (tabs count as 2 columns matching the editor's tab width).
fn leading_indent_cols(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 2,
            _ => break,
        }
    }
    cols
}

/// Computes the active indent-guide block `(guide_level, start_line, end_line)` around `cursor_line`.
fn compute_active_indent_block(
    content: &str,
    starts: &[usize],
    cursor_line: usize,
) -> Option<(usize, usize, usize)> {
    let total = starts.len();
    if cursor_line >= total {
        return None;
    }
    let (ls, le) = line_byte_bounds(content, starts, cursor_line);
    let cur_cols = leading_indent_cols(&content[ls..le]);
    let level = cur_cols / 2;
    if level == 0 {
        return None;
    }
    let min_cols = level * 2;
    let mut top = cursor_line;
    let mut steps = 0usize;
    while top > 0 && steps < 200 {
        let (pls, ple) = line_byte_bounds(content, starts, top - 1);
        let prev = &content[pls..ple];
        if prev.trim().is_empty() || leading_indent_cols(prev) >= min_cols {
            top -= 1;
            steps += 1;
        } else {
            break;
        }
    }
    let mut bot = cursor_line;
    steps = 0;
    while bot + 1 < total && steps < 200 {
        let (nls, nle) = line_byte_bounds(content, starts, bot + 1);
        let next = &content[nls..nle];
        if next.trim().is_empty() || leading_indent_cols(next) >= min_cols {
            bot += 1;
            steps += 1;
        } else {
            break;
        }
    }
    Some((level, top, bot))
}

/// Finds matching `()` / `[]` / `{}` bracket byte offsets around `cursor` (bounded to 64 KiB scan).
fn find_matching_bracket(content: &str, cursor: usize) -> Option<(usize, usize)> {
    const MAX_SCAN: usize = 65_536;
    let bytes = content.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut candidates = [None, None];
    if cursor < bytes.len() && is_bracket_byte(bytes[cursor]) {
        candidates[0] = Some(cursor);
    }
    if cursor > 0 && is_bracket_byte(bytes[cursor - 1]) {
        candidates[1] = Some(cursor - 1);
    }
    for pos in candidates.into_iter().flatten() {
        let b = bytes[pos];
        let (partner, forward) = match b {
            b'(' => (b')', true),
            b'[' => (b']', true),
            b'{' => (b'}', true),
            b')' => (b'(', false),
            b']' => (b'[', false),
            b'}' => (b'{', false),
            _ => continue,
        };
        let mut depth = 1i32;
        if forward {
            let end = (pos + 1 + MAX_SCAN).min(bytes.len());
            for (i, &c) in bytes.iter().enumerate().take(end).skip(pos + 1) {
                if c == b {
                    depth += 1;
                } else if c == partner {
                    depth -= 1;
                    if depth == 0 {
                        return Some((pos, i));
                    }
                }
            }
        } else {
            let start = pos.saturating_sub(MAX_SCAN);
            for i in (start..pos).rev() {
                let c = bytes[i];
                if c == b {
                    depth += 1;
                } else if c == partner {
                    depth -= 1;
                    if depth == 0 {
                        return Some((i, pos));
                    }
                }
            }
        }
    }
    None
}

#[inline]
fn is_bracket_byte(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}')
}

/// Computes word/selection occurrence ranges for subtle accent highlighting when Find bar is closed.
/// Bounded to documents `<= 256 KiB` and capped at 400 hits so large buffers stay O(1).
fn compute_word_occurrences(
    content: &str,
    anchor: usize,
    cursor: usize,
    sel_range: Option<&Range<usize>>,
) -> Vec<Range<usize>> {
    if content.is_empty() || content.len() > 262_144 {
        return Vec::new();
    }
    let (needle, whole_word, skip_range): (&str, bool, Option<Range<usize>>) =
        if let Some(sel) = sel_range {
            if sel.len() < 2 || sel.len() > 120 {
                return Vec::new();
            }
            let slice = &content[sel.clone()];
            if slice.contains('\n') || slice.contains('\r') || slice.trim().is_empty() {
                return Vec::new();
            }
            (slice, false, Some(sel.clone()))
        } else {
            let pos = cursor.min(content.len());
            let mut cur = pos;
            let at_word = cur < content.len()
                && content[cur..].chars().next().is_some_and(is_word_char);
            if !at_word {
                if cur == 0 {
                    return Vec::new();
                }
                let prev = prev_char_boundary(content, cur);
                if !content[prev..cur].chars().next().is_some_and(is_word_char) {
                    return Vec::new();
                }
                cur = prev;
            }
            let mut ws = cur;
            while ws > 0 {
                let p = prev_char_boundary(content, ws);
                if content[p..ws].chars().next().is_some_and(is_word_char) {
                    ws = p;
                } else {
                    break;
                }
            }
            let mut we = cur;
            while we < content.len() {
                if content[we..].chars().next().is_some_and(is_word_char) {
                    we = next_char_boundary(content, we);
                } else {
                    break;
                }
            }
            let word = &content[ws..we];
            if word.chars().count() < 2 || word.len() > 120 {
                return Vec::new();
            }
            let _ = anchor;
            (word, true, None)
        };

    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos <= content.len() {
        let Some(rel) = content[pos..].find(needle) else {
            break;
        };
        let s = pos + rel;
        let e = s + needle.len();
        let boundary_ok = !whole_word
            || (!content[..s]
                .chars()
                .next_back()
                .is_some_and(is_word_char)
                && !content[e..].chars().next().is_some_and(is_word_char));
        if boundary_ok {
            if skip_range.as_ref() != Some(&(s..e)) {
                out.push(s..e);
                if out.len() >= 400 {
                    break;
                }
            }
            pos = e;
        } else {
            pos = next_char_boundary(content, s);
        }
    }
    // Only show occurrences when there are at least 2 occurrences in the document (or 1 other when selected)
    if skip_range.is_none() && out.len() < 2 {
        out.clear();
    }
    out
}

/// Auto-pairs `(`, `[`, `{`, `"`, `'` with wrap-selection and closing delimiter skip-over.
fn try_auto_pair_input(file: &mut FileTabState, ch: char) -> bool {
    let pair = match ch {
        '(' => Some(('(', ')')),
        '[' => Some(('[', ']')),
        '{' => Some(('{', '}')),
        '"' => Some(('"', '"')),
        '\'' => Some(('\'', '\'')),
        _ => None,
    };
    let sel = ordered_selection(file.anchor, file.cursor);

    // 1) Wrap non-empty selection with opening delimiter
    if let (Some((open, close)), Some(range)) = (pair, sel.clone()) {
        push_undo(file);
        let inner = file.content[range.clone()].to_owned();
        let mut wrapped = String::with_capacity(inner.len() + 2);
        wrapped.push(open);
        wrapped.push_str(&inner);
        wrapped.push(close);
        file.content.replace_range(range.clone(), &wrapped);
        file.anchor = range.start + 1;
        file.cursor = range.start + 1 + inner.len();
        file.preferred_col = None;
        return true;
    }

    // 2) Skip over matching closing bracket or quote directly after cursor
    if sel.is_none()
        && matches!(ch, ')' | ']' | '}' | '"' | '\'')
        && file.content[file.cursor..].starts_with(ch)
    {
        file.cursor += ch.len_utf8();
        file.anchor = file.cursor;
        file.preferred_col = None;
        return true;
    }

    // 3) Auto-insert pair when next char is not a word char (and for quotes, prev char is not word)
    if let Some((open, close)) = pair
        && sel.is_none()
    {
        let next_is_word = file.content[file.cursor..]
            .chars()
            .next()
            .is_some_and(is_word_char);
        let prev_is_word = file.content[..file.cursor]
            .chars()
            .next_back()
            .is_some_and(is_word_char);
        let is_quote = open == close;
        if !next_is_word && (!is_quote || !prev_is_word) {
            push_undo(file);
            let mut buf = [0u8; 2];
            buf[0] = open as u8;
            buf[1] = close as u8;
            let pair_str = std::str::from_utf8(&buf).unwrap_or("");
            let pos = file.cursor;
            file.content.insert_str(pos, pair_str);
            file.cursor = pos + 1;
            file.anchor = pos + 1;
            file.preferred_col = None;
            return true;
        }
    }

    false
}

/// Deletes an empty auto-pair (`()`, `[]`, `{}`, `""`, `''`) around the caret on Backspace.
fn try_backspace_pair(file: &mut FileTabState) -> bool {
    if file.cursor == 0 || file.cursor >= file.content.len() {
        return false;
    }
    let b = file.content.as_bytes();
    let is_pair = matches!(
        (b[file.cursor - 1], b[file.cursor]),
        (b'(', b')') | (b'[', b']') | (b'{', b'}') | (b'"', b'"') | (b'\'', b'\'')
    );
    if !is_pair {
        return false;
    }
    push_undo(file);
    let start = file.cursor - 1;
    file.content.replace_range(start..start + 2, "");
    file.cursor = start;
    file.anchor = start;
    file.preferred_col = None;
    true
}

fn comment_tokens_for_file(path: &std::path::Path, lang: SyntaxLang) -> (&'static str, Option<&'static str>) {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("sql") || e.eq_ignore_ascii_case("lua"))
    {
        return ("--", None);
    }
    match lang {
        SyntaxLang::Toml
        | SyntaxLang::Yaml
        | SyntaxLang::Python
        | SyntaxLang::Shell
        | SyntaxLang::Http => ("#", None),
        SyntaxLang::Html | SyntaxLang::Markdown => ("<!-- ", Some(" -->")),
        SyntaxLang::Css => ("/* ", Some(" */")),
        SyntaxLang::Json
        | SyntaxLang::JavaScript
        | SyntaxLang::Rust
        | SyntaxLang::FormUrlEncoded
        | SyntaxLang::Plain => ("//", None),
    }
}

/// Toggles language-aware line comments (`Mod+/`) across the current line or selected lines.
fn toggle_line_comment(file: &mut FileTabState, lang: SyntaxLang) -> bool {
    let (prefix, suffix) = comment_tokens_for_file(&file.path, lang);
    let reversed = file.anchor > file.cursor;
    let (sel_start, sel_end) = if reversed {
        (file.cursor, file.anchor)
    } else {
        (file.anchor, file.cursor)
    };
    let block_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    let ends_at_next_col0 =
        sel_end > sel_start && file.content.as_bytes()[sel_end - 1] == b'\n';
    let block_end = if ends_at_next_col0 {
        sel_end - 1
    } else {
        file.content[sel_end..]
            .find('\n')
            .map_or(file.content.len(), |p| sel_end + p)
    };

    let lines: Vec<&str> = file.content[block_start..block_end].split('\n').collect();
    if lines.is_empty() {
        return false;
    }
    let all_commented = lines.iter().filter(|l| !l.trim().is_empty()).all(|l| {
        let trimmed = l.trim_start();
        let has_pre = trimmed.starts_with(prefix);
        let has_suf = suffix.is_none_or(|s| l.trim_end().ends_with(s.trim()));
        has_pre && has_suf
    });
    let has_non_empty = lines.iter().any(|l| !l.trim().is_empty());
    let uncomment = has_non_empty && all_commented;

    let mut out = String::with_capacity(file.content.len() + lines.len() * (prefix.len() + 2));
    out.push_str(&file.content[..block_start]);
    let mut first_delta: isize = 0;
    let mut total_delta: isize = 0;

    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let (clean_line, cr) = match line.strip_suffix('\r') {
            Some(stripped) => (stripped, "\r"),
            None => (*line, ""),
        };
        let delta: isize;
        if uncomment {
            let ws_len = clean_line.len() - clean_line.trim_start().len();
            let rest = &clean_line[ws_len..];
            if let Some(after_pre) = rest.strip_prefix(prefix) {
                let mut body = after_pre.strip_prefix(' ').unwrap_or(after_pre);
                let mut removed = clean_line.len() - ws_len - body.len();
                if let Some(suf) = suffix {
                    if let Some(stripped) = body.strip_suffix(suf) {
                        removed += suf.len();
                        body = stripped;
                    } else if let Some(stripped) = body.strip_suffix(suf.trim()) {
                        removed += suf.trim().len();
                        body = stripped;
                    }
                }
                out.push_str(&clean_line[..ws_len]);
                out.push_str(body);
                out.push_str(cr);
                delta = -(removed as isize);
            } else {
                out.push_str(line);
                delta = 0;
            }
        } else if clean_line.trim().is_empty() && has_non_empty {
            out.push_str(line);
            delta = 0;
        } else {
            let ws_len = clean_line.len() - clean_line.trim_start().len();
            out.push_str(&clean_line[..ws_len]);
            out.push_str(prefix);
            let mut added = prefix.len();
            if suffix.is_none() {
                out.push(' ');
                added += 1;
            }
            out.push_str(&clean_line[ws_len..]);
            if let Some(suf) = suffix {
                out.push_str(suf);
                added += suf.len();
            }
            out.push_str(cr);
            delta = added as isize;
        }
        if idx == 0 {
            first_delta = delta;
        }
        total_delta += delta;
    }

    out.push_str(&file.content[block_end..]);
    push_undo(file);
    file.content = out;
    let new_start = (sel_start as isize + first_delta).clamp(0, file.content.len() as isize) as usize;
    let new_end = (sel_end as isize + total_delta).clamp(0, file.content.len() as isize) as usize;
    if reversed {
        file.cursor = new_start;
        file.anchor = new_end;
    } else {
        file.anchor = new_start;
        file.cursor = new_end;
    }
    file.clamp_offsets();
    file.preferred_col = None;
    true
}

/// Moves the current line (or selected lines) up (`dir < 0`) or down (`dir > 0`) via `Alt+Up/Down`.
fn move_selected_lines(file: &mut FileTabState, dir: isize) -> bool {
    let (starts, _, has_crlf) = scan_document_layout(&file.content);
    let line_count = starts.len();
    if line_count <= 1 {
        return false;
    }
    let eol = if has_crlf { "\r\n" } else { "\n" };
    let reversed = file.anchor > file.cursor;
    let (sel_start, sel_end) = if reversed {
        (file.cursor, file.anchor)
    } else {
        (file.anchor, file.cursor)
    };
    let (first_line, _) = byte_to_line_col(&file.content, &starts, sel_start);
    let eff_end = if sel_end > sel_start && file.content.as_bytes()[sel_end - 1] == b'\n' {
        sel_end - 1
    } else {
        sel_end
    };
    let (last_line, _) = byte_to_line_col(&file.content, &starts, eff_end);

    if dir < 0 && first_line == 0 {
        return false;
    }
    if dir > 0 && last_line + 1 >= line_count {
        return false;
    }

    let line_clean = |idx: usize| -> &str {
        let (s, e) = line_byte_bounds(&file.content, &starts, idx);
        &file.content[s..e]
    };

    let mut lines: Vec<&str> = (0..line_count).map(line_clean).collect();
    let delta_bytes: isize;
    if dir < 0 {
        let swap_idx = first_line - 1;
        let swapped = lines.remove(swap_idx);
        delta_bytes = -(swapped.len() as isize + eol.len() as isize);
        lines.insert(last_line, swapped);
    } else {
        let swap_idx = last_line + 1;
        let swapped = lines.remove(swap_idx);
        delta_bytes = swapped.len() as isize + eol.len() as isize;
        lines.insert(first_line, swapped);
    }

    let updated = lines.join(eol);
    push_undo(file);
    file.content = updated;
    let new_start =
        (sel_start as isize + delta_bytes).clamp(0, file.content.len() as isize) as usize;
    let new_end = (sel_end as isize + delta_bytes).clamp(0, file.content.len() as isize) as usize;
    if reversed {
        file.cursor = new_start;
        file.anchor = new_end;
    } else {
        file.anchor = new_start;
        file.cursor = new_end;
    }
    file.clamp_offsets();
    file.preferred_col = None;
    true
}

/// Deletes the current line or all selected lines (`Mod+Shift+K`).
fn delete_selected_lines(file: &mut FileTabState) -> bool {
    if file.content.is_empty() {
        return false;
    }
    let (sel_start, sel_end) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    let line_start = file.content[..sel_start].rfind('\n').map_or(0, |i| i + 1);
    let eff_end = if sel_end > sel_start && file.content.as_bytes()[sel_end - 1] == b'\n' {
        sel_end - 1
    } else {
        sel_end
    };
    let after_end = file.content[eff_end..]
        .find('\n')
        .map_or(file.content.len(), |rel| eff_end + rel + 1);
    let (del_start, del_end) = if after_end == file.content.len() && line_start > 0 {
        (line_start - 1, after_end)
    } else {
        (line_start, after_end)
    };
    push_undo(file);
    file.content.replace_range(del_start..del_end, "");
    let next = del_start.min(file.content.len());
    file.cursor = next;
    file.anchor = next;
    file.clamp_offsets();
    file.preferred_col = None;
    true
}

/// `Mod+D`: duplicates current line below when no selection; when a single-line selection exists,
/// jumps to and selects the next occurrence (or duplicates the selection if it is unique).
fn duplicate_or_select_next(file: &mut FileTabState) -> (bool /* edited */, bool /* moved */) {
    if let Some(sel) = ordered_selection(file.anchor, file.cursor) {
        let needle = &file.content[sel.clone()];
        if !needle.contains('\n') && !needle.contains('\r') && !needle.is_empty() {
            let next_hit = file.content[sel.end..]
                .find(needle)
                .map(|rel| sel.end + rel)
                .or_else(|| {
                    file.content[..sel.start]
                        .find(needle)
                });
            if let Some(pos) = next_hit {
                file.anchor = pos;
                file.cursor = pos + needle.len();
                file.preferred_col = None;
                return (false, true);
            }
        }
        // Unique or multi-line selection -> duplicate selected text right after selection
        let dup = file.content[sel.clone()].to_owned();
        push_undo(file);
        file.content.insert_str(sel.end, &dup);
        file.anchor = sel.end;
        file.cursor = sel.end + dup.len();
        file.preferred_col = None;
        return (true, true);
    }

    let ls = file.content[..file.cursor].rfind('\n').map_or(0, |i| i + 1);
    let le = file.content[file.cursor..]
        .find('\n')
        .map_or(file.content.len(), |rel| file.cursor + rel);
    let line_text = file.content[ls..le].to_owned();
    let col_off = file.cursor - ls;
    push_undo(file);
    let mut insert = String::with_capacity(line_text.len() + 1);
    insert.push('\n');
    insert.push_str(&line_text);
    file.content.insert_str(le, &insert);
    let new_pos = (le + 1 + col_off).min(file.content.len());
    file.cursor = new_pos;
    file.anchor = new_pos;
    file.clamp_offsets();
    file.preferred_col = None;
    (true, true)
}

/// Emits overview-ruler Y coordinates for sorted byte-range matches while bounding work to at most
/// 300 iterations regardless of match count (e.g. 10k-100k matches in a large file) by jumping
/// directly past the next tick row via `partition_point`.
///
/// Returns the number of loop iterations executed.
pub fn for_each_bounded_ruler_tick(
    matches: &[Range<usize>],
    line_starts: &[usize],
    track_top: f32,
    track_h: f32,
    denom_lines: f32,
    mut emit: impl FnMut(f32),
) -> usize {
    if matches.is_empty() || line_starts.is_empty() || track_h <= 0.0 || denom_lines <= 0.0 {
        return 0;
    }
    const MAX_RULER_TICKS: usize = 300;
    let min_step_px = ((track_h / (MAX_RULER_TICKS as f32 - 1.0)).ceil() as i32).max(2);
    let mut idx = 0usize;
    let mut last_px: i32 = i32::MIN / 2;
    let mut iterations = 0usize;

    while idx < matches.len() && iterations < MAX_RULER_TICKS {
        iterations += 1;
        let start_byte = matches[idx].start;
        let li = match line_starts.binary_search(&start_byte) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let ty = (track_top + ((li as f32 + 0.5) / denom_lines) * track_h).round();
        let py = ty as i32;
        if py >= last_px + min_step_px {
            last_px = py;
            emit(ty);
        }

        let target_px = last_px + min_step_px;
        let target_y = target_px as f32 - 0.5;
        let est_li = ((((target_y - track_top) / track_h) * denom_lines) - 0.5)
            .floor()
            .max(0.0) as usize;
        let mut next_li = est_li.max(li + 1);
        while next_li < line_starts.len()
            && ((track_top + ((next_li as f32 + 0.5) / denom_lines) * track_h).round() as i32)
                < target_px
        {
            next_li += 1;
        }
        if next_li >= line_starts.len() {
            break;
        }
        let next_byte = line_starts[next_li];
        let step = matches[idx + 1..].partition_point(|m| m.start < next_byte);
        idx += 1 + step;
    }

    iterations
}
