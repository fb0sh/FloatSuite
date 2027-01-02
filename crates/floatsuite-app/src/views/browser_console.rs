//! Interactive `.floatsuite/console.browser` CDP Browser Console view.
//!
//! Supports two seamless modes switched via the top bar (`控制台 | 分栏`), sharing the same
//! execution history, CDP session, and memoized live V8 autocomplete cache:
//!
//! 1. **`Console` (default)** — Authentic Chrome DevTools-style inline stream console:
//!    - Thin DevTools sub-toolbar (`清空` · `筛选器` · `来源` · `前置签名`)
//!    - Flat hairline-separated `›` / `‹` output stream with O(1) collapsed previews & cached
//!      wrapping (zero per-frame re-wrapping)
//!    - Inline `›` prompt right beneath the last output (`Enter` executes & clears,
//!      `Shift+Enter` inserts newline, `↑↓` recalls history / navigates V8 autocomplete,
//!      `Tab` completes, `⌘/Ctrl+L` clears)
//!    - Full-row clickable floating V8 autocomplete card directly beneath the inline prompt
//! 2. **`Split`** — Two-pane Winc workbench:
//!    - Left Pane: full-height JavaScript editor (`脚本` | `前置签名`) + virtualized V8 popup
//!    - Right Pane: segmented `Output` | `History (N)` with cached wrapping & 54px virtual list

use std::collections::{HashMap, HashSet};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use cpui::accesskit::Role;
use cpui::{Align, Color, FontKind, IconName, Key, Side, Sizing, Tone, Ui};
use floatsuite_core::browser_cdp::{CdpCompletionItem, CdpCompletionKind, CdpHttpTransport};

use crate::backend::{BrowserConsoleJumpTarget, BrowserConsoleSource};
use crate::state::{
    BrowserConsoleEditorTab, BrowserConsoleLayoutMode, BrowserConsoleOutputTab,
    BrowserConsoleOutputViewMode, FloatSuiteApp, SettingsSection,
};
use crate::views::file_editor::{AiContextAction, show_js_pane_canvas_with_menu};
use crate::views::{responsive_split_bounds, show_quiet_empty};

const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(120);
const INLINE_PREVIEW_MAX_CHARS: usize = 400;
const INLINE_PREVIEW_MAX_LINES: usize = 8;
const MAX_JSON_INSPECT_BYTES: usize = 512 * 1024;
const MAX_JSON_TREE_NODES: usize = 400;
const MAX_JSON_CHILDREN_PER_NODE: usize = 100;

enum ConsoleAction {
    LaunchGuiBrowser(Option<String>),
    StartMoli,
    RescanBrowsers,
    OpenBrowserSettings,
    ConnectManualCdp,
    Disconnect,
    RefreshTargets,
    SelectTarget(String),
    NewTab,
    Navigate,
    /// Executes JS in Console mode (clears `js_input` after submitting, like Chrome DevTools).
    RunConsoleJs(String),
    /// Executes JS in Split mode or via snippet/rerun (keeps `js_input` intact).
    RunScriptJs(String),
    /// Executes the full Split editor `js_input` (resolved after UI pass to avoid per-pass cloning).
    RunAllScriptJs,
    /// Executes the selected Split editor slice (or full script if empty), resolved after UI pass.
    RunSelectedScriptJs,
    LoadIntoEditor(String),
    FocusPrompt,
    RecallHistory(isize),
    AcceptCompletion {
        replace_start: usize,
        replace_end: usize,
        label: String,
    },
    MoveCompletion(isize),
    DismissCompletion,
    SetLayoutMode(BrowserConsoleLayoutMode),
    OpenPreRequestEditor,
    SetEditorTab(BrowserConsoleEditorTab),
    SetOutputTab(BrowserConsoleOutputTab),
    SetOutputViewMode(BrowserConsoleOutputViewMode),
    ToggleJsonPath(String),
    ExpandAllJson(u64, Arc<serde_json::Value>),
    CollapseAllJson(u64),
    SelectEntry(u64, bool),
    ToggleExpandEntry(u64),
    SetFilter(Option<BrowserConsoleSource>),
    ClearFilterText,
    TogglePreRequestEnabled(bool),
    ToggleTunnel,
    StartOrRestartTunnel,
    SetTunnelTransport(CdpHttpTransport),
    SetTunnelHeaderTrigger(bool),
    SetTunnelUsePreRequest(bool),
    SaveConsoleFile,
    ClearEntries,
    DismissError,
    CopyText(String),
    JumpTo(BrowserConsoleJumpTarget),
    EditorAiAction(AiContextAction),
}

/// Parsed JS completion context at the end of the Console editor buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsCompletionContext {
    /// Receiver expression to inspect via CDP (`""` for global scope `globalThis`).
    pub receiver: String,
    /// Identifier prefix typed so far (`""` right after `.`).
    pub prefix: String,
    /// Byte offset in `input` where the replacement token starts.
    pub replace_start: usize,
    /// `true` for member access (`receiver.prefix`), `false` for global identifiers/keywords.
    pub is_member: bool,
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

/// Returns `true` if the end of `input` lies inside an open string literal or comment.
fn ends_inside_string_or_comment(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut in_quote: Option<u8> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            in_quote = Some(b);
        }
        i += 1;
    }
    in_quote.is_some() || in_line_comment || in_block_comment
}

/// Extracts a Chrome DevTools-compatible completion context (`receiver`, `prefix`, `replace_start`)
/// from the end of `input`. Supports nested member chains (`document.body.classList.`),
/// optional chaining (`window?.loc`), and balanced call/index receivers (`document.querySelector('a').`).
pub fn parse_js_completion_context(input: &str) -> Option<JsCompletionContext> {
    if input.is_empty() || ends_inside_string_or_comment(input) {
        return None;
    }
    let bytes = input.as_bytes();
    let mut start = bytes.len();
    while start > 0 && is_ident_char(bytes[start - 1]) {
        start -= 1;
    }
    let prefix = &input[start..];

    if start > 0 && bytes[start - 1] == b'.' {
        let dot_pos = start - 1;
        if dot_pos > 0 && bytes[dot_pos - 1] == b'.' {
            return None;
        }
        let mut recv_end = dot_pos;
        if recv_end > 0 && bytes[recv_end - 1] == b'?' {
            recv_end -= 1;
        }
        while recv_end > 0 && bytes[recv_end - 1].is_ascii_whitespace() {
            recv_end -= 1;
        }
        if recv_end == 0 {
            return None;
        }
        let mut idx = recv_end;
        let mut depth_paren = 0i32;
        let mut depth_bracket = 0i32;
        let mut in_quote: Option<u8> = None;
        while idx > 0 {
            let b = bytes[idx - 1];
            if let Some(q) = in_quote {
                idx -= 1;
                if b == q {
                    let mut slashes = 0;
                    let mut k = idx;
                    while k > 0 && bytes[k - 1] == b'\\' {
                        slashes += 1;
                        k -= 1;
                    }
                    if slashes % 2 == 0 {
                        in_quote = None;
                    }
                }
                continue;
            }
            if depth_paren > 0 || depth_bracket > 0 {
                match b {
                    b'\'' | b'"' | b'`' => in_quote = Some(b),
                    b')' => depth_paren += 1,
                    b'(' => depth_paren -= 1,
                    b']' => depth_bracket += 1,
                    b'[' => depth_bracket -= 1,
                    _ => {}
                }
                idx -= 1;
                continue;
            }
            match b {
                b')' => {
                    depth_paren += 1;
                    idx -= 1;
                }
                b']' => {
                    depth_bracket += 1;
                    idx -= 1;
                }
                b'.' => idx -= 1,
                b'?' if idx < recv_end && bytes[idx] == b'.' => idx -= 1,
                b if is_ident_char(b) => idx -= 1,
                _ => break,
            }
        }
        let receiver = input[idx..recv_end].trim();
        if receiver.is_empty() || receiver.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some(JsCompletionContext {
            receiver: receiver.to_owned(),
            prefix: prefix.to_owned(),
            replace_start: start,
            is_member: true,
        });
    }

    if prefix.is_empty() || !is_ident_start(prefix.as_bytes()[0]) {
        return None;
    }
    Some(JsCompletionContext {
        receiver: String::new(),
        prefix: prefix.to_owned(),
        replace_start: start,
        is_member: false,
    })
}

const DEVTOOLS_COMMAND_API: &[(&str, &str)] = &[
    ("$", "DevTools querySelector"),
    ("$$", "DevTools querySelectorAll"),
    ("$x", "DevTools XPath"),
    ("$_", "上一次求值结果"),
    ("keys", "Object.keys(obj)"),
    ("values", "Object.values(obj)"),
    ("copy", "复制到剪贴板"),
    ("clear", "清空控制台"),
    ("table", "表格输出"),
    ("dir", "检查对象属性"),
];

const JS_KEYWORDS: &[&str] = &[
    "await",
    "async",
    "const",
    "let",
    "var",
    "function",
    "return",
    "typeof",
    "instanceof",
    "new",
    "true",
    "false",
    "null",
    "undefined",
    "try",
    "catch",
    "finally",
    "throw",
    "for",
    "while",
    "if",
    "else",
];

const FALLBACK_GLOBALS: &[(&str, CdpCompletionKind, &str)] = &[
    ("document", CdpCompletionKind::Object, "HTMLDocument"),
    ("window", CdpCompletionKind::Object, "Window"),
    ("location", CdpCompletionKind::Object, "Location"),
    ("localStorage", CdpCompletionKind::Object, "Storage"),
    ("sessionStorage", CdpCompletionKind::Object, "Storage"),
    ("navigator", CdpCompletionKind::Object, "Navigator"),
    ("console", CdpCompletionKind::Object, "console"),
    ("fetch", CdpCompletionKind::Function, "ƒ()"),
    ("XMLHttpRequest", CdpCompletionKind::Function, "ƒ()"),
    ("JSON", CdpCompletionKind::Object, "JSON"),
    ("Object", CdpCompletionKind::Function, "ƒ()"),
    ("Array", CdpCompletionKind::Function, "ƒ()"),
    ("Promise", CdpCompletionKind::Function, "ƒ()"),
    ("URL", CdpCompletionKind::Function, "ƒ()"),
    ("URLSearchParams", CdpCompletionKind::Function, "ƒ()"),
    ("Headers", CdpCompletionKind::Function, "ƒ()"),
    ("Response", CdpCompletionKind::Function, "ƒ()"),
    ("atob", CdpCompletionKind::Function, "ƒ()"),
    ("btoa", CdpCompletionKind::Function, "ƒ()"),
    ("encodeURIComponent", CdpCompletionKind::Function, "ƒ()"),
    ("decodeURIComponent", CdpCompletionKind::Function, "ƒ()"),
    ("performance", CdpCompletionKind::Object, "Performance"),
];

fn fallback_member_completions(
    receiver: &str,
) -> &'static [(&'static str, CdpCompletionKind, &'static str)] {
    match receiver {
        "document" => &[
            ("cookie", CdpCompletionKind::Property, "string"),
            ("title", CdpCompletionKind::Property, "string"),
            ("URL", CdpCompletionKind::Property, "string"),
            ("domain", CdpCompletionKind::Property, "string"),
            ("referrer", CdpCompletionKind::Property, "string"),
            ("body", CdpCompletionKind::Object, "HTMLBodyElement"),
            ("head", CdpCompletionKind::Object, "HTMLHeadElement"),
            ("scripts", CdpCompletionKind::Object, "HTMLCollection"),
            ("forms", CdpCompletionKind::Object, "HTMLCollection"),
            ("links", CdpCompletionKind::Object, "HTMLCollection"),
            ("querySelector", CdpCompletionKind::Function, "ƒ()"),
            ("querySelectorAll", CdpCompletionKind::Function, "ƒ()"),
            ("getElementById", CdpCompletionKind::Function, "ƒ()"),
            ("getElementsByTagName", CdpCompletionKind::Function, "ƒ()"),
            ("createElement", CdpCompletionKind::Function, "ƒ()"),
        ],
        "location" | "window.location" => &[
            ("href", CdpCompletionKind::Property, "string"),
            ("origin", CdpCompletionKind::Property, "string"),
            ("protocol", CdpCompletionKind::Property, "string"),
            ("host", CdpCompletionKind::Property, "string"),
            ("hostname", CdpCompletionKind::Property, "string"),
            ("port", CdpCompletionKind::Property, "string"),
            ("pathname", CdpCompletionKind::Property, "string"),
            ("search", CdpCompletionKind::Property, "string"),
            ("hash", CdpCompletionKind::Property, "string"),
            ("reload", CdpCompletionKind::Function, "ƒ()"),
            ("assign", CdpCompletionKind::Function, "ƒ()"),
        ],
        "localStorage" | "sessionStorage" | "window.localStorage" | "window.sessionStorage" => &[
            ("getItem", CdpCompletionKind::Function, "ƒ()"),
            ("setItem", CdpCompletionKind::Function, "ƒ()"),
            ("removeItem", CdpCompletionKind::Function, "ƒ()"),
            ("clear", CdpCompletionKind::Function, "ƒ()"),
            ("key", CdpCompletionKind::Function, "ƒ()"),
            ("length", CdpCompletionKind::Property, "number"),
        ],
        "JSON" => &[
            ("stringify", CdpCompletionKind::Function, "ƒ()"),
            ("parse", CdpCompletionKind::Function, "ƒ()"),
        ],
        "Object" => &[
            ("keys", CdpCompletionKind::Function, "ƒ()"),
            ("values", CdpCompletionKind::Function, "ƒ()"),
            ("entries", CdpCompletionKind::Function, "ƒ()"),
            ("assign", CdpCompletionKind::Function, "ƒ()"),
            ("getOwnPropertyNames", CdpCompletionKind::Function, "ƒ()"),
            ("getOwnPropertyDescriptor", CdpCompletionKind::Function, "ƒ()"),
        ],
        "console" => &[
            ("log", CdpCompletionKind::Function, "ƒ()"),
            ("warn", CdpCompletionKind::Function, "ƒ()"),
            ("error", CdpCompletionKind::Function, "ƒ()"),
            ("table", CdpCompletionKind::Function, "ƒ()"),
            ("dir", CdpCompletionKind::Function, "ƒ()"),
            ("clear", CdpCompletionKind::Function, "ƒ()"),
        ],
        _ => &[
            ("json", CdpCompletionKind::Function, "ƒ()"),
            ("text", CdpCompletionKind::Function, "ƒ()"),
            ("headers", CdpCompletionKind::Object, "Headers"),
            ("status", CdpCompletionKind::Property, "number"),
            ("ok", CdpCompletionKind::Property, "boolean"),
            ("then", CdpCompletionKind::Function, "ƒ()"),
            ("catch", CdpCompletionKind::Function, "ƒ()"),
            ("map", CdpCompletionKind::Function, "ƒ()"),
            ("filter", CdpCompletionKind::Function, "ƒ()"),
            ("forEach", CdpCompletionKind::Function, "ƒ()"),
            ("find", CdpCompletionKind::Function, "ƒ()"),
            ("includes", CdpCompletionKind::Function, "ƒ()"),
            ("slice", CdpCompletionKind::Function, "ƒ()"),
            ("split", CdpCompletionKind::Function, "ƒ()"),
            ("trim", CdpCompletionKind::Function, "ƒ()"),
            ("toString", CdpCompletionKind::Function, "ƒ()"),
            ("length", CdpCompletionKind::Property, "number"),
        ],
    }
}

/// Fast ASCII case-insensitive prefix test with zero heap allocation.
fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    hb[..nb.len()].eq_ignore_ascii_case(nb)
}

/// Fast ASCII case-insensitive substring test with zero heap allocation.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

/// Builds ranked Chrome DevTools-style autocomplete candidates (only allocating for matching items;
/// memoized by the caller so idle frames do zero work).
pub fn build_devtools_completions(
    ctx: &JsCompletionContext,
    live_items: Option<&[CdpCompletionItem]>,
) -> (Vec<CdpCompletionItem>, bool) {
    let prefix = ctx.prefix.as_str();
    let wants_private = prefix.starts_with('_');
    let from_live = live_items.is_some_and(|l| !l.is_empty());

    let mut seen: HashSet<String> = HashSet::new();
    let mut ranked: Vec<(u8, bool, bool, usize, String, CdpCompletionItem)> = Vec::new();

    let mut consider = |label: &str, kind: CdpCompletionKind, detail: &str, is_own: bool| {
        let is_priv = label.starts_with('_');
        if is_priv && !wants_private && !ctx.is_member {
            return;
        }
        let tier = if prefix.is_empty() || label.starts_with(prefix) {
            0u8
        } else if starts_with_ignore_ascii_case(label, prefix) {
            1u8
        } else if prefix.len() >= 2 && contains_ignore_ascii_case(label, prefix) {
            2u8
        } else {
            return;
        };
        if !seen.insert(label.to_owned()) {
            return;
        }
        ranked.push((
            tier,
            is_priv,
            !is_own,
            label.len(),
            label.to_ascii_lowercase(),
            CdpCompletionItem {
                label: label.to_owned(),
                kind,
                detail: detail.to_owned(),
                is_own,
            },
        ));
    };

    if let Some(live) = live_items {
        for item in live {
            consider(&item.label, item.kind, &item.detail, item.is_own);
        }
    }

    if ctx.is_member {
        if !from_live {
            for &(label, kind, detail) in fallback_member_completions(&ctx.receiver) {
                consider(label, kind, detail, true);
            }
        }
    } else {
        for &(label, hint) in DEVTOOLS_COMMAND_API {
            consider(label, CdpCompletionKind::CommandApi, hint, true);
        }
        if !from_live {
            for &(label, kind, detail) in FALLBACK_GLOBALS {
                consider(label, kind, detail, true);
            }
        }
        for &kw in JS_KEYWORDS {
            consider(kw, CdpCompletionKind::Keyword, "keyword", false);
        }
    }

    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.4.cmp(&b.4))
    });

    if ranked.len() == 1 && ranked[0].5.label == prefix {
        return (Vec::new(), from_live);
    }

    ranked.truncate(24);
    let items = ranked.into_iter().map(|(_, _, _, _, _, it)| it).collect();
    (items, from_live)
}

fn source_tone(src: BrowserConsoleSource) -> Tone {
    match src {
        BrowserConsoleSource::Manual => Tone::Accent,
        BrowserConsoleSource::Repeater => Tone::Success,
        BrowserConsoleSource::Fuzzer => Tone::Warning,
        BrowserConsoleSource::Proxy => Tone::Accent,
        BrowserConsoleSource::Tunnel => Tone::Success,
        BrowserConsoleSource::Agent => Tone::Accent,
        BrowserConsoleSource::Plugin => Tone::Neutral,
    }
}

fn short_target_label(title: &str, url: &str) -> String {
    let base = if !title.trim().is_empty() {
        title.trim()
    } else if !url.trim().is_empty() {
        url.trim()
    } else {
        "空白标签页"
    };
    truncate_chars(base, 26)
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn one_line_preview(raw: &str, max_chars: usize) -> String {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    truncate_chars(first, max_chars)
}

struct ByteSizeKbDisplay(usize);

impl std::fmt::Display for ByteSizeKbDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 >= 1024 {
            write!(f, "{:.1} KB", (self.0 as f64) / 1024.0)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}

/// Hard-wraps unbroken long tokens (such as `document.cookie`, JWTs, or minified JS) so neither
/// the Console stream nor the Split Output pane ever expands horizontally past the viewport.
fn soft_wrap_long_lines(raw: &str, max_cols: usize) -> String {
    let limit = max_cols.max(32);
    let mut out = String::with_capacity(raw.len() + 32);
    for (li, line) in raw.split('\n').enumerate() {
        if li > 0 {
            out.push('\n');
        }
        let mut col = 0usize;
        for ch in line.chars() {
            let w = if ch.is_ascii() { 1 } else { 2 };
            if col + w > limit {
                out.push('\n');
                col = 0;
            }
            out.push(ch);
            col += w;
        }
    }
    out
}

/// Returns `true` when an entry's output is long enough to default to a collapsed preview in
/// Chrome DevTools Console mode (prevents 31KB HTTP bodies from flooding the stream or lagging UI).
fn is_large_stream_output(raw: &str) -> bool {
    if raw.len() > INLINE_PREVIEW_MAX_CHARS * 2 {
        return true;
    }
    let mut chars = 0usize;
    let mut lines = 1usize;
    for ch in raw.chars() {
        chars += 1;
        if ch == '\n' {
            lines += 1;
        }
        if chars > INLINE_PREVIEW_MAX_CHARS || lines > INLINE_PREVIEW_MAX_LINES {
            return true;
        }
    }
    false
}

/// Produces a bounded, wrapped preview of `raw` in O(INLINE_PREVIEW_MAX_CHARS) time.
fn compact_stream_preview(raw: &str, wrap_cols: usize) -> String {
    let mut snippet = String::with_capacity(INLINE_PREVIEW_MAX_CHARS + 16);
    let mut lines = 1usize;
    for (chars, ch) in raw.chars().enumerate() {
        if chars >= INLINE_PREVIEW_MAX_CHARS || lines > INLINE_PREVIEW_MAX_LINES {
            snippet.push('…');
            break;
        }
        if ch == '\n' {
            lines += 1;
            if lines > INLINE_PREVIEW_MAX_LINES {
                snippet.push('…');
                break;
            }
        }
        snippet.push(ch);
    }
    soft_wrap_long_lines(&snippet, wrap_cols)
}

fn result_value_color(t: &cpui::Theme, value_type: &str, ok: bool) -> Color {
    if !ok || value_type == "error" {
        return t.danger;
    }
    let is_dark = t.is_dark();
    match value_type {
        "string" => {
            if is_dark {
                Color::hex(0xE89173)
            } else {
                Color::hex(0xB42318)
            }
        }
        "number" | "bigint" => {
            if is_dark {
                Color::hex(0x9CDCFE)
            } else {
                Color::hex(0x1D4ED8)
            }
        }
        "boolean" => {
            if is_dark {
                Color::hex(0xC586C0)
            } else {
                Color::hex(0x7C3AED)
            }
        }
        "function" => {
            if is_dark {
                Color::hex(0xC084FC)
            } else {
                Color::hex(0x6D28D9)
            }
        }
        "undefined" | "null" => t.muted_foreground,
        "http" => t.success,
        "info" => t.muted_foreground,
        _ => t.foreground,
    }
}

/// Parses `raw` into a structured JSON object/array for interactive Chrome DevTools tree
/// inspection (returns `None` for primitives, non-JSON strings, or oversized payloads).
pub fn parse_inspectable_json(raw: &str) -> Option<Arc<serde_json::Value>> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 || trimmed.len() > MAX_JSON_INSPECT_BYTES {
        return None;
    }
    let first = trimmed.as_bytes()[0];
    if first != b'{' && first != b'[' {
        return None;
    }
    let val = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
    if val.is_object() || val.is_array() {
        Some(Arc::new(val))
    } else {
        None
    }
}

fn format_json_scalar_short(val: &serde_json::Value, max_str_chars: usize) -> String {
    match val {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => format!("\"{}\"", truncate_chars(s, max_str_chars)),
        serde_json::Value::Array(arr) => format!("Array({})", arr.len()),
        serde_json::Value::Object(_) => "{…}".to_owned(),
    }
}

/// Formats a compact Chrome DevTools-style inline summary for a JSON object or array
/// (e.g. `Array(3) [1, "ok", {…}]` or `{status: 200, data: Array(3)}`).
pub fn format_devtools_inline_preview(val: &serde_json::Value, max_chars: usize) -> String {
    let limit = max_chars.max(24);
    match val {
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return "Array(0) []".to_owned();
            }
            let mut out = format!("Array({}) [", arr.len());
            let mut char_count = out.chars().count();
            for (idx, item) in arr.iter().enumerate() {
                let sep_len = if idx > 0 { 2 } else { 0 };
                let piece = format_json_scalar_short(item, 24);
                let piece_chars = piece.chars().count();
                if char_count + sep_len + piece_chars + 4 > limit {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    out.push('…');
                    break;
                }
                if idx > 0 {
                    out.push_str(", ");
                    char_count += 2;
                }
                out.push_str(&piece);
                char_count += piece_chars;
            }
            out.push(']');
            out
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_owned();
            }
            let mut out = String::from("{");
            let mut char_count = 1usize;
            for (idx, (k, v)) in map.iter().enumerate() {
                let sep_len = if idx > 0 { 2 } else { 0 };
                let piece = format!("{k}: {}", format_json_scalar_short(v, 24));
                let piece_chars = piece.chars().count();
                if char_count + sep_len + piece_chars + 4 > limit {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    out.push('…');
                    break;
                }
                if idx > 0 {
                    out.push_str(", ");
                    char_count += 2;
                }
                out.push_str(&piece);
                char_count += piece_chars;
            }
            out.push('}');
            out
        }
        other => format_json_scalar_short(other, limit),
    }
}

fn collect_expandable_json_paths(
    entry_id: u64,
    val: &serde_json::Value,
    path: &str,
    depth: usize,
    max_depth: usize,
    cap: usize,
    out: &mut HashSet<String>,
) {
    if depth > max_depth || out.len() >= cap {
        return;
    }
    match val {
        serde_json::Value::Object(map) if !map.is_empty() => {
            out.insert(format!("{entry_id}:{path}"));
            for (k, v) in map.iter().take(MAX_JSON_CHILDREN_PER_NODE) {
                if out.len() >= cap {
                    break;
                }
                let child_path = format!("{path}.{k}");
                collect_expandable_json_paths(entry_id, v, &child_path, depth + 1, max_depth, cap, out);
            }
        }
        serde_json::Value::Array(arr) if !arr.is_empty() => {
            out.insert(format!("{entry_id}:{path}"));
            for (idx, v) in arr.iter().take(MAX_JSON_CHILDREN_PER_NODE).enumerate() {
                if out.len() >= cap {
                    break;
                }
                let child_path = format!("{path}[{idx}]");
                collect_expandable_json_paths(entry_id, v, &child_path, depth + 1, max_depth, cap, out);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct DevToolsJsonPalette {
    key: Color,
    string: Color,
    number: Color,
    boolean: Color,
    null: Color,
    meta: Color,
    hover_bg: Color,
    guide: Color,
}

fn devtools_json_palette(t: &cpui::Theme) -> DevToolsJsonPalette {
    let is_dark = t.is_dark();
    DevToolsJsonPalette {
        key: if is_dark {
            Color::hex(0xD4A5FF)
        } else {
            Color::hex(0x881391)
        },
        string: if is_dark {
            Color::hex(0xE89173)
        } else {
            Color::hex(0xC41A16)
        },
        number: if is_dark {
            Color::hex(0x9CDCFE)
        } else {
            Color::hex(0x1C00CF)
        },
        boolean: if is_dark {
            Color::hex(0x569CD6)
        } else {
            Color::hex(0x0D22AA)
        },
        null: t.muted_foreground,
        meta: t.muted_foreground,
        hover_bg: t.foreground.alpha(if is_dark { 0.05 } else { 0.04 }),
        guide: t.border.alpha(if is_dark { 0.45 } else { 0.65 }),
    }
}

#[derive(Clone)]
enum JsonNavStep {
    Key(String),
    Index(usize),
}

fn resolve_json_at<'a>(
    root: &'a serde_json::Value,
    steps: &[JsonNavStep],
) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for step in steps {
        match step {
            JsonNavStep::Key(k) => cur = cur.get(k.as_str())?,
            JsonNavStep::Index(i) => cur = cur.get(*i)?,
        }
    }
    Some(cur)
}

#[derive(Clone, Copy)]
enum FlatScalarKind {
    String,
    Number,
    Bool,
    Null,
    Other,
}

enum FlatJsonRowKind {
    Container {
        arrow: &'static str,
        label: String,
        container_len: usize,
        toggle_key: String,
        aria_label: String,
        nav_steps: Vec<JsonNavStep>,
    },
    Scalar {
        val_text: String,
        val_kind: FlatScalarKind,
        nav_steps: Vec<JsonNavStep>,
    },
    ArrayLength {
        len_text: String,
    },
    MoreTruncated {
        remaining: usize,
    },
}

struct FlatJsonRow {
    path: String,
    key_label: Option<String>,
    depth: usize,
    kind: FlatJsonRowKind,
}

#[derive(Default)]
struct FlatJsonTreeCache {
    entry_id: u64,
    val_ptr: usize,
    root_default_expanded: bool,
    expanded_len: usize,
    expanded_sig: u64,
    valid: bool,
    reached_cap: bool,
    rows: Arc<Vec<FlatJsonRow>>,
}

#[allow(clippy::too_many_arguments)]
fn flatten_devtools_json_node(
    entry_id: u64,
    key_label: Option<String>,
    val: &serde_json::Value,
    path: String,
    depth: usize,
    root_default_expanded: bool,
    expanded_paths: &HashSet<String>,
    nav_steps: &mut Vec<JsonNavStep>,
    node_count: &mut usize,
    out: &mut Vec<FlatJsonRow>,
) {
    if *node_count >= MAX_JSON_TREE_NODES {
        return;
    }
    *node_count += 1;

    let is_container = matches!(
        val,
        serde_json::Value::Object(_) | serde_json::Value::Array(_)
    );
    let container_len = match val {
        serde_json::Value::Object(m) => m.len(),
        serde_json::Value::Array(a) => a.len(),
        _ => 0,
    };

    if is_container {
        let toggle_key = if depth == 0 && root_default_expanded {
            format!("{entry_id}:$:collapsed")
        } else {
            format!("{entry_id}:{path}")
        };
        let is_expanded = if container_len == 0 {
            false
        } else if depth == 0 && root_default_expanded {
            !expanded_paths.contains(&toggle_key)
        } else {
            expanded_paths.contains(&toggle_key)
        };
        let arrow = if container_len == 0 {
            " "
        } else if is_expanded {
            "▾"
        } else {
            "▸"
        };
        let label = if is_expanded {
            match val {
                serde_json::Value::Array(a) => format!("Array({})", a.len()),
                serde_json::Value::Object(m) => format!("Object ({})", m.len()),
                _ => format_devtools_inline_preview(val, 84),
            }
        } else {
            format_devtools_inline_preview(val, 84)
        };
        let aria_label = match key_label.as_deref() {
            Some(k) => format!("展开或折叠属性 {k}"),
            None => format!("展开或折叠结果树 {path}"),
        };
        let parent_path = path.clone();
        out.push(FlatJsonRow {
            path,
            key_label,
            depth,
            kind: FlatJsonRowKind::Container {
                arrow,
                label,
                container_len,
                toggle_key,
                aria_label,
                nav_steps: nav_steps.clone(),
            },
        });

        if is_expanded {
            let total_children = match val {
                serde_json::Value::Object(map) => {
                    for (k, child_v) in map.iter().take(MAX_JSON_CHILDREN_PER_NODE) {
                        if *node_count >= MAX_JSON_TREE_NODES {
                            break;
                        }
                        let child_path = format!("{parent_path}.{k}");
                        nav_steps.push(JsonNavStep::Key(k.clone()));
                        flatten_devtools_json_node(
                            entry_id,
                            Some(k.clone()),
                            child_v,
                            child_path,
                            depth + 1,
                            root_default_expanded,
                            expanded_paths,
                            nav_steps,
                            node_count,
                            out,
                        );
                        nav_steps.pop();
                    }
                    map.len()
                }
                serde_json::Value::Array(arr) => {
                    for (idx, child_v) in arr.iter().take(MAX_JSON_CHILDREN_PER_NODE).enumerate() {
                        if *node_count >= MAX_JSON_TREE_NODES {
                            break;
                        }
                        let child_path = format!("{parent_path}[{idx}]");
                        nav_steps.push(JsonNavStep::Index(idx));
                        flatten_devtools_json_node(
                            entry_id,
                            Some(idx.to_string()),
                            child_v,
                            child_path,
                            depth + 1,
                            root_default_expanded,
                            expanded_paths,
                            nav_steps,
                            node_count,
                            out,
                        );
                        nav_steps.pop();
                    }
                    if *node_count < MAX_JSON_TREE_NODES {
                        out.push(FlatJsonRow {
                            path: format!("{parent_path}.__length"),
                            key_label: None,
                            depth: depth + 1,
                            kind: FlatJsonRowKind::ArrayLength {
                                len_text: arr.len().to_string(),
                            },
                        });
                    }
                    arr.len()
                }
                _ => 0,
            };
            if total_children > MAX_JSON_CHILDREN_PER_NODE {
                out.push(FlatJsonRow {
                    path: format!("{parent_path}.__more"),
                    key_label: None,
                    depth: depth + 1,
                    kind: FlatJsonRowKind::MoreTruncated {
                        remaining: total_children - MAX_JSON_CHILDREN_PER_NODE,
                    },
                });
            }
        }
    } else {
        let (val_text, val_kind) = match val {
            serde_json::Value::String(s) => (
                format!("\"{}\"", truncate_chars(s, 240)),
                FlatScalarKind::String,
            ),
            serde_json::Value::Number(n) => (n.to_string(), FlatScalarKind::Number),
            serde_json::Value::Bool(b) => (b.to_string(), FlatScalarKind::Bool),
            serde_json::Value::Null => ("null".to_owned(), FlatScalarKind::Null),
            _ => (String::new(), FlatScalarKind::Other),
        };
        out.push(FlatJsonRow {
            path,
            key_label,
            depth,
            kind: FlatJsonRowKind::Scalar {
                val_text,
                val_kind,
                nav_steps: nav_steps.clone(),
            },
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn get_or_flatten_devtools_json(
    ui: &mut Ui<'_>,
    is_split: bool,
    entry_id: u64,
    val: &Arc<serde_json::Value>,
    root_default_expanded: bool,
    expanded_paths: &HashSet<String>,
    expanded_sig: (usize, u64),
) -> (Arc<Vec<FlatJsonRow>>, bool) {
    let val_ptr = Arc::as_ptr(val) as usize;
    ui.local_mut(
        ("bc_json_flat_cache", is_split, entry_id),
        FlatJsonTreeCache::default,
        |cache| {
            if !cache.valid
                || cache.entry_id != entry_id
                || cache.val_ptr != val_ptr
                || cache.root_default_expanded != root_default_expanded
                || cache.expanded_len != expanded_sig.0
                || cache.expanded_sig != expanded_sig.1
            {
                let mut rows = Vec::new();
                let mut nav_steps = Vec::new();
                let mut node_count = 0usize;
                flatten_devtools_json_node(
                    entry_id,
                    None,
                    val,
                    "$".to_owned(),
                    0,
                    root_default_expanded,
                    expanded_paths,
                    &mut nav_steps,
                    &mut node_count,
                    &mut rows,
                );
                cache.entry_id = entry_id;
                cache.val_ptr = val_ptr;
                cache.root_default_expanded = root_default_expanded;
                cache.expanded_len = expanded_sig.0;
                cache.expanded_sig = expanded_sig.1;
                cache.valid = true;
                cache.reached_cap = node_count >= MAX_JSON_TREE_NODES;
                cache.rows = Arc::new(rows);
            }
            (Arc::clone(&cache.rows), cache.reached_cap)
        },
    )
}

/// Renders one pre-flattened DevTools JSON tree row (zero per-pass string formatting / recursion).
fn render_flat_devtools_json_row(
    ui: &mut Ui<'_>,
    entry_id: u64,
    row: &FlatJsonRow,
    root_val: &serde_json::Value,
    pal: DevToolsJsonPalette,
    action: &mut Option<ConsoleAction>,
) {
    let indent = (row.depth as f32) * 14.0;
    let _ = pal.guide;
    ui.key(("bc_json", entry_id, row.path.as_str()), |ui| match &row.kind {
        FlatJsonRowKind::Container {
            arrow,
            label,
            container_len,
            toggle_key,
            aria_label,
            nav_steps,
        } => {
            let (_, row_resp) = ui
                .stack()
                .w_fill()
                .min_w(0)
                .h(22)
                .rounded(4)
                .hover(|s| s.bg(pal.hover_bg))
                .children_with_response(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(22)
                        .pl(indent + 4.0)
                        .pr(6)
                        .gap(4)
                        .items_center()
                        .children(|ui| {
                            ui.text(*arrow)
                                .font(FontKind::Mono)
                                .text_size(11.0)
                                .text_color(pal.meta);
                            if let Some(k) = row.key_label.as_deref() {
                                ui.text(format_args!("{k}:"))
                                    .font(FontKind::Mono)
                                    .text_size(12.0)
                                    .text_color(pal.key);
                            }
                            ui.text(label.as_str())
                                .font(FontKind::Mono)
                                .text_size(12.0)
                                .text_color(pal.meta)
                                .truncate();
                        });
                    if *container_len > 0 {
                        let hit = ui
                            .canvas(Sizing::FILL, Sizing::FILL)
                            .aria_role(Role::Button)
                            .aria_label(aria_label.as_str())
                            .paint(|_| {});
                        if hit.clicked() {
                            *action = Some(ConsoleAction::ToggleJsonPath(toggle_key.clone()));
                        }
                    }
                });
            ui.context_menu(&row_resp).children(|ui| {
                if ui.menu_item("复制 JSON 值").icon(IconName::Copy).clicked() {
                    let s = resolve_json_at(root_val, nav_steps)
                        .and_then(|v| serde_json::to_string_pretty(v).ok())
                        .unwrap_or_default();
                    *action = Some(ConsoleAction::CopyText(s));
                }
                if ui
                    .menu_item(format_args!("复制路径 ({})", row.path))
                    .icon(IconName::Link)
                    .clicked()
                {
                    *action = Some(ConsoleAction::CopyText(row.path.clone()));
                }
            });
        }
        FlatJsonRowKind::Scalar {
            val_text,
            val_kind,
            nav_steps,
        } => {
            let val_color = match val_kind {
                FlatScalarKind::String => pal.string,
                FlatScalarKind::Number => pal.number,
                FlatScalarKind::Bool => pal.boolean,
                FlatScalarKind::Null => pal.null,
                FlatScalarKind::Other => pal.meta,
            };
            let (_, row_resp) = ui
                .row()
                .w_fill()
                .min_w(0)
                .h(22)
                .pl(indent + 16.0)
                .pr(6)
                .gap(5)
                .rounded(4)
                .hover(|s| s.bg(pal.hover_bg))
                .items_center()
                .children_with_response(|ui| {
                    if let Some(k) = row.key_label.as_deref() {
                        ui.text(format_args!("{k}:"))
                            .font(FontKind::Mono)
                            .text_size(12.0)
                            .text_color(pal.key);
                    }
                    ui.text(val_text.as_str())
                        .font(FontKind::Mono)
                        .text_size(12.0)
                        .text_color(val_color)
                        .w_fill()
                        .truncate();
                });
            ui.context_menu(&row_resp).children(|ui| {
                if ui.menu_item("复制值").icon(IconName::Copy).clicked() {
                    let s = match resolve_json_at(root_val, nav_steps) {
                        Some(serde_json::Value::String(st)) => st.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    *action = Some(ConsoleAction::CopyText(s));
                }
                if ui
                    .menu_item(format_args!("复制路径 ({})", row.path))
                    .icon(IconName::Link)
                    .clicked()
                {
                    *action = Some(ConsoleAction::CopyText(row.path.clone()));
                }
            });
        }
        FlatJsonRowKind::ArrayLength { len_text } => {
            ui.row()
                .w_fill()
                .h(22)
                .pl(indent + 16.0)
                .gap(4)
                .items_center()
                .children(|ui| {
                    ui.text("length:")
                        .font(FontKind::Mono)
                        .text_size(11.5)
                        .text_color(pal.meta);
                    ui.text(len_text.as_str())
                        .font(FontKind::Mono)
                        .text_size(11.5)
                        .text_color(pal.number);
                });
        }
        FlatJsonRowKind::MoreTruncated { remaining } => {
            ui.row()
                .w_fill()
                .h(22)
                .pl(indent + 16.0)
                .items_center()
                .children(|ui| {
                    ui.text(format_args!(
                        "… 其余 {remaining} 项已折叠，切换「原始」可查看全部"
                    ))
                    .font(FontKind::Mono)
                    .text_size(11.0)
                    .text_color(pal.meta);
                });
        }
    });
}

fn selected_script_char_count(bc: &crate::state::BrowserConsoleState) -> Option<usize> {
    let len = bc.js_input.len();
    let mut a = bc.script_editor.anchor.min(len);
    let mut b = bc.script_editor.cursor.min(len);
    if a == b {
        return None;
    }
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    while a > 0 && !bc.js_input.is_char_boundary(a) {
        a -= 1;
    }
    while b < len && !bc.js_input.is_char_boundary(b) {
        b += 1;
    }
    let slice = &bc.js_input[a..b];
    if slice.trim().is_empty() {
        None
    } else {
        Some(slice.chars().count())
    }
}

/// Renders a single full-row-clickable VS Code / Winc-style V8 completion row (`ui.stack` with
/// transparent top button canvas so clicking anywhere across the row works), with matched prefix
/// highlighting and compact kind badge.
#[allow(clippy::too_many_arguments)]
fn render_completion_row(
    ui: &mut Ui<'_>,
    item: &CdpCompletionItem,
    prefix: &str,
    is_sel: bool,
    rs: usize,
    re: usize,
    t: &cpui::Theme,
    sel_bg: Color,
    hover_bg: Color,
    fn_color: Color,
    obj_color: Color,
    action: &mut Option<ConsoleAction>,
) {
    let (glyph, glyph_col) = match item.kind {
        CdpCompletionKind::Function => ("ƒ", fn_color),
        CdpCompletionKind::Object => ("◆", obj_color),
        CdpCompletionKind::Property => ("•", t.muted_foreground),
        CdpCompletionKind::Keyword => ("kw", t.muted_foreground),
        CdpCompletionKind::CommandApi => ("$", t.success),
    };
    let prefix_match_len = if !prefix.is_empty() && starts_with_ignore_ascii_case(&item.label, prefix) {
        prefix.len().min(item.label.len())
    } else {
        0
    };
    ui.stack()
        .w_fill()
        .h(24)
        .rounded(4)
        .bg(if is_sel {
            sel_bg
        } else {
            t.background.alpha(0.0)
        })
        .hover(|s| s.bg(if is_sel { sel_bg } else { hover_bg }))
        .children(|ui| {
            ui.row()
                .fill()
                .min_w(0)
                .overflow_hidden()
                .px(7)
                .gap(7)
                .items_center()
                .children(|ui| {
                    ui.row()
                        .w(15)
                        .justify_center()
                        .items_center()
                        .children(|ui| {
                            ui.text(glyph)
                                .font(FontKind::Mono)
                                .text_size(11.0)
                                .text_color(glyph_col);
                        });
                    ui.row()
                        .w(Sizing::Grow(1.0))
                        .min_w(0)
                        .overflow_hidden()
                        .items_center()
                        .children(|ui| {
                            if prefix_match_len > 0 && item.label.is_char_boundary(prefix_match_len)
                            {
                                let head = &item.label[..prefix_match_len];
                                let tail = &item.label[prefix_match_len..];
                                ui.text(head)
                                    .font(FontKind::Mono)
                                    .text_size(12.0)
                                    .font_semibold()
                                    .text_color(t.accent);
                                if !tail.is_empty() {
                                    ui.text(tail)
                                        .font(FontKind::Mono)
                                        .text_size(12.0)
                                        .truncate();
                                }
                            } else {
                                ui.text(&item.label)
                                    .font(FontKind::Mono)
                                    .text_size(12.0)
                                    .truncate();
                            }
                        });
                    if !item.detail.is_empty() {
                        ui.row()
                            .max_w(108)
                            .min_w(0)
                            .overflow_hidden()
                            .children(|ui| {
                                ui.text(&item.detail)
                                    .font(FontKind::Mono)
                                    .text_size(10.5)
                                    .muted()
                                    .truncate();
                            });
                    }
                });
            let hit = ui
                .canvas(Sizing::FILL, Sizing::FILL)
                .aria_role(Role::Button)
                .aria_label(format_args!("补全项 {}", item.label))
                .paint(|_| {});
            if hit.clicked() {
                *action = Some(ConsoleAction::AcceptCompletion {
                    replace_start: rs,
                    replace_end: re,
                    label: item.label.clone(),
                });
            }
        });
}

/// Renders the interactive `.floatsuite/console.browser` tab (Chrome DevTools inline Console mode
/// by default, with 1-click switch to the Left-Editor / Right-Output|History Split workbench).
pub fn show_browser_console_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let divider_color = t.border;
    let row_hairline = t.border.alpha(if is_dark { 0.55 } else { 0.65 });
    let sel_bg = t.accent.alpha(if is_dark { 0.20 } else { 0.12 });
    let hover_bg = t.foreground.alpha(if is_dark { 0.05 } else { 0.04 });
    let err_bg = t.danger.alpha(if is_dark { 0.16 } else { 0.08 });
    let err_border = t.danger.alpha(if is_dark { 0.35 } else { 0.28 });
    let fn_color = if is_dark {
        Color::hex(0xC084FC)
    } else {
        Color::hex(0x7E22CE)
    };
    let obj_color = if is_dark {
        Color::hex(0x38BDF8)
    } else {
        Color::hex(0x0284C7)
    };

    let connected = app.browser_console.connected;
    let connecting = app.browser_console.connecting;
    let managed_moli = app.browser_console.managed_moli;
    let eval_busy = app.browser_console.eval_busy;
    let nav_busy = app.browser_console.nav_busy;
    let source_filter = app.browser_console.source_filter;
    let pre_enabled = app.browser_console.pre_request_enabled;
    let tunnel_running = app.browser_console.tunnel_running;
    let tunnel_starting = app.browser_console.tunnel_starting;
    let tunnel_transport = app.browser_console.tunnel_transport;
    let tunnel_header_trigger = app.browser_console.tunnel_header_trigger;
    let tunnel_use_pre_request = app.browser_console.tunnel_use_pre_request;
    let tunnel_request_count = app.browser_console.tunnel_request_count;
    let layout_mode = app.browser_console.layout_mode;
    let editor_tab = app.browser_console.editor_tab;
    let output_tab = app.browser_console.output_tab;
    let output_view_mode = app.browser_console.output_view_mode;
    let last_error = app.browser_console.last_error.clone();
    let total_entries = app.browser_console.entries.len();
    let console_cleared_notice = app.browser_console.console_cleared_notice;
    let selected_script_chars = if layout_mode == BrowserConsoleLayoutMode::Split
        && editor_tab == BrowserConsoleEditorTab::Script
    {
        selected_script_char_count(&app.browser_console)
    } else {
        None
    };
    let expanded_json_sig: (usize, u64) = {
        let set = &app.browser_console.expanded_json_paths;
        let mut xor_hash = 0u64;
        for k in set {
            let mut h = DefaultHasher::new();
            k.hash(&mut h);
            xor_hash ^= h.finish();
        }
        (set.len(), xor_hash)
    };

    // Read editor focus & Split overlay interaction state at top scope (and write back at the
    // exact same scope at the bottom).
    let editor_was_focused = ui.local("bc_editor_focused", || false);
    let overlay_interacting = ui.local("bc_split_overlay_interacting", || false);
    let prev_overlay_rect = ui.local("bc_split_overlay_rect", || Option::<cpui::Rect>::None);
    let mut editor_focused = false;
    let mut next_overlay_interacting = false;
    let mut next_overlay_rect: Option<cpui::Rect> = None;

    // Caret-aware byte offset for live V8 autocomplete (end of buffer in Console mode; exact
    // Winc Code Editor caret position in Split mode).
    let completion_caret_pos = if layout_mode == BrowserConsoleLayoutMode::Split
        && editor_tab == BrowserConsoleEditorTab::Script
    {
        let mut p = app
            .browser_console
            .script_editor
            .cursor
            .min(app.browser_console.js_input.len());
        while p > 0 && !app.browser_console.js_input.is_char_boundary(p) {
            p -= 1;
        }
        p
    } else {
        app.browser_console.js_input.len()
    };

    // O(1) memoized V8 completion refresh — ZERO sorting/hashing/cloning on idle frames!
    let input_changed = ui.local_mut("bc_prev_js_input", String::new, |slot| {
        if slot.as_str() != app.browser_console.js_input.as_str() {
            slot.clear();
            slot.push_str(&app.browser_console.js_input);
            true
        } else {
            false
        }
    });
    if input_changed {
        app.browser_console.completion_selected_idx = 0;
        app.browser_console.completion_navigated = false;
        if app.browser_console.completion_dismissed_for.as_deref()
            != Some(app.browser_console.js_input.as_str())
        {
            app.browser_console.completion_dismissed_for = None;
        }
        if layout_mode == BrowserConsoleLayoutMode::Console {
            app.browser_console.auto_scroll_bottom = true;
        }
    }

    let script_editor_active = layout_mode == BrowserConsoleLayoutMode::Console
        || editor_tab == BrowserConsoleEditorTab::Script;
    let completion_dismissed = app.browser_console.completion_dismissed_for.as_deref()
        == Some(app.browser_console.js_input.as_str());
    let mut dispatch_completion_receiver: Option<String> = None;

    if script_editor_active && !completion_dismissed {
        let memo_hit = {
            let active_tid = app
                .browser_console
                .selected_target()
                .map(|tg| tg.id.as_str());
            app.browser_console.completion_memo_key.as_ref().is_some_and(
                |(k_tid, k_input, k_caret, k_rev)| {
                    k_tid.as_deref() == active_tid
                        && k_input.as_str() == app.browser_console.js_input.as_str()
                        && *k_caret == completion_caret_pos
                        && *k_rev == app.browser_console.completion_cache_rev
                },
            )
        };
        if !memo_hit {
            let active_target_id = app
                .browser_console
                .selected_target()
                .map(|tg| tg.id.clone());
            let prefix_slice = &app.browser_console.js_input[..completion_caret_pos];
            if let Some(ctx) = parse_js_completion_context(prefix_slice) {
                let cached = active_target_id.as_ref().and_then(|tid| {
                    let key = (tid.clone(), ctx.receiver.clone());
                    app.browser_console
                        .completion_cache
                        .get(&key)
                        .map(Vec::as_slice)
                });
                if connected && cached.is_none() && active_target_id.is_some() {
                    if ctx.receiver.is_empty() {
                        dispatch_completion_receiver = Some(String::new());
                    } else {
                        app.browser_console.completion_debounce_receiver =
                            Some(ctx.receiver.clone());
                        app.browser_console.completion_debounce_due_at =
                            Some(ui.elapsed() + COMPLETION_DEBOUNCE);
                    }
                } else {
                    app.browser_console.completion_debounce_receiver = None;
                    app.browser_console.completion_debounce_due_at = None;
                }
                let (items, live) = build_devtools_completions(&ctx, cached);
                app.browser_console.completion_memo_items = items;
                app.browser_console.completion_memo_live = live;
                app.browser_console.completion_memo_replace_start = Some(ctx.replace_start);
                app.browser_console.completion_memo_replace_end = Some(completion_caret_pos);
            } else {
                app.browser_console.completion_memo_items.clear();
                app.browser_console.completion_memo_live = false;
                app.browser_console.completion_memo_replace_start = None;
                app.browser_console.completion_memo_replace_end = None;
                app.browser_console.completion_debounce_receiver = None;
                app.browser_console.completion_debounce_due_at = None;
            }
            app.browser_console.completion_memo_key = Some((
                active_target_id,
                app.browser_console.js_input.clone(),
                completion_caret_pos,
                app.browser_console.completion_cache_rev,
            ));
        }
        // Fire debounced CDP fetch once typing pauses for 120ms.
        if let Some(due) = app.browser_console.completion_debounce_due_at {
            let now = ui.elapsed();
            if now >= due {
                app.browser_console.completion_debounce_due_at = None;
                dispatch_completion_receiver =
                    app.browser_console.completion_debounce_receiver.take();
            } else {
                ui.request_repaint_after(due - now);
            }
        }
    }

    let split_find_open = layout_mode == BrowserConsoleLayoutMode::Split
        && match editor_tab {
            BrowserConsoleEditorTab::Script => app.browser_console.script_editor.find.open,
            BrowserConsoleEditorTab::PreRequest => app.browser_console.pre_request_editor.find.open,
        };
    let popup_open = script_editor_active
        && selected_script_chars.is_none()
        && !split_find_open
        && !completion_dismissed
        && app.browser_console.completion_memo_replace_start.is_some()
        && !app.browser_console.completion_memo_items.is_empty();
    let completion_count = app.browser_console.completion_memo_items.len();
    if completion_count > 0 && app.browser_console.completion_selected_idx >= completion_count {
        app.browser_console.completion_selected_idx = 0;
    }
    let selected_completion_idx = app.browser_console.completion_selected_idx;
    let completion_navigated = app.browser_console.completion_navigated;
    let completion_replace_start = app.browser_console.completion_memo_replace_start;
    let completion_replace_end = app
        .browser_console
        .completion_memo_replace_end
        .unwrap_or(completion_caret_pos);
    let completions_live = app.browser_console.completion_memo_live;
    let completion_fetching = dispatch_completion_receiver.is_some()
        || app.browser_console.completion_inflight.is_some();
    let completion_prefix: String = match completion_replace_start {
        Some(rs) if rs <= completion_replace_end && completion_replace_end <= app.browser_console.js_input.len()
            && app.browser_console.js_input.is_char_boundary(rs)
            && app.browser_console.js_input.is_char_boundary(completion_replace_end) =>
        {
            app.browser_console.js_input[rs..completion_replace_end].to_owned()
        }
        _ => String::new(),
    };
    let split_editor_active_focus = editor_was_focused
        || app.browser_console.focus_js_input
        || app.browser_console.script_editor.pending_focus_editor;
    let ghost_completion_suffix: Option<String> = if popup_open
        && (layout_mode != BrowserConsoleLayoutMode::Split || split_editor_active_focus)
    {
        app.browser_console
            .completion_memo_items
            .get(selected_completion_idx)
            .and_then(|item| {
                if completion_prefix.is_empty() {
                    Some(item.label.clone())
                } else {
                    item.label
                        .strip_prefix(completion_prefix.as_str())
                        .filter(|rest| !rest.is_empty())
                        .map(str::to_owned)
                }
            })
    } else {
        None
    };
    let mut split_caret_rect: Option<cpui::Rect> = None;
    let mut split_canvas_rect = cpui::Rect::default();
    let mut sync_browser_cfg = false;

    if app.browser_console.cached_distinct_sources_rev != app.browser_console.entries_rev {
        let mut seen: Vec<BrowserConsoleSource> = Vec::new();
        for e in &app.browser_console.entries {
            if !seen.contains(&e.source) {
                seen.push(e.source);
            }
        }
        app.browser_console.cached_distinct_sources = seen;
        app.browser_console.cached_distinct_sources_rev = app.browser_console.entries_rev;
    }
    let mut distinct_sources_buf = [BrowserConsoleSource::Manual; 8];
    let distinct_sources_len = app
        .browser_console
        .cached_distinct_sources
        .len()
        .min(distinct_sources_buf.len());
    distinct_sources_buf[..distinct_sources_len].copy_from_slice(
        &app.browser_console.cached_distinct_sources[..distinct_sources_len],
    );
    let distinct_sources = &distinct_sources_buf[..distinct_sources_len];
    let show_source_filter = distinct_sources.len() > 1 || source_filter.is_some();

    let selected_entry_idx: Option<usize> = app
        .browser_console
        .selected_entry_id
        .and_then(|id| {
            app.browser_console
                .entries
                .binary_search_by_key(&id, |e| e.id)
                .ok()
                .or_else(|| app.browser_console.entries.iter().position(|e| e.id == id))
        })
        .or_else(|| app.browser_console.entries.len().checked_sub(1));

    let mut action: Option<ConsoleAction> = None;
    let mut nav_moved = false;

    // Keyboard interception BEFORE textarea consumes Enter / Tab / ↑ / ↓ / Esc!
    let input_mods = ui.input();
    let cmd_held = input_mods.command;
    let shift_held = input_mods.shift;
    let is_single_line = !app.browser_console.js_input.contains('\n');
    if script_editor_active {
        if popup_open
            && (editor_was_focused || app.browser_console.focus_js_input)
            && ui.take_key(Key::Escape)
        {
            action = Some(ConsoleAction::DismissCompletion);
        } else if editor_was_focused || app.browser_console.focus_js_input {
            if ui.shortcut_pressed(cpui::Shortcut::command('l')) {
                action = Some(ConsoleAction::ClearEntries);
            } else if popup_open && !shift_held && !cmd_held && ui.take_key(Key::Tab) {
                if let Some(rs) = completion_replace_start
                    && let Some(item) = app
                        .browser_console
                        .completion_memo_items
                        .get(selected_completion_idx)
                {
                    action = Some(ConsoleAction::AcceptCompletion {
                        replace_start: rs,
                        replace_end: completion_replace_end,
                        label: item.label.clone(),
                    });
                }
            } else if popup_open && !shift_held && !cmd_held && ui.take_key(Key::Down) {
                action = Some(ConsoleAction::MoveCompletion(1));
                nav_moved = true;
            } else if popup_open && !shift_held && !cmd_held && ui.take_key(Key::Up) {
                action = Some(ConsoleAction::MoveCompletion(-1));
                nav_moved = true;
            } else if popup_open
                && completion_navigated
                && !shift_held
                && !cmd_held
                && ui.take_key(Key::Enter)
            {
                if let Some(rs) = completion_replace_start
                    && let Some(item) = app
                        .browser_console
                        .completion_memo_items
                        .get(selected_completion_idx)
                {
                    action = Some(ConsoleAction::AcceptCompletion {
                        replace_start: rs,
                        replace_end: completion_replace_end,
                        label: item.label.clone(),
                    });
                }
            } else if layout_mode == BrowserConsoleLayoutMode::Console {
                // Chrome DevTools Console mode: Enter executes immediately, Shift+Enter inserts newline,
                // and ↑/↓ on single-line input recalls command history.
                if !shift_held && ui.take_key(Key::Enter) {
                    let code = app.browser_console.js_input.clone();
                    if !code.trim().is_empty() {
                        action = Some(ConsoleAction::RunConsoleJs(code));
                    }
                } else if !popup_open
                    && is_single_line
                    && !shift_held
                    && !cmd_held
                    && ui.take_key(Key::Up)
                {
                    action = Some(ConsoleAction::RecallHistory(-1));
                } else if !popup_open
                    && is_single_line
                    && !shift_held
                    && !cmd_held
                    && ui.take_key(Key::Down)
                {
                    action = Some(ConsoleAction::RecallHistory(1));
                }
            } else if cmd_held && ui.take_key(Key::Enter) {
                // Split Editor mode: ⌘/Ctrl+Enter executes selected region when non-empty,
                // or the full script otherwise (without clearing the editor).
                if selected_script_chars.is_some() {
                    action = Some(ConsoleAction::RunSelectedScriptJs);
                } else if !app.browser_console.js_input.trim().is_empty() {
                    action = Some(ConsoleAction::RunAllScriptJs);
                }
            }
        }
    }

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .bg(t.background)
        .children(|ui| {
            // 1) Compact wrapping Winc top bar (zero gray bar) with `控制台 | 分栏` mode switch.
            let top_bar_w = ui.available_width();
            let cdp_input_w = (top_bar_w - 40.0).clamp(130.0, 196.0);
            let nav_input_w = (top_bar_w - 40.0).clamp(130.0, 220.0);
            ui.flow()
                .w_fill()
                .min_w(0)
                .px(14)
                .py(7)
                .gap_x(8)
                .gap_y(6)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    if connected {
                                let badge_name = if !app.browser_console.engine_label.is_empty() {
                                    app.browser_console.engine_label.as_str()
                                } else if !app.browser_console.browser_product.is_empty() {
                                    app.browser_console.browser_product.as_str()
                                } else {
                                    "CDP"
                                };
                                ui.badge(format_args!("● {badge_name}"))
                                    .tone(Tone::Success)
                                    .tooltip(format_args!(
                                        "已连接 CDP：{}",
                                        app.browser_console.cdp_http_url
                                    ));
                            } else if connecting {
                                ui.badge("◌ 连接中...").tone(Tone::Accent);
                            } else {
                                ui.badge("○ 未连接").tone(Tone::Neutral);
                            }

                            let engine_btn = ui
                                .button("启动浏览器 ▾")
                                .icon(IconName::Globe)
                                .outline()
                                .small()
                                .aria_label("启动或切换浏览器引擎")
                                .response();
                            ui.dropdown_menu(&engine_btn).children(|ui| {
                                let preferred_browser =
                                    app.global_dir.config.browser.preferred_browser.as_str();
                                let mut any_gui = false;
                                for b in app.browser.detected.iter().filter(|b| b.supports_gui) {
                                    any_gui = true;
                                    let is_def = preferred_browser.eq_ignore_ascii_case(&b.id);
                                    let clicked = match (b.version.as_deref(), is_def) {
                                        (Some(v), true) => ui
                                            .menu_item(format_args!(
                                                "启动 {} ({v} · 默认)",
                                                b.name
                                            ))
                                            .icon(IconName::Globe)
                                            .clicked(),
                                        (Some(v), false) => ui
                                            .menu_item(format_args!("启动 {} ({v})", b.name))
                                            .icon(IconName::Globe)
                                            .clicked(),
                                        (None, true) => ui
                                            .menu_item(format_args!("启动 {}（默认）", b.name))
                                            .icon(IconName::Globe)
                                            .clicked(),
                                        (None, false) => ui
                                            .menu_item(format_args!("启动 {}", b.name))
                                            .icon(IconName::Globe)
                                            .clicked(),
                                    };
                                    if clicked {
                                        action = Some(ConsoleAction::LaunchGuiBrowser(Some(
                                            b.id.clone(),
                                        )));
                                    }
                                }
                                if !any_gui
                                    && ui
                                        .menu_item("未检测到本机浏览器 · 打开设置…")
                                        .icon(IconName::Settings)
                                        .clicked()
                                {
                                    action = Some(ConsoleAction::OpenBrowserSettings);
                                }
                                ui.menu_separator();
                                let has_moli = app.browser.detected.iter().any(|b| {
                                    b.kind == floatsuite_core::browser::BrowserKind::Moli
                                });
                                if has_moli {
                                    if ui
                                        .menu_item("启动 Moli 无头引擎（后台无界面 CDP）")
                                        .icon(IconName::Terminal)
                                        .clicked()
                                    {
                                        action = Some(ConsoleAction::StartMoli);
                                    }
                                } else if ui
                                    .menu_item("按需下载 Moli 无头引擎…")
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::OpenBrowserSettings);
                                }
                                if ui
                                    .menu_item("重新扫描本机浏览器")
                                    .icon(IconName::Refresh)
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::RescanBrowsers);
                                }
                                if ui
                                    .menu_item("浏览器设置…")
                                    .icon(IconName::Settings)
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::OpenBrowserSettings);
                                }
                            });

                            if !connected {
                                let resp = ui
                                    .text_input(&mut app.browser_console.cdp_url_input)
                                    .placeholder("http://127.0.0.1:9222")
                                    .w(cdp_input_w)
                                    .aria_label("CDP 调试端点 URL")
                                    .response();
                                if resp.submitted() {
                                    action = Some(ConsoleAction::ConnectManualCdp);
                                }
                                if ui
                                    .button(if connecting { "连接中..." } else { "连接 CDP" })
                                    .primary()
                                    .small()
                                    .disabled(connecting)
                                    .aria_label("连接到 CDP 端点")
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::ConnectManualCdp);
                                }
                            } else {
                                let selected_target_label = app
                                    .browser_console
                                    .selected_target()
                                    .map(|tg| short_target_label(&tg.title, &tg.url))
                                    .unwrap_or_else(|| "选择标签页".to_owned());
                                let target_btn = ui
                                    .button(format_args!("{selected_target_label} ▾"))
                                    .outline()
                                    .small()
                                    .aria_label("选择浏览器页面标签")
                                    .response();
                                ui.dropdown_menu(&target_btn).children(|ui| {
                                    if app.browser_console.targets.is_empty() {
                                        let _ = ui.menu_item("暂无打开页面").disabled(true);
                                    } else {
                                        let sel_tid =
                                            app.browser_console.selected_target_id.as_deref();
                                        for tg in &app.browser_console.targets {
                                            let active = sel_tid == Some(tg.id.as_str());
                                            let prefix = if active { "● " } else { "" };
                                            let title = short_target_label(&tg.title, &tg.url);
                                            if ui
                                                .menu_item(format_args!("{prefix}{title}"))
                                                .icon(IconName::Globe)
                                                .clicked()
                                            {
                                                action =
                                                    Some(ConsoleAction::SelectTarget(tg.id.clone()));
                                            }
                                        }
                                    }
                                    ui.menu_separator();
                                    if ui
                                        .menu_item("新建空白标签页")
                                        .icon(IconName::Plus)
                                        .clicked()
                                    {
                                        action = Some(ConsoleAction::NewTab);
                                    }
                                    if ui
                                        .menu_item("刷新标签页列表")
                                        .icon(IconName::Refresh)
                                        .clicked()
                                    {
                                        action = Some(ConsoleAction::RefreshTargets);
                                    }
                                });

                                let nav_resp = ui
                                    .text_input(&mut app.browser_console.nav_url_input)
                                    .placeholder("https://target.example.com")
                                    .w(nav_input_w)
                                    .aria_label("浏览器导航 URL")
                                    .response();
                                if nav_resp.submitted() {
                                    action = Some(ConsoleAction::Navigate);
                                }
                                if ui
                                    .button(if nav_busy { "跳转中..." } else { "跳转" })
                                    .outline()
                                    .small()
                                    .disabled(nav_busy)
                                    .aria_label("导航当前浏览器标签页")
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::Navigate);
                                }
                                if ui
                                    .button("断开")
                                    .ghost()
                                    .small()
                                    .aria_label("断开 Browser Console")
                                    .tooltip(if managed_moli {
                                        "断开连接并关闭后台托管的 Moli 进程"
                                    } else {
                                        "断开当前 CDP 连接（不关闭本机浏览器窗口）"
                                    })
                                    .clicked()
                                {
                                    action = Some(ConsoleAction::Disconnect);
                                }
                            }

                    if top_bar_w >= if connected { 920.0 } else { 760.0 } {
                        ui.spacer();
                    }

                    let tunnel_btn = if tunnel_running {
                        let active_addr = app
                            .browser_console
                            .tunnel_bound_addr
                            .as_deref()
                            .unwrap_or_else(|| {
                                let s = app.browser_console.tunnel_addr_input.trim();
                                if s.is_empty() { "127.0.0.1:8081" } else { s }
                            });
                        let transport_lbl = match tunnel_transport {
                            CdpHttpTransport::Fetch => "Fetch",
                            CdpHttpTransport::Xhr => "XHR",
                        };
                        if let Some((_, port)) = active_addr.rsplit_once(':') {
                            ui.button(format_args!("● 隧道 :{port} ▾"))
                                .icon(IconName::Link)
                                .outline()
                                .small()
                                .aria_label("配置与启停 Browser Tunnel 浏览器隧道")
                                .tooltip(format_args!(
                                    "Browser Tunnel 运行中 ({active_addr} · {transport_lbl})，点击配置或复制代理命令"
                                ))
                                .response()
                        } else {
                            ui.button(format_args!("● 隧道 {active_addr} ▾"))
                                .icon(IconName::Link)
                                .outline()
                                .small()
                                .aria_label("配置与启停 Browser Tunnel 浏览器隧道")
                                .tooltip(format_args!(
                                    "Browser Tunnel 运行中 ({active_addr} · {transport_lbl})，点击配置或复制代理命令"
                                ))
                                .response()
                        }
                    } else {
                        ui.button(if tunnel_starting {
                            "◌ 隧道启动中..."
                        } else {
                            "隧道 ▾"
                        })
                        .icon(IconName::Link)
                        .outline()
                        .small()
                        .aria_label("配置与启停 Browser Tunnel 浏览器隧道")
                        .tooltip("Browser Tunnel：将 curl / Python / 外部代理流量经真实浏览器上下文发包")
                        .response()
                    };
                    ui.popover(&tunnel_btn)
                        .side(Side::Bottom)
                        .align(Align::End)
                        .children(|ui| {
                            let tunnel_bound_addr =
                                app.browser_console.tunnel_bound_addr.clone();
                            let tunnel_active_addr = tunnel_bound_addr.clone().unwrap_or_else(|| {
                                let s = app.browser_console.tunnel_addr_input.trim();
                                if s.is_empty() {
                                    "127.0.0.1:8081".to_owned()
                                } else {
                                    s.to_owned()
                                }
                            });
                            let tunnel_port_tag = tunnel_active_addr
                                .rsplit_once(':')
                                .map(|(_, p)| format!(":{p}"))
                                .unwrap_or_else(|| tunnel_active_addr.clone());
                            let main_proxy_addr = app
                                .proxy
                                .bound_addr
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| {
                                    let trimmed = app.proxy.listen_addr_input.trim();
                                    if trimmed.is_empty() {
                                        "127.0.0.1:8080"
                                    } else {
                                        trimmed
                                    }
                                })
                                .to_owned();
                            let example_target_url = app
                                .browser_console
                                .selected_target()
                                .map(|tg| tg.url.trim())
                                .filter(|u| {
                                    u.starts_with("http://") || u.starts_with("https://")
                                })
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    "https://target.example.com/api".to_owned()
                                });
                            let tunnel_last_error =
                                app.browser_console.tunnel_last_error.clone();
                            ui.column()
                                .w(332)
                                .gap(10)
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            ui.text("Browser Tunnel")
                                                .text_size(13)
                                                .font_semibold()
                                                .text_color(t.foreground);
                                            if tunnel_running {
                                                ui.badge("运行中").tone(Tone::Success);
                                            } else if tunnel_starting {
                                                ui.badge("启动中...").tone(Tone::Accent);
                                            } else {
                                                ui.badge("未启动").tone(Tone::Neutral);
                                            }
                                            ui.spacer();
                                            if tunnel_running || tunnel_starting {
                                                if ui
                                                    .button("停止")
                                                    .outline()
                                                    .small()
                                                    .aria_label("停止 Browser Tunnel")
                                                    .clicked()
                                                {
                                                    action = Some(ConsoleAction::ToggleTunnel);
                                                }
                                            } else if ui
                                                .button("启动隧道")
                                                .primary()
                                                .small()
                                                .aria_label("启动 Browser Tunnel")
                                                .clicked()
                                            {
                                                action = Some(ConsoleAction::ToggleTunnel);
                                            }
                                        });

                                    ui.text(
                                        "无页面注入 · 零改 CSP：将发往隧道端口的外部 HTTP/HTTPS 代理请求直接交给浏览器原生 Fetch/XHR 执行（无需加任何请求头）。",
                                    )
                                    .text_size(11.5)
                                    .text_color(t.muted_foreground);

                                    if !connected {
                                        ui.text("提示：转发请求前请先在顶部启动浏览器或连接 CDP。")
                                            .text_size(11.5)
                                            .text_color(t.warning);
                                    }

                                    if let Some(err) = &tunnel_last_error {
                                        ui.text(err)
                                            .text_size(11.5)
                                            .text_color(t.danger);
                                    }

                                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            ui.text("监听地址")
                                                .text_size(12)
                                                .text_color(t.muted_foreground)
                                                .w(60);
                                            let addr_resp = ui
                                                .text_input(&mut app.browser_console.tunnel_addr_input)
                                                .placeholder("127.0.0.1:8081")
                                                .w(Sizing::Grow(1.0))
                                                .aria_label("Browser Tunnel 监听地址")
                                                .response();
                                            if addr_resp.submitted() {
                                                action = Some(ConsoleAction::StartOrRestartTunnel);
                                            }
                                            if tunnel_running
                                                && tunnel_bound_addr.as_deref()
                                                    != Some(app.browser_console.tunnel_addr_input.trim())
                                                && ui
                                                    .button("应用")
                                                    .outline()
                                                    .small()
                                                    .aria_label("按新地址重启 Browser Tunnel")
                                                    .clicked()
                                            {
                                                action = Some(ConsoleAction::StartOrRestartTunnel);
                                            }
                                        });

                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .gap(8)
                                        .children(|ui| {
                                            ui.text("执行引擎")
                                                .text_size(12)
                                                .text_color(t.muted_foreground)
                                                .w(60);
                                            let mut cur_transport = tunnel_transport;
                                            if ui
                                                .segmented(&mut cur_transport)
                                                .small()
                                                .aria_label("切换 Browser Tunnel 默认传输引擎")
                                                .children(|g| {
                                                    g.item(CdpHttpTransport::Fetch, "Fetch");
                                                    g.item(CdpHttpTransport::Xhr, "XHR");
                                                })
                                            {
                                                action = Some(ConsoleAction::SetTunnelTransport(
                                                    cur_transport,
                                                ));
                                            }
                                        });

                                    let main_proxy_port_tag = main_proxy_addr
                                        .rsplit_once(':')
                                        .map(|(_, p)| format!(":{p}"))
                                        .unwrap_or_else(|| main_proxy_addr.clone());
                                    let mut hdr_trig = tunnel_header_trigger;
                                    if ui
                                        .checkbox(
                                            &mut hdr_trig,
                                            format!(
                                                "同时允许主代理 {main_proxy_port_tag} 按头触发（可选）"
                                            ),
                                        )
                                        .tooltip(format!(
                                            "开启后，向主代理 ({main_proxy_addr}) 发包时加 X-FloatSuite-Browser: fetch/xhr 也可走浏览器；直接用 {tunnel_port_tag} 隧道时无需加头"
                                        ))
                                        .changed()
                                    {
                                        action = Some(ConsoleAction::SetTunnelHeaderTrigger(hdr_trig));
                                    }

                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .gap(6)
                                        .children(|ui| {
                                            let mut use_pre = tunnel_use_pre_request;
                                            if ui
                                                .checkbox(
                                                    &mut use_pre,
                                                    "转发前执行「前置签名」脚本",
                                                )
                                                .tooltip("若已在工作区「前置签名」标签启用并编写脚本，转发前会在页面上下文自动执行")
                                                .changed()
                                            {
                                                action = Some(
                                                    ConsoleAction::SetTunnelUsePreRequest(use_pre),
                                                );
                                            }
                                            if tunnel_use_pre_request && !pre_enabled {
                                                ui.spacer();
                                                if ui
                                                    .button("去配置 →")
                                                    .ghost()
                                                    .small()
                                                    .aria_label("打开前置签名脚本配置")
                                                    .clicked()
                                                {
                                                    action =
                                                        Some(ConsoleAction::OpenPreRequestEditor);
                                                }
                                            }
                                        });

                                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

                                    ui.flow()
                                        .w_fill()
                                        .gap_x(6)
                                        .gap_y(6)
                                        .children(|ui| {
                                            let proxy_url = format!("http://{tunnel_active_addr}");
                                            if ui
                                                .button("复制代理地址")
                                                .icon(IconName::Copy)
                                                .outline()
                                                .small()
                                                .aria_label("复制 Browser Tunnel 代理地址")
                                                .clicked()
                                            {
                                                action = Some(ConsoleAction::CopyText(proxy_url));
                                            }

                                            let curl_cmd = format!(
                                                "curl -k -x http://{tunnel_active_addr} {example_target_url}"
                                            );
                                            if ui
                                                .button("复制 curl")
                                                .icon(IconName::Copy)
                                                .outline()
                                                .small()
                                                .aria_label("复制独立隧道 curl 示例命令")
                                                .clicked()
                                            {
                                                action = Some(ConsoleAction::CopyText(curl_cmd));
                                            }

                                            let mode_val = match tunnel_transport {
                                                CdpHttpTransport::Fetch => "fetch",
                                                CdpHttpTransport::Xhr => "xhr",
                                            };
                                            let hdr_curl = format!(
                                                "curl -k -x http://{main_proxy_addr} -H \"X-FloatSuite-Browser: {mode_val}\" {example_target_url}"
                                            );
                                            if ui
                                                .button("头触发 curl")
                                                .icon(IconName::Copy)
                                                .ghost()
                                                .small()
                                                .aria_label("复制主代理请求头触发 curl 示例命令")
                                                .clicked()
                                            {
                                                action = Some(ConsoleAction::CopyText(hdr_curl));
                                            }
                                        });

                                    let foot_note = if tunnel_request_count > 0 {
                                        format!(
                                            "自动按 Origin 匹配同源标签页 · 本会话已转发 {tunnel_request_count} 次"
                                        )
                                    } else {
                                        "自动按 Origin 匹配同源标签页，建议在目标站点登录后保持页面打开"
                                            .to_owned()
                                    };
                                    ui.text(foot_note)
                                        .text_size(11)
                                        .text_color(t.muted_foreground);
                                });
                        });

                    let mut cur_layout = layout_mode;
                    if ui
                        .segmented(&mut cur_layout)
                        .small()
                        .aria_label("切换控制台布局模式")
                        .children(|g| {
                            g.item(BrowserConsoleLayoutMode::Console, "控制台");
                            g.item(BrowserConsoleLayoutMode::Split, "分栏");
                        })
                    {
                        action = Some(ConsoleAction::SetLayoutMode(cur_layout));
                    }
                });

            ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

            // 2) Dismissible inline error strip (if any)
            if let Some(err) = &last_error {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .px(14)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .bg(err_bg)
                    .children(|ui| {
                        ui.text(err)
                            .text_size(12)
                            .text_color(t.danger)
                            .w(Sizing::Grow(1.0));
                        if ui.button("关闭").ghost().small().clicked() {
                            action = Some(ConsoleAction::DismissError);
                        }
                    });
                ui.row().w_fill().h(1).bg(err_border).children(|_| {});
            }

            // 3) Active layout body
            match layout_mode {
                BrowserConsoleLayoutMode::Console => {
                    // ── CHROME DEVTOOLS INLINE STREAM CONSOLE (DEFAULT) ──
                    // Thin DevTools sub-toolbar: Clear | Filter | Source dropdown | Pre-request
                    let sub_avail_w = ui.available_width();
                    let filter_w = if sub_avail_w < 460.0 { 140.0 } else { 220.0 };
                    ui.flow()
                        .w_fill()
                        .min_w(0)
                        .px(12)
                        .py(5)
                        .gap_x(8)
                        .gap_y(5)
                        .items_center()
                        .bg(t.background)
                        .children(|ui| {
                            if ui
                                .button("")
                                .icon(IconName::Trash)
                                .ghost()
                                .small()
                                .disabled(total_entries == 0 && !console_cleared_notice)
                                .aria_label("清空控制台日志")
                                .tooltip("清空控制台 (⌘/Ctrl+L)")
                                .clicked()
                            {
                                action = Some(ConsoleAction::ClearEntries);
                            }

                            ui.column().w(1).h(16).bg(divider_color).children(|_| {});

                            let filter_resp =
                                ui.text_input(&mut app.browser_console.stream_filter_text)
                                    .placeholder("筛选器")
                                    .w(filter_w)
                                    .aria_label("筛选控制台输出")
                                    .response();
                            if app.browser_console.focus_stream_filter {
                                ui.focus(&filter_resp);
                                app.browser_console.focus_stream_filter = false;
                            }
                            if !app.browser_console.stream_filter_text.is_empty()
                                && ui
                                    .button("×")
                                    .ghost()
                                    .small()
                                    .aria_label("清除筛选词")
                                    .clicked()
                            {
                                action = Some(ConsoleAction::ClearFilterText);
                            }

                            let src_btn = match source_filter {
                                None => ui
                                    .button("所有来源 ▾")
                                    .ghost()
                                    .small()
                                    .aria_label("按来源筛选控制台")
                                    .response(),
                                Some(s) => ui
                                    .button(format_args!("{} ▾", s.label()))
                                    .ghost()
                                    .small()
                                    .aria_label("按来源筛选控制台")
                                    .response(),
                            };
                            ui.dropdown_menu(&src_btn).children(|ui| {
                                let all_prefix = if source_filter.is_none() { "● " } else { "" };
                                if ui.menu_item(format_args!("{all_prefix}所有来源")).clicked() {
                                    action = Some(ConsoleAction::SetFilter(None));
                                }
                                ui.menu_separator();
                                for src in [
                                    BrowserConsoleSource::Manual,
                                    BrowserConsoleSource::Tunnel,
                                    BrowserConsoleSource::Repeater,
                                    BrowserConsoleSource::Fuzzer,
                                    BrowserConsoleSource::Proxy,
                                    BrowserConsoleSource::Agent,
                                    BrowserConsoleSource::Plugin,
                                ] {
                                    let pfx = if source_filter == Some(src) { "● " } else { "" };
                                    if ui
                                        .menu_item(format_args!("{pfx}{}", src.label()))
                                        .clicked()
                                    {
                                        action = Some(ConsoleAction::SetFilter(Some(src)));
                                    }
                                }
                            });

                            let pre_btn_label = if pre_enabled {
                                "前置签名 ●"
                            } else {
                                "前置签名"
                            };
                            if ui
                                .button(pre_btn_label)
                                .ghost()
                                .small()
                                .aria_label("前置签名脚本")
                                .tooltip("打开工作区前置签名脚本编辑器（Repeater / Fuzzer 经浏览器发包前自动执行）")
                                .clicked()
                            {
                                action = Some(ConsoleAction::OpenPreRequestEditor);
                            }
                        });

                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

                    // Cached filtered entry indices (chronological order, zero work on steady frames)
                    let filter_q_trimmed = app.browser_console.stream_filter_text.trim();
                    let filter_hash = {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        filter_q_trimmed.hash(&mut h);
                        h.finish()
                    };
                    let filter_key = (
                        app.browser_console.entries_rev,
                        source_filter,
                        filter_q_trimmed.len(),
                        filter_hash,
                    );
                    if app.browser_console.cached_filter_key != Some(filter_key) {
                        let filter_q = filter_q_trimmed.to_owned();
                        let indices: Vec<usize> = app
                            .browser_console
                            .entries
                            .iter()
                            .enumerate()
                            .filter(|(_, e)| {
                                if let Some(f) = source_filter
                                    && e.source != f
                                {
                                    return false;
                                }
                                if filter_q.is_empty() {
                                    return true;
                                }
                                contains_ignore_ascii_case(&e.code_or_summary, &filter_q)
                                    || contains_ignore_ascii_case(&e.result_text, &filter_q)
                                    || contains_ignore_ascii_case(&e.target_title, &filter_q)
                                    || e.console_logs
                                        .iter()
                                        .any(|l| contains_ignore_ascii_case(l, &filter_q))
                            })
                            .map(|(i, _)| i)
                            .collect();
                        app.browser_console.cached_filtered_indices = indices;
                        app.browser_console.cached_filter_key = Some(filter_key);
                    }

                    let stream_avail_w = ui.available_width().max(320.0);
                    let wrap_cols = (((stream_avail_w - 110.0) / 7.5).floor() as usize).clamp(40, 160);
                    if app.browser_console.cached_wrap_cols != wrap_cols {
                        app.browser_console.stream_wrap_cache.clear();
                        app.browser_console.stream_entry_cache.clear();
                        app.browser_console.cached_wrap_cols = wrap_cols;
                    }

                    const STREAM_WRAP_CACHE_CAP: usize = 1536;
                    const STREAM_JSON_CACHE_CAP: usize = 512;
                    let filtered_len = app.browser_console.cached_filtered_indices.len();
                    let filtered_ids: Arc<Vec<u64>> = ui.local_mut(
                        "bc_stream_filtered_ids",
                        || {
                            (
                                Option::<(u64, Option<BrowserConsoleSource>, usize, u64)>::None,
                                Arc::new(Vec::new()),
                            )
                        },
                        |cache| {
                            if cache.0 != Some(filter_key) {
                                let ids: Vec<u64> = app
                                    .browser_console
                                    .cached_filtered_indices
                                    .iter()
                                    .map(|&idx| app.browser_console.entries[idx].id)
                                    .collect();
                                cache.0 = Some(filter_key);
                                cache.1 = Arc::new(ids);
                            }
                            Arc::clone(&cache.1)
                        },
                    );

                    // Virtualized Chrome DevTools output stream (O(visible rows) widgets + lazy
                    // per-visible-row wrap/JSON caching; zero O(N) pre-pass and zero re-layout of
                    // off-screen entries on every keystroke in the `›` prompt).
                    if filtered_len > 0 {
                        let list_resp = ui
                            .column()
                            .w_fill()
                            .min_w(0)
                            .min_h(0)
                            .h(Sizing::Grow(1.0))
                            .children(|ui| {
                                ui.list(filtered_len)
                                    .estimated_row_height(68.0)
                                    .fill()
                                    .scrollbar_gutter()
                                    .row_key(|fi| filtered_ids[fi])
                                    .show(|ui, fi| {
                                let idx = app.browser_console.cached_filtered_indices[fi];
                                let entry_id = app.browser_console.entries[idx].id;
                                let expanded =
                                    app.browser_console.expanded_entries.contains(&entry_id);
                                let cache_key = (entry_id, wrap_cols);

                                // Lazy cache population strictly for visible rows.
                                let is_large = if let Some(cached) =
                                    app.browser_console.stream_entry_cache.get(&cache_key)
                                {
                                    cached.is_large
                                } else {
                                    if app.browser_console.stream_entry_cache.len()
                                        >= STREAM_WRAP_CACHE_CAP
                                    {
                                        app.browser_console.stream_entry_cache.clear();
                                    }
                                    let entry = &app.browser_console.entries[idx];
                                    let is_large = is_large_stream_output(&entry.result_text);
                                    let reserve_w = if entry.jump_target.is_some()
                                        || entry.replay_js.is_some()
                                    {
                                        240.0
                                    } else {
                                        120.0
                                    };
                                    let code_wrap_cols =
                                        (((stream_avail_w - reserve_w).max(120.0) / 7.5).floor()
                                            as usize)
                                            .clamp(18, 160);
                                    let code_display = if entry.code_or_summary.len() > 280
                                        || entry.code_or_summary.lines().count() > 4
                                    {
                                        let mut s = String::new();
                                        for (li, line) in
                                            entry.code_or_summary.lines().take(4).enumerate()
                                        {
                                            if li > 0 {
                                                s.push('\n');
                                            }
                                            s.push_str(&truncate_chars(
                                                line,
                                                code_wrap_cols.min(110),
                                            ));
                                        }
                                        s.push_str(" …");
                                        s
                                    } else {
                                        soft_wrap_long_lines(
                                            &entry.code_or_summary,
                                            code_wrap_cols,
                                        )
                                    };
                                    let compact_preview = if is_large {
                                        Some(compact_stream_preview(
                                            &entry.result_text,
                                            wrap_cols,
                                        ))
                                    } else {
                                        None
                                    };
                                    app.browser_console.stream_entry_cache.insert(
                                        cache_key,
                                        crate::state::BrowserConsoleStreamEntryCache {
                                            is_large,
                                            code_display,
                                            compact_preview,
                                        },
                                    );
                                    is_large
                                };

                                if (!is_large || expanded)
                                    && !app.browser_console.stream_wrap_cache.contains_key(&cache_key)
                                {
                                    if app.browser_console.stream_wrap_cache.len()
                                        >= STREAM_WRAP_CACHE_CAP
                                    {
                                        app.browser_console.stream_wrap_cache.clear();
                                    }
                                    let raw = &app.browser_console.entries[idx].result_text;
                                    let capped = if raw.chars().nth(65_536).is_some() {
                                        let pfx: String = raw.chars().take(65_536).collect();
                                        format!(
                                            "{pfx}\n…（内容超过 64 KB，请点击右侧「复制」获取完整文本）"
                                        )
                                    } else {
                                        raw.clone()
                                    };
                                    let wrapped = soft_wrap_long_lines(&capped, wrap_cols);
                                    app.browser_console
                                        .stream_wrap_cache
                                        .insert(cache_key, wrapped);
                                }
                                if expanded
                                    && app.browser_console.entries[idx].detail_text.is_some()
                                {
                                    let detail_key = (entry_id | (1u64 << 63), wrap_cols);
                                    if !app
                                        .browser_console
                                        .stream_wrap_cache
                                        .contains_key(&detail_key)
                                    {
                                        if app.browser_console.stream_wrap_cache.len()
                                            >= STREAM_WRAP_CACHE_CAP
                                        {
                                            app.browser_console.stream_wrap_cache.clear();
                                        }
                                        if let Some(detail) =
                                            app.browser_console.entries[idx].detail_text.as_deref()
                                        {
                                            let wrapped_detail =
                                                soft_wrap_long_lines(detail, wrap_cols);
                                            app.browser_console
                                                .stream_wrap_cache
                                                .insert(detail_key, wrapped_detail);
                                        }
                                    }
                                }
                                let stream_json = if app.browser_console.entries[idx].ok {
                                    if let Some(cached) =
                                        app.browser_console.stream_json_cache.get(&entry_id)
                                    {
                                        cached.clone()
                                    } else {
                                        if app.browser_console.stream_json_cache.len()
                                            >= STREAM_JSON_CACHE_CAP
                                        {
                                            app.browser_console.stream_json_cache.clear();
                                        }
                                        let parsed = parse_inspectable_json(
                                            &app.browser_console.entries[idx].result_text,
                                        );
                                        app.browser_console
                                            .stream_json_cache
                                            .insert(entry_id, parsed.clone());
                                        parsed
                                    }
                                } else {
                                    None
                                };

                                let entry = &app.browser_console.entries[idx];
                                let entry_ok = entry.ok;
                                let entry_vtype = entry.value_type.as_str();
                                let entry_is_fn = entry_vtype == "function"
                                    || entry.result_text.starts_with("ƒ ")
                                    || entry.result_text.starts_with("function ");
                                let entry_is_empty_str = entry_ok
                                    && entry_vtype == "string"
                                    && entry.result_text.is_empty();
                                let val_color = if entry_is_empty_str {
                                    t.muted_foreground
                                } else {
                                    result_value_color(
                                        &t,
                                        if entry_is_fn { "function" } else { entry_vtype },
                                        entry_ok,
                                    )
                                };
                                let entry_cache =
                                    app.browser_console.stream_entry_cache.get(&cache_key);
                                let code_display: &str = entry_cache
                                    .map(|c| c.code_display.as_str())
                                    .unwrap_or(entry.code_or_summary.as_str());
                                let res_bg = if entry_ok { t.background } else { err_bg };
                                let res_border = if entry_ok {
                                    row_hairline
                                } else {
                                    err_border
                                };
                                let display_text: &str = if entry_is_empty_str {
                                    "\"\""
                                } else if is_large && !expanded {
                                    entry_cache
                                        .and_then(|c| c.compact_preview.as_deref())
                                        .unwrap_or(entry.result_text.as_str())
                                } else {
                                    app.browser_console
                                        .stream_wrap_cache
                                        .get(&cache_key)
                                        .map(String::as_str)
                                        .unwrap_or(entry.result_text.as_str())
                                };
                                let json_pal = devtools_json_palette(&t);

                                ui.column()
                                    .w_fill()
                                    .min_w(0)
                                    .bg(t.background)
                                    .children(|ui| {
                                        // ── Input line: `› code` ──
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .px(12)
                                            .py(5)
                                            .gap(8)
                                            .items_start()
                                            .bg(t.background)
                                            .children(|ui| {
                                                ui.text("›")
                                                    .font(FontKind::Mono)
                                                    .text_size(12.5)
                                                    .muted();
                                                ui.column()
                                                    .w(Sizing::Grow(1.0))
                                                    .min_w(0)
                                                    .children(|ui| {
                                                        ui.text(code_display)
                                                            .font(FontKind::Mono)
                                                            .text_size(12.5);
                                                    });
                                                ui.row()
                                                    .gap(6)
                                                    .items_center()
                                                    .children(|ui| {
                                                        if let Some(jt) = &entry.jump_target {
                                                            if ui
                                                                .button(format_args!(
                                                                    "{} ↗",
                                                                    entry.source_label
                                                                ))
                                                                .outline()
                                                                .small()
                                                                .aria_label(format_args!(
                                                                    "跳转到第 {entry_id} 条来源"
                                                                ))
                                                                .tooltip("点击跳转到对应的 Repeater / Fuzzer / Proxy / AI 标签页")
                                                                .clicked()
                                                            {
                                                                action = Some(
                                                                    ConsoleAction::JumpTo(
                                                                        jt.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        } else if entry.source
                                                            != BrowserConsoleSource::Manual
                                                        {
                                                            ui.badge(&entry.source_label)
                                                                .tone(source_tone(entry.source));
                                                        }
                                                        if entry.elapsed_ms > 0 {
                                                            ui.text(format_args!(
                                                                "{}ms",
                                                                entry.elapsed_ms
                                                            ))
                                                            .text_size(10.5)
                                                            .muted()
                                                            .tabular_nums(true);
                                                        }
                                                        if let Some(rjs) = &entry.replay_js {
                                                            let btn_text = if entry.source
                                                                == BrowserConsoleSource::Manual
                                                            {
                                                                "载入"
                                                            } else {
                                                                "控制台复现"
                                                            };
                                                            if ui
                                                                .button(btn_text)
                                                                .ghost()
                                                                .small()
                                                                .aria_label(format_args!(
                                                                    "在控制台复现第 {entry_id} 条"
                                                                ))
                                                                .tooltip("载入到控制台输入框，可修改后直接执行")
                                                                .clicked()
                                                            {
                                                                action = Some(
                                                                    ConsoleAction::LoadIntoEditor(
                                                                        rjs.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                        if entry.source
                                                            == BrowserConsoleSource::Manual
                                                            && ui
                                                                .button("重跑")
                                                                .ghost()
                                                                .small()
                                                                .disabled(!connected || eval_busy)
                                                                .aria_label(format_args!(
                                                                    "重新执行第 {entry_id} 条命令"
                                                                ))
                                                                .clicked()
                                                        {
                                                            action =
                                                                Some(ConsoleAction::RunScriptJs(
                                                                    entry.code_or_summary.clone(),
                                                                ));
                                                        }
                                                    });
                                            });
                                        ui.row().w_fill().h(1).bg(row_hairline).children(|_| {});

                                        // ── Output line: `‹ value` ──
                                        ui.column()
                                            .w_fill()
                                            .min_w(0)
                                            .bg(res_bg)
                                            .children(|ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .px(12)
                                                    .py(5)
                                                    .gap(8)
                                                    .items_start()
                                                    .children(|ui| {
                                                        ui.text(if entry_ok { "‹" } else { "✕" })
                                                            .font(FontKind::Mono)
                                                            .text_size(12.5)
                                                            .text_color(if entry_ok {
                                                                t.muted_foreground
                                                            } else {
                                                                t.danger
                                                            });
                                                        ui.column()
                                                            .w(Sizing::Grow(1.0))
                                                            .min_w(0)
                                                            .gap(4)
                                                            .children(|ui| {
                                                                if let Some(ref json_val) =
                                                                    stream_json
                                                                {
                                                                    let (flat_rows, _) =
                                                                        get_or_flatten_devtools_json(
                                                                            ui,
                                                                            false,
                                                                            entry_id,
                                                                            json_val,
                                                                            false,
                                                                            &app.browser_console
                                                                                .expanded_json_paths,
                                                                            expanded_json_sig,
                                                                        );
                                                                    if flat_rows.len() <= 16 {
                                                                        for row in flat_rows.iter()
                                                                        {
                                                                            render_flat_devtools_json_row(
                                                                                ui,
                                                                                entry_id,
                                                                                row,
                                                                                json_val,
                                                                                json_pal,
                                                                                &mut action,
                                                                            );
                                                                        }
                                                                    } else {
                                                                        let list_h = ((flat_rows
                                                                            .len()
                                                                            as f32)
                                                                            * 22.0)
                                                                            .min(352.0);
                                                                        ui.list(flat_rows.len())
                                                                            .row_height(22.0)
                                                                            .w(Sizing::FILL)
                                                                            .h(list_h)
                                                                            .scrollbar_gutter()
                                                                            .show(|ui, ridx| {
                                                                                render_flat_devtools_json_row(
                                                                                    ui,
                                                                                    entry_id,
                                                                                    &flat_rows[ridx],
                                                                                    json_val,
                                                                                    json_pal,
                                                                                    &mut action,
                                                                                );
                                                                            });
                                                                    }
                                                                } else if entry_is_fn && entry_ok {
                                                                    ui.rich_text::<()>(|rt| {
                                                                        rt.text(display_text)
                                                                            .italic()
                                                                            .text_color(val_color);
                                                                    });
                                                                } else {
                                                                    ui.text(display_text)
                                                                        .font(FontKind::Mono)
                                                                        .text_size(12.5)
                                                                        .text_color(val_color);
                                                                }
                                                                if (stream_json.is_none()
                                                                    && is_large)
                                                                    || entry.detail_text.is_some()
                                                                {
                                                                    let toggle_clicked = if expanded {
                                                                        let lbl = if entry
                                                                            .detail_text
                                                                            .is_some()
                                                                        {
                                                                            "▾ 收起详情"
                                                                        } else {
                                                                            "▾ 收起输出"
                                                                        };
                                                                        ui.button(lbl)
                                                                            .ghost()
                                                                            .small()
                                                                            .aria_label(
                                                                                format_args!(
                                                                                    "切换第 {entry_id} 条输出展开"
                                                                                ),
                                                                            )
                                                                            .clicked()
                                                                    } else if entry
                                                                        .detail_text
                                                                        .is_some()
                                                                    {
                                                                        ui.button(
                                                                            "▸ 展开详情（请求 / 响应）",
                                                                        )
                                                                        .ghost()
                                                                        .small()
                                                                        .aria_label(format_args!(
                                                                            "切换第 {entry_id} 条输出展开"
                                                                        ))
                                                                        .clicked()
                                                                    } else {
                                                                        ui.button(format_args!(
                                                                            "▸ 展开全部 ({})",
                                                                            ByteSizeKbDisplay(
                                                                                entry
                                                                                    .result_text
                                                                                    .len()
                                                                            )
                                                                        ))
                                                                        .ghost()
                                                                        .small()
                                                                        .aria_label(format_args!(
                                                                            "切换第 {entry_id} 条输出展开"
                                                                        ))
                                                                        .clicked()
                                                                    };
                                                                    if toggle_clicked {
                                                                        action = Some(
                                                                            ConsoleAction::ToggleExpandEntry(
                                                                                entry_id,
                                                                            ),
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                        if ui
                                                            .button("复制")
                                                            .ghost()
                                                            .small()
                                                            .aria_label(format_args!(
                                                                "复制第 {entry_id} 条结果"
                                                            ))
                                                            .clicked()
                                                        {
                                                            let copy_payload = if expanded
                                                                && let Some(d) = &entry.detail_text
                                                            {
                                                                d.clone()
                                                            } else {
                                                                entry.result_text.clone()
                                                            };
                                                            action = Some(ConsoleAction::CopyText(
                                                                copy_payload,
                                                            ));
                                                        }
                                                    });

                                                // Expanded structured detail panel (HTTP headers/body, Fuzzer stats, etc.)
                                                if expanded
                                                    && entry.detail_text.is_some()
                                                    && let Some(wrapped_detail) = app
                                                        .browser_console
                                                        .stream_wrap_cache
                                                        .get(&(entry_id | (1u64 << 63), wrap_cols))
                                                {
                                                    ui.column()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .pl(32)
                                                        .pr(14)
                                                        .pb(8)
                                                        .children(|ui| {
                                                            ui.column()
                                                                .w_fill()
                                                                .min_w(0)
                                                                .p(10)
                                                                .rounded(6)
                                                                .border(1, divider_color)
                                                                .bg(t.background)
                                                                .children(|ui| {
                                                                    ui.text(wrapped_detail)
                                                                        .font(FontKind::Mono)
                                                                        .text_size(11.5)
                                                                        .muted();
                                                                });
                                                        });
                                                }

                                                // Optional captured console.* logs & alert/confirm dialogs
                                                for log in &entry.console_logs {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .pl(32)
                                                        .pr(12)
                                                        .pb(4)
                                                        .children(|ui| {
                                                            ui.text(log)
                                                                .font(FontKind::Mono)
                                                                .text_size(11.5)
                                                                .muted();
                                                        });
                                                }
                                                for dlg in &entry.dialogs {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .pl(32)
                                                        .pr(12)
                                                        .pb(4)
                                                        .children(|ui| {
                                                            ui.text(format_args!("[Dialog] {dlg}"))
                                                                .font(FontKind::Mono)
                                                                .text_size(11.5)
                                                                .text_color(t.warning);
                                                        });
                                                }
                                            });
                                        ui.row().w_fill().h(1).bg(res_border).children(|_| {});
                                    });
                                })
                            });

                        if app.browser_console.auto_scroll_bottom {
                            ui.scroll_to_row(&list_resp, filtered_len - 1);
                            ui.scroll_to_end(&list_resp);
                            app.browser_console.auto_scroll_bottom = false;
                        }
                    } else {
                        app.browser_console.auto_scroll_bottom = false;
                        // Subtle Chrome DevTools "已清除控制台" banner when empty
                        if console_cleared_notice {
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .px(14)
                                .py(5)
                                .items_center()
                                .justify_between()
                                .bg(t.background)
                                .children(|ui| {
                                    ui.rich_text::<()>(|rt| {
                                        rt.text("已清除控制台")
                                            .italic()
                                            .text_color(t.muted_foreground);
                                    });
                                    ui.text("Console")
                                        .font(FontKind::Mono)
                                        .text_size(11.0)
                                        .muted();
                                });
                            ui.row().w_fill().h(1).bg(row_hairline).children(|_| {});
                        }
                    }

                    // Busy indicator row
                    if eval_busy {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .px(12)
                            .py(6)
                            .gap(8)
                            .items_center()
                            .bg(t.background)
                            .children(|ui| {
                                ui.spinner();
                                ui.text("正在页面上下文中执行…")
                                    .text_size(12.0)
                                    .muted();
                            });
                        ui.row().w_fill().h(1).bg(row_hairline).children(|_| {});
                    }

                    // ── Inline Chrome DevTools `›` Prompt docked below the virtualized stream ──
                    if filtered_len > 0 {
                        ui.row().w_fill().h(1).bg(row_hairline).children(|_| {});
                    }
                    let prompt_lines = app
                        .browser_console
                        .js_input
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count()
                        + 1;
                    let prompt_h =
                        ((prompt_lines.clamp(1, 6) as f32) * 20.0 + 10.0).max(30.0);
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .px(12)
                        .py(4)
                        .gap(8)
                        .items_start()
                        .bg(t.background)
                        .children(|ui| {
                            ui.column().pt(5).children(|ui| {
                                ui.text("›")
                                    .font(FontKind::Mono)
                                    .text_size(13.5)
                                    .text_color(t.accent);
                            });
                            ui.column()
                                .w(Sizing::Grow(1.0))
                                .min_w(0)
                                .children(|ui| {
                                    let prompt_placeholder = if connected {
                                        if stream_avail_w < 520.0 {
                                            "输入 JS（Enter 执行 · Tab 补全）"
                                        } else {
                                            "输入 JavaScript（Enter 执行 · Shift+Enter 换行 · ↑↓ 历史 · Tab 补全）"
                                        }
                                    } else if stream_avail_w < 520.0 {
                                        "先启动浏览器或连接 CDP 以执行 JS…"
                                    } else {
                                        "请先在顶部启动浏览器或连接 CDP，即可像 Chrome DevTools 一样执行 JS…"
                                    };
                                    let resp = ui.key(
                                        "browser_console_inline_input",
                                        |ui| {
                                            ui.textarea(&mut app.browser_console.js_input)
                                                .unframed()
                                                .mono()
                                                .placeholder(prompt_placeholder)
                                                .w_fill()
                                                .h(prompt_h)
                                                .aria_label("Browser Console JS 输入框")
                                                .response()
                                        },
                                    );
                                    editor_focused = resp.focused();
                                    if app.browser_console.move_caret_to_end {
                                        let end = app.browser_console.js_input.len();
                                        ui.select_text(&resp, end..end);
                                        app.browser_console.move_caret_to_end = false;
                                    }
                                    if app.browser_console.focus_js_input {
                                        ui.focus(&resp);
                                        app.browser_console.focus_js_input = false;
                                        editor_focused = true;
                                    }
                                });
                        });

                    // ── Floating DevTools V8 Autocomplete Card right under `›` ──
                    if popup_open && let Some(rs) = completion_replace_start {
                        // 8-row sliding window (no nested scroll container -> zero lag!)
                        let window_cap = 8usize;
                        let win_start = if completion_count <= window_cap {
                            0
                        } else if selected_completion_idx + 1 >= window_cap {
                            (selected_completion_idx + 1 - window_cap)
                                .min(completion_count - window_cap)
                        } else {
                            0
                        };
                        let win_end = (win_start + window_cap).min(completion_count);
                        let popup_w = (stream_avail_w - 44.0).clamp(200.0, 460.0);

                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .pl(28)
                            .pr(14)
                            .pb(8)
                            .bg(t.background)
                            .children(|ui| {
                                ui.column()
                                    .w(popup_w)
                                    .min_w(0)
                                    .bg(t.background)
                                    .border(1.0, crate::views::card_border(is_dark))
                                    .rounded(8)
                                    .shadow(18.0, 4.0, crate::views::card_shadow(is_dark))
                                    .p(6)
                                    .gap(2)
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .h(20)
                                            .overflow_hidden()
                                            .px(6)
                                            .pb(3)
                                            .gap(6)
                                            .items_center()
                                            .justify_between()
                                            .children(|ui| {
                                                let badge = if completions_live {
                                                    "V8 实时补全"
                                                } else if completion_fetching {
                                                    "正在读取 V8 属性…"
                                                } else {
                                                    "DevTools 补全"
                                                };
                                                ui.text(badge)
                                                    .text_size(10.5)
                                                    .text_color(if completions_live {
                                                        t.success
                                                    } else {
                                                        t.muted_foreground
                                                    })
                                                    .truncate();
                                                let hint = if popup_w < 340.0 {
                                                    format!(
                                                        "{}/{} · Tab · Esc",
                                                        selected_completion_idx + 1,
                                                        completion_count
                                                    )
                                                } else {
                                                    format!(
                                                        "{}/{} · ↑↓ 选择 · Tab 补全 · Esc",
                                                        selected_completion_idx + 1,
                                                        completion_count
                                                    )
                                                };
                                                ui.text(hint).text_size(10.0).muted();
                                            });

                                        for (idx, item) in app
                                            .browser_console
                                            .completion_memo_items
                                            .iter()
                                            .enumerate()
                                            .take(win_end)
                                            .skip(win_start)
                                        {
                                            render_completion_row(
                                                ui,
                                                item,
                                                &completion_prefix,
                                                idx == selected_completion_idx,
                                                rs,
                                                completion_replace_end,
                                                &t,
                                                sel_bg,
                                                hover_bg,
                                                fn_color,
                                                obj_color,
                                                &mut action,
                                            );
                                        }
                                    });
                            });
                    }

                    // When stream is empty, fill remaining vertical space with a click-to-focus
                    // blank canvas (just like Chrome DevTools!).
                    if filtered_len == 0 {
                        let blank_hit = ui
                            .canvas(Sizing::FILL, Sizing::Grow(1.0))
                            .paint(|_| {});
                        if blank_hit.clicked() {
                            action = Some(ConsoleAction::FocusPrompt);
                        }
                    }

                    // Thin bottom quick-probe strip (zero gray bar)
                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});
                    ui.flow()
                        .w_fill()
                        .min_w(0)
                        .px(12)
                        .py(5)
                        .gap_x(6)
                        .gap_y(4)
                        .items_center()
                        .bg(t.background)
                        .children(|ui| {
                            for snip in &app.browser_console.snippets {
                                if ui.button(&snip.name).ghost().small().clicked() {
                                    if connected {
                                        action =
                                            Some(ConsoleAction::RunScriptJs(snip.code.clone()));
                                    } else {
                                        action =
                                            Some(ConsoleAction::LoadIntoEditor(snip.code.clone()));
                                    }
                                }
                            }
                            let shortcut_hint = if stream_avail_w < 540.0 {
                                "Enter 执行 · Tab 补全 · ⌘L 清屏"
                            } else {
                                "Enter 执行 · Shift+Enter 换行 · ↑↓ 历史 · Tab 补全 · ⌘L 清屏"
                            };
                            ui.text(shortcut_hint)
                                .text_size(10.5)
                                .muted();
                        });
                }
                BrowserConsoleLayoutMode::Split => {
                    // ── TWO-PANE WORKBENCH: Left Editor (脚本 | 前置签名) | Right (Output | History) ──
                    let avail_w = ui.available_width().max(320.0);
                    let (mut split_w, min_pane, max_first) =
                        responsive_split_bounds(avail_w, app.browser_console.split_ratio);
                    let before_w = split_w;

                    ui.resizable(&mut split_w)
                        .min(min_pane)
                        .max(max_first)
                        .min_rest(min_pane)
                        .first(|ui| {
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    // Left pane header bar (zero gray bar)
                                    ui.flow()
                                        .w_fill()
                                        .min_w(0)
                                        .min_h(34)
                                        .px(12)
                                        .py(5)
                                        .gap_x(8)
                                        .gap_y(4)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| {
                                            let mut cur_ed = editor_tab;
                                            let pre_tab_label = if pre_enabled {
                                                "前置签名 ●"
                                            } else {
                                                "前置签名"
                                            };
                                            if ui
                                                .segmented(&mut cur_ed)
                                                .small()
                                                .aria_label("切换控制台编辑器模式")
                                                .children(|g| {
                                                    g.item(BrowserConsoleEditorTab::Script, "脚本");
                                                    g.item(
                                                        BrowserConsoleEditorTab::PreRequest,
                                                        pre_tab_label,
                                                    );
                                                })
                                            {
                                                action =
                                                    Some(ConsoleAction::SetEditorTab(cur_ed));
                                            }
                                            match editor_tab {
                                                BrowserConsoleEditorTab::Script => {
                                                    let has_sel = selected_script_chars.is_some();
                                                    let run_label = if eval_busy {
                                                        "执行中…"
                                                    } else if has_sel {
                                                        "运行选中"
                                                    } else {
                                                        "运行"
                                                    };
                                                    let run_tip = if has_sel {
                                                        "仅执行选中的代码区域 (⌘/Ctrl+Enter)"
                                                    } else {
                                                        "运行脚本 (⌘/Ctrl+Enter)"
                                                    };
                                                    if ui
                                                        .button(run_label)
                                                        .icon(IconName::Play)
                                                        .primary()
                                                        .small()
                                                        .disabled(
                                                            eval_busy
                                                                || app
                                                                    .browser_console
                                                                    .js_input
                                                                    .trim()
                                                                    .is_empty(),
                                                        )
                                                        .aria_label("执行 JavaScript")
                                                        .tooltip(run_tip)
                                                        .clicked()
                                                    {
                                                        action = Some(if has_sel {
                                                            ConsoleAction::RunSelectedScriptJs
                                                        } else {
                                                            ConsoleAction::RunAllScriptJs
                                                        });
                                                    }
                                                    if has_sel
                                                        && ui
                                                            .button("运行全部")
                                                            .ghost()
                                                            .small()
                                                            .disabled(eval_busy)
                                                            .aria_label("运行全部脚本")
                                                            .clicked()
                                                    {
                                                        action =
                                                            Some(ConsoleAction::RunAllScriptJs);
                                                    }
                                                }
                                                BrowserConsoleEditorTab::PreRequest => {
                                                    let mut en = pre_enabled;
                                                    if ui.checkbox(&mut en, "启用").changed() {
                                                        action = Some(
                                                            ConsoleAction::TogglePreRequestEnabled(
                                                                en,
                                                            ),
                                                        );
                                                    }
                                                    if ui
                                                        .button("保存")
                                                        .outline()
                                                        .small()
                                                        .aria_label("保存到 console.browser")
                                                        .clicked()
                                                    {
                                                        action =
                                                            Some(ConsoleAction::SaveConsoleFile);
                                                    }
                                                }
                                            }
                                        });

                                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

                                    match editor_tab {
                                        BrowserConsoleEditorTab::Script => {
                                            if app.browser_console.move_caret_to_end {
                                                let end = app.browser_console.js_input.len();
                                                app.browser_console.script_editor.cursor = end;
                                                app.browser_console.script_editor.anchor = end;
                                                app.browser_console
                                                    .script_editor
                                                    .pending_scroll_to_caret = true;
                                                app.browser_console.move_caret_to_end = false;
                                            }
                                            if app.browser_console.focus_js_input {
                                                app.browser_console
                                                    .script_editor
                                                    .pending_focus_editor = true;
                                                app.browser_console.focus_js_input = false;
                                            }

                                            ui.column()
                                                .w_fill()
                                                .min_w(0)
                                                .min_h(0)
                                                .h(Sizing::Grow(1.0))
                                                .children(|ui| {
                                                    let has_sel_for_menu =
                                                        selected_script_chars.is_some();
                                                    let has_script_for_menu = !app
                                                        .browser_console
                                                        .js_input
                                                        .trim()
                                                        .is_empty();
                                                    let ed_out = ui.key(
                                                        "browser_console_split_code_editor",
                                                        |ui| {
                                                            show_js_pane_canvas_with_menu(
                                                                &mut app
                                                                    .browser_console
                                                                    .script_editor,
                                                                &mut app.browser_console.js_input,
                                                                "Browser Console JS 代码编辑器",
                                                                false,
                                                                ghost_completion_suffix.as_deref(),
                                                                &[],
                                                                &app.clipboard,
                                                                ui,
                                                                |ui| {
                                                                    if has_sel_for_menu
                                                                        && ui
                                                                            .menu_item("运行选中代码 (⌘/Ctrl+Enter)")
                                                                            .icon(IconName::Play)
                                                                            .disabled(eval_busy)
                                                                            .clicked()
                                                                    {
                                                                        action = Some(
                                                                            ConsoleAction::RunSelectedScriptJs,
                                                                        );
                                                                    }
                                                                    if has_script_for_menu
                                                                        && ui
                                                                            .menu_item("运行全部脚本")
                                                                            .icon(IconName::Play)
                                                                            .disabled(eval_busy)
                                                                            .clicked()
                                                                    {
                                                                        action = Some(
                                                                            ConsoleAction::RunAllScriptJs,
                                                                        );
                                                                    }
                                                                    ui.menu_separator();
                                                                },
                                                            )
                                                        },
                                                    );
                                                    editor_focused = ed_out.focused;
                                                    split_caret_rect = ed_out.caret_screen_rect;
                                                    split_canvas_rect = ed_out.canvas_rect;
                                                    if let Some(ai_act) = ed_out.ai_action {
                                                        action = Some(
                                                            ConsoleAction::EditorAiAction(ai_act),
                                                        );
                                                    }
                                                });

                                            // Left footer: quick snippets & caret/selection status hint
                                            ui.row()
                                                .w_fill()
                                                .h(1)
                                                .bg(divider_color)
                                                .children(|_| {});
                                            ui.flow()
                                                .w_fill()
                                                .min_w(0)
                                                .px(10)
                                                .py(5)
                                                .gap_x(6)
                                                .gap_y(4)
                                                .items_center()
                                                .bg(t.background)
                                                .children(|ui| {
                                                    for snip in &app.browser_console.snippets {
                                                        if ui
                                                            .button(&snip.name)
                                                            .ghost()
                                                            .small()
                                                            .clicked()
                                                        {
                                                            if connected {
                                                                action = Some(
                                                                    ConsoleAction::RunScriptJs(
                                                                        snip.code.clone(),
                                                                    ),
                                                                );
                                                            } else {
                                                                action = Some(
                                                                    ConsoleAction::LoadIntoEditor(
                                                                        snip.code.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                    }
                                                    if let Some(sel_chars) = selected_script_chars {
                                                        ui.text(format_args!(
                                                            "已选 {sel_chars} 字符 · ⌘/Ctrl+Enter 运行选中"
                                                        ))
                                                        .text_size(10.5)
                                                        .text_color(t.accent);
                                                    } else {
                                                        ui.text(
                                                            "⌘/Ctrl+Enter 运行（选中则运行选区）· Tab 补全",
                                                        )
                                                        .text_size(10.5)
                                                        .muted();
                                                    }
                                                });
                                        }
                                        BrowserConsoleEditorTab::PreRequest => {
                                            ui.column()
                                                .w_fill()
                                                .min_w(0)
                                                .min_h(0)
                                                .h(Sizing::Grow(1.0))
                                                .children(|ui| {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .px(12)
                                                        .py(6)
                                                        .children(|ui| {
                                                            ui.text(
                                                                "Repeater / Fuzzer 经浏览器发包前自动执行此脚本；修改 req = { method, url, headers, body } 并 return req。",
                                                            )
                                                            .text_size(11.5)
                                                            .muted();
                                                        });
                                                    ui.row()
                                                        .w_fill()
                                                        .h(1)
                                                        .bg(divider_color)
                                                        .children(|_| {});
                                                    ui.column()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .min_h(0)
                                                        .h(Sizing::Grow(1.0))
                                                        .children(|ui| {
                                                            let pre_out = ui.key(
                                                                "browser_console_pre_code_editor",
                                                                |ui| {
                                                                    show_js_pane_canvas_with_menu(
                                                                        &mut app
                                                                            .browser_console
                                                                            .pre_request_editor,
                                                                        &mut app
                                                                            .browser_console
                                                                            .pre_request_js,
                                                                        "前置签名脚本编辑器",
                                                                        false,
                                                                        None,
                                                                        &[],
                                                                        &app.clipboard,
                                                                        ui,
                                                                        |_| {},
                                                                    )
                                                                },
                                                            );
                                                            if pre_out.edited {
                                                                sync_browser_cfg = true;
                                                            }
                                                            if let Some(ai_act) = pre_out.ai_action
                                                            {
                                                                action = Some(
                                                                    ConsoleAction::EditorAiAction(
                                                                        ai_act,
                                                                    ),
                                                                );
                                                            }
                                                        });
                                                });
                                        }
                                    }
                                });
                        })
                        .second(|ui| {
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    // Right pane header bar (segmented Output | History)
                                    ui.flow()
                                        .w_fill()
                                        .min_w(0)
                                        .min_h(34)
                                        .px(12)
                                        .py(5)
                                        .gap_x(6)
                                        .gap_y(4)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| {
                                            let mut cur_out = output_tab;
                                            let hist_label = if total_entries > 0 {
                                                format!("History ({total_entries})")
                                            } else {
                                                "History".to_owned()
                                            };
                                            if ui
                                                .segmented(&mut cur_out)
                                                .small()
                                                .aria_label("切换右侧输出与历史视图")
                                                .children(|g| {
                                                    g.item(
                                                        BrowserConsoleOutputTab::Output,
                                                        "Output",
                                                    );
                                                    g.item(
                                                        BrowserConsoleOutputTab::History,
                                                        &hist_label,
                                                    );
                                                })
                                            {
                                                action =
                                                    Some(ConsoleAction::SetOutputTab(cur_out));
                                            }
                                            match output_tab {
                                                BrowserConsoleOutputTab::Output => {
                                                    if let Some(idx) = selected_entry_idx
                                                        && let Some(entry) =
                                                            app.browser_console.entries.get(idx)
                                                    {
                                                        if let Some(jt) = &entry.jump_target
                                                            && ui
                                                                .button("跳转来源 ↗")
                                                                .outline()
                                                                .small()
                                                                .aria_label("跳转到当前记录来源")
                                                                .clicked()
                                                        {
                                                            action =
                                                                Some(ConsoleAction::JumpTo(jt.clone()));
                                                        }
                                                        if let Some(load_code) =
                                                            entry.replay_js.as_ref().or(
                                                                (entry.source
                                                                    == BrowserConsoleSource::Manual)
                                                                    .then_some(
                                                                        &entry.code_or_summary,
                                                                    ),
                                                            )
                                                            && ui
                                                                .button("载入编辑器")
                                                                .ghost()
                                                                .small()
                                                                .clicked()
                                                        {
                                                            action = Some(
                                                                ConsoleAction::LoadIntoEditor(
                                                                    load_code.clone(),
                                                                ),
                                                            );
                                                        }
                                                        if entry.source
                                                            == BrowserConsoleSource::Manual
                                                            && ui
                                                                .button("重跑")
                                                                .ghost()
                                                                .small()
                                                                .disabled(!connected || eval_busy)
                                                                .clicked()
                                                        {
                                                            action = Some(
                                                                ConsoleAction::RunScriptJs(
                                                                    entry.code_or_summary.clone(),
                                                                ),
                                                            );
                                                        }
                                                        if ui
                                                            .button("复制")
                                                            .ghost()
                                                            .small()
                                                            .aria_label("复制当前输出结果")
                                                            .clicked()
                                                        {
                                                            let payload = entry
                                                                .detail_text
                                                                .as_ref()
                                                                .unwrap_or(&entry.result_text)
                                                                .clone();
                                                            action =
                                                                Some(ConsoleAction::CopyText(payload));
                                                        }
                                                    }
                                                }
                                                BrowserConsoleOutputTab::History => {
                                                    if ui
                                                        .button("清空")
                                                        .ghost()
                                                        .small()
                                                        .disabled(total_entries == 0)
                                                        .aria_label("清空控制台日志")
                                                        .clicked()
                                                    {
                                                        action = Some(ConsoleAction::ClearEntries);
                                                    }
                                                }
                                            }
                                        });

                                    ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

                                    match output_tab {
                                        BrowserConsoleOutputTab::Output => {
                                            if eval_busy {
                                                ui.row()
                                                    .w_fill()
                                                    .px(12)
                                                    .py(6)
                                                    .gap(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.spinner();
                                                        ui.text("正在浏览器页面上下文中执行…")
                                                            .text_size(12.0)
                                                            .muted();
                                                    });
                                                ui.row()
                                                    .w_fill()
                                                    .h(1)
                                                    .bg(divider_color)
                                                    .children(|_| {});
                                            }

                                            if let Some(idx) = selected_entry_idx
                                                && idx < app.browser_console.entries.len()
                                            {
                                                // Update output caches BEFORE borrowing `entry` so
                                                // every field (logs, dialogs, detail, labels) is
                                                // borrowed with zero per-pass clones.
                                                let entry_id = app.browser_console.entries[idx].id;
                                                let entry_ok = app.browser_console.entries[idx].ok;
                                                let right_w = ui.available_width();
                                                let wrap_cols =
                                                    (((right_w - 44.0).max(120.0) / 7.4).floor()
                                                        as usize)
                                                        .clamp(16, 140);
                                                let json_cache_hit = app
                                                    .browser_console
                                                    .output_json_cache
                                                    .as_ref()
                                                    .is_some_and(|(cid, _)| *cid == entry_id);
                                                if !json_cache_hit {
                                                    let parsed = if entry_ok {
                                                        parse_inspectable_json(
                                                            &app.browser_console.entries[idx]
                                                                .result_text,
                                                        )
                                                    } else {
                                                        None
                                                    };
                                                    app.browser_console.output_json_cache =
                                                        Some((entry_id, parsed));
                                                }
                                                let output_json: Option<Arc<serde_json::Value>> =
                                                    app.browser_console
                                                        .output_json_cache
                                                        .as_ref()
                                                        .and_then(|(_, v)| v.clone());
                                                let use_tree = output_json.is_some()
                                                    && output_view_mode
                                                        == BrowserConsoleOutputViewMode::Tree;

                                                if !use_tree {
                                                    let cache_hit = app
                                                        .browser_console
                                                        .output_wrap_cache
                                                        .as_ref()
                                                        .is_some_and(|(cid, ccols, _)| {
                                                            *cid == entry_id && *ccols == wrap_cols
                                                        });
                                                    if !cache_hit {
                                                        let entry_ref =
                                                            &app.browser_console.entries[idx];
                                                        let combined = match &entry_ref.detail_text
                                                        {
                                                            Some(detail) => format!(
                                                                "{}\n\n{detail}",
                                                                entry_ref.result_text
                                                            ),
                                                            None => entry_ref.result_text.clone(),
                                                        };
                                                        let capped =
                                                            if combined.chars().nth(65_536).is_some()
                                                            {
                                                                let prefix: String = combined
                                                                    .chars()
                                                                    .take(65_536)
                                                                    .collect();
                                                                format!(
                                                                    "{prefix}\n…（内容超过 64 KB，已截断显示，点击右上角「复制」可获取完整文本）"
                                                                )
                                                            } else {
                                                                combined
                                                            };
                                                        let wrapped =
                                                            soft_wrap_long_lines(&capped, wrap_cols);
                                                        app.browser_console.output_wrap_cache =
                                                            Some((entry_id, wrap_cols, wrapped));
                                                    }
                                                }

                                                let entry = &app.browser_console.entries[idx];
                                                let entry_vtype = entry.value_type.as_str();
                                                let entry_source = entry.source;
                                                let entry_source_label =
                                                    entry.source_label.as_str();
                                                let entry_target = entry.target_title.as_str();
                                                let entry_elapsed = entry.elapsed_ms;
                                                let entry_code =
                                                    one_line_preview(&entry.code_or_summary, 96);
                                                let entry_logs = entry.console_logs.as_slice();
                                                let entry_dialogs = entry.dialogs.as_slice();
                                                let detail_extra = entry.detail_text.as_deref();

                                                ui.flow()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .px(12)
                                                    .py(6)
                                                    .gap_x(8)
                                                    .gap_y(4)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.badge(if entry_ok {
                                                            "OK"
                                                        } else {
                                                            "ERR"
                                                        })
                                                        .tone(if entry_ok {
                                                            Tone::Success
                                                        } else {
                                                            Tone::Danger
                                                        });
                                                        ui.badge(entry_source_label)
                                                            .tone(source_tone(entry_source));
                                                        if !entry_target.is_empty() {
                                                            ui.text(truncate_chars(
                                                                entry_target,
                                                                28,
                                                            ))
                                                            .text_size(11.5)
                                                            .muted();
                                                        }
                                                        if entry_elapsed > 0 {
                                                            ui.text(format_args!(
                                                                "{entry_elapsed} ms"
                                                            ))
                                                            .text_size(11.0)
                                                            .muted()
                                                            .tabular_nums(true);
                                                        }
                                                    });
                                                if !entry_code.is_empty() {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .px(12)
                                                        .pb(6)
                                                        .gap(6)
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.text("›")
                                                                .font(FontKind::Mono)
                                                                .text_size(12.0)
                                                                .text_color(t.accent);
                                                            ui.text(&entry_code)
                                                                .font(FontKind::Mono)
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate();
                                                        });
                                                }
                                                ui.row()
                                                    .w_fill()
                                                    .h(1)
                                                    .bg(divider_color)
                                                    .children(|_| {});

                                                if let Some(ref json_val) = output_json {
                                                    ui.flow()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .px(12)
                                                        .py(5)
                                                        .gap_x(6)
                                                        .gap_y(4)
                                                        .items_center()
                                                        .children(|ui| {
                                                            let mut cur_vm = output_view_mode;
                                                            if ui
                                                                .segmented(&mut cur_vm)
                                                                .small()
                                                                .aria_label("切换结果树与原始视图")
                                                                .children(|g| {
                                                                    g.item(
                                                                        BrowserConsoleOutputViewMode::Tree,
                                                                        "树形",
                                                                    );
                                                                    g.item(
                                                                        BrowserConsoleOutputViewMode::Raw,
                                                                        "原始",
                                                                    );
                                                                })
                                                            {
                                                                action = Some(
                                                                    ConsoleAction::SetOutputViewMode(
                                                                        cur_vm,
                                                                    ),
                                                                );
                                                            }
                                                            if output_view_mode
                                                                == BrowserConsoleOutputViewMode::Tree
                                                            {
                                                                if ui
                                                                    .button("展开")
                                                                    .ghost()
                                                                    .small()
                                                                    .aria_label("展开全部结果节点")
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        ConsoleAction::ExpandAllJson(
                                                                            entry_id,
                                                                            Arc::clone(json_val),
                                                                        ),
                                                                    );
                                                                }
                                                                if ui
                                                                    .button("折叠")
                                                                    .ghost()
                                                                    .small()
                                                                    .aria_label("折叠全部结果节点")
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        ConsoleAction::CollapseAllJson(
                                                                            entry_id,
                                                                        ),
                                                                    );
                                                                }
                                                            }
                                                        });
                                                    ui.row()
                                                        .w_fill()
                                                        .h(1)
                                                        .bg(divider_color)
                                                        .children(|_| {});
                                                }

                                                let json_pal = devtools_json_palette(&t);
                                                if use_tree
                                                    && let Some(ref json_val) = output_json
                                                {
                                                    let (flat_rows, reached_cap) =
                                                        get_or_flatten_devtools_json(
                                                            ui,
                                                            true,
                                                            entry_id,
                                                            json_val,
                                                            true,
                                                            &app.browser_console
                                                                .expanded_json_paths,
                                                            expanded_json_sig,
                                                        );
                                                    let has_extras = detail_extra.is_some()
                                                        || !entry_logs.is_empty()
                                                        || !entry_dialogs.is_empty();
                                                    ui.column()
                                                        .fill()
                                                        .min_w(0)
                                                        .min_h(0)
                                                        .p(12)
                                                        .gap(8)
                                                        .children(|ui| {
                                                            ui.column()
                                                                .w_fill()
                                                                .h(Sizing::Grow(1.0))
                                                                .min_w(0)
                                                                .min_h(120.0)
                                                                .children(|ui| {
                                                                    ui.list(flat_rows.len())
                                                                        .row_height(22.0)
                                                                        .fill()
                                                                        .scrollbar_gutter()
                                                                        .show(|ui, ridx| {
                                                                            render_flat_devtools_json_row(
                                                                                ui,
                                                                                entry_id,
                                                                                &flat_rows[ridx],
                                                                                json_val,
                                                                                json_pal,
                                                                                &mut action,
                                                                            );
                                                                        });
                                                                });
                                                            if reached_cap {
                                                                ui.text("… 已达单次展示节点上限，可折叠部分分支或切换「原始」查看全部")
                                                                    .text_size(11.0)
                                                                    .muted();
                                                            }
                                                            if has_extras {
                                                                ui.scroll()
                                                                    .w_fill()
                                                                    .max_h(160.0)
                                                                    .scrollbar_gutter()
                                                                    .children(|ui| {
                                                                        ui.column()
                                                                            .w_fill()
                                                                            .min_w(0)
                                                                            .gap(8)
                                                                            .children(|ui| {
                                                                                if let Some(det) =
                                                                                    detail_extra
                                                                                {
                                                                                    ui.row()
                                                                                        .w_fill()
                                                                                        .h(1)
                                                                                        .bg(divider_color)
                                                                                        .children(
                                                                                            |_| {},
                                                                                        );
                                                                                    ui.text(det)
                                                                                        .font(FontKind::Mono)
                                                                                        .text_size(11.5)
                                                                                        .muted();
                                                                                }
                                                                                if !entry_logs
                                                                                    .is_empty()
                                                                                {
                                                                                    ui.row()
                                                                                        .w_fill()
                                                                                        .h(1)
                                                                                        .bg(divider_color)
                                                                                        .children(
                                                                                            |_| {},
                                                                                        );
                                                                                    ui.text("Console 日志")
                                                                                        .text_size(11.0)
                                                                                        .muted();
                                                                                    for log in
                                                                                        entry_logs
                                                                                    {
                                                                                        ui.text(
                                                                                            log.as_str(),
                                                                                        )
                                                                                        .font(FontKind::Mono)
                                                                                        .text_size(11.5)
                                                                                        .muted();
                                                                                    }
                                                                                }
                                                                                if !entry_dialogs
                                                                                    .is_empty()
                                                                                {
                                                                                    ui.row()
                                                                                        .w_fill()
                                                                                        .h(1)
                                                                                        .bg(divider_color)
                                                                                        .children(
                                                                                            |_| {},
                                                                                        );
                                                                                    ui.text("捕获弹窗 (Dialog)")
                                                                                        .text_size(11.0)
                                                                                        .text_color(t.warning);
                                                                                    for dlg in
                                                                                        entry_dialogs
                                                                                    {
                                                                                        ui.text(
                                                                                            dlg.as_str(),
                                                                                        )
                                                                                        .font(FontKind::Mono)
                                                                                        .text_size(11.5)
                                                                                        .text_color(t.warning);
                                                                                    }
                                                                                }
                                                                            });
                                                                    });
                                                            }
                                                        });
                                                } else {
                                                    let wrapped_res = app
                                                        .browser_console
                                                        .output_wrap_cache
                                                        .as_ref()
                                                        .map(|(_, _, s)| s.as_str())
                                                        .unwrap_or("");
                                                    let is_empty_str = entry_ok
                                                        && entry_vtype == "string"
                                                        && wrapped_res.is_empty();
                                                    let display_out = if is_empty_str {
                                                        "\"\""
                                                    } else {
                                                        wrapped_res
                                                    };
                                                    let val_col = if is_empty_str {
                                                        t.muted_foreground
                                                    } else {
                                                        result_value_color(
                                                            &t,
                                                            entry_vtype,
                                                            entry_ok,
                                                        )
                                                    };

                                                    ui.scroll()
                                                        .fill()
                                                        .min_w(0)
                                                        .scrollbar_gutter()
                                                        .children(|ui| {
                                                            ui.column()
                                                                .w_fill()
                                                                .min_w(0)
                                                                .p(12)
                                                                .gap(8)
                                                                .children(|ui| {
                                                                    ui.text(display_out)
                                                                        .font(FontKind::Mono)
                                                                        .text_size(12.5)
                                                                        .text_color(val_col);

                                                                    if !entry_logs.is_empty() {
                                                                        ui.row()
                                                                            .w_fill()
                                                                            .h(1)
                                                                            .bg(divider_color)
                                                                            .children(|_| {});
                                                                        ui.text("Console 日志")
                                                                            .text_size(11.0)
                                                                            .muted();
                                                                        for log in entry_logs {
                                                                            ui.text(log.as_str())
                                                                                .font(
                                                                                    FontKind::Mono,
                                                                                )
                                                                                .text_size(11.5)
                                                                                .muted();
                                                                        }
                                                                    }
                                                                    if !entry_dialogs.is_empty() {
                                                                        ui.row()
                                                                            .w_fill()
                                                                            .h(1)
                                                                            .bg(divider_color)
                                                                            .children(|_| {});
                                                                        ui.text("捕获弹窗 (Dialog)")
                                                                            .text_size(11.0)
                                                                            .text_color(t.warning);
                                                                        for dlg in entry_dialogs {
                                                                            ui.text(dlg.as_str())
                                                                                .font(
                                                                                    FontKind::Mono,
                                                                                )
                                                                                .text_size(11.5)
                                                                                .text_color(
                                                                                    t.warning,
                                                                                );
                                                                        }
                                                                    }
                                                                });
                                                        });
                                                }
                                            } else {
                                                ui.column().fill().center().children(|ui| {
                                                    show_quiet_empty(
                                                        ui,
                                                        IconName::Terminal,
                                                        "在左侧编写 JavaScript，按 ⌘/Ctrl+Enter 或点击「运行」查看输出",
                                                    );
                                                });
                                            }
                                        }
                                        BrowserConsoleOutputTab::History => {
                                            if show_source_filter {
                                                ui.flow()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .px(12)
                                                    .py(5)
                                                    .gap_x(4)
                                                    .gap_y(4)
                                                    .items_center()
                                                    .children(|ui| {
                                                        let all_btn = if source_filter.is_none() {
                                                            ui.button("全部").outline().small()
                                                        } else {
                                                            ui.button("全部").ghost().small()
                                                        };
                                                        if all_btn.clicked() {
                                                            action =
                                                                Some(ConsoleAction::SetFilter(None));
                                                        }
                                                        for src in distinct_sources {
                                                            let active =
                                                                source_filter == Some(*src);
                                                            let btn = if active {
                                                                ui.button(src.label())
                                                                    .outline()
                                                                    .small()
                                                            } else {
                                                                ui.button(src.label())
                                                                    .ghost()
                                                                    .small()
                                                            };
                                                            if btn.clicked() {
                                                                action = Some(
                                                                    ConsoleAction::SetFilter(Some(
                                                                        *src,
                                                                    )),
                                                                );
                                                            }
                                                        }
                                                    });
                                                ui.row()
                                                    .w_fill()
                                                    .h(1)
                                                    .bg(divider_color)
                                                    .children(|_| {});
                                            }

                                            let filtered_indices: Arc<Vec<usize>> = ui.local_mut(
                                                "bc_split_hist_indices",
                                                || {
                                                    (
                                                        u64::MAX,
                                                        Option::<BrowserConsoleSource>::None,
                                                        Arc::new(Vec::new()),
                                                    )
                                                },
                                                |cache| {
                                                    if cache.0 != app.browser_console.entries_rev
                                                        || cache.1 != source_filter
                                                    {
                                                        let indices: Vec<usize> = app
                                                            .browser_console
                                                            .entries
                                                            .iter()
                                                            .enumerate()
                                                            .rev()
                                                            .filter(|(_, e)| {
                                                                source_filter
                                                                    .is_none_or(|f| e.source == f)
                                                            })
                                                            .map(|(i, _)| i)
                                                            .collect();
                                                        cache.0 = app.browser_console.entries_rev;
                                                        cache.1 = source_filter;
                                                        cache.2 = Arc::new(indices);
                                                    }
                                                    Arc::clone(&cache.2)
                                                },
                                            );

                                            if filtered_indices.is_empty() {
                                                ui.column().fill().center().children(|ui| {
                                                    show_quiet_empty(
                                                        ui,
                                                        IconName::History,
                                                        "暂无执行历史记录",
                                                    );
                                                });
                                            } else {
                                                let cur_sel_id = selected_entry_idx
                                                    .and_then(|i| {
                                                        app.browser_console.entries.get(i)
                                                    })
                                                    .map(|e| e.id);
                                                ui.list(filtered_indices.len())
                                                    .row_height(54.0)
                                                    .fill()
                                                    .show(|ui, row_idx| {
                                                        let entry_idx = filtered_indices[row_idx];
                                                        let entry =
                                                            &app.browser_console.entries[entry_idx];
                                                        let is_sel = cur_sel_id == Some(entry.id);
                                                        let (code_preview, res_preview): (
                                                            Arc<str>,
                                                            Arc<str>,
                                                        ) = ui.local_mut(
                                                            "bc_hist_preview_cache",
                                                            HashMap::<u64, (Arc<str>, Arc<str>)>::new,
                                                            |cache| {
                                                                if let Some((cp, rp)) =
                                                                    cache.get(&entry.id)
                                                                {
                                                                    return (
                                                                        Arc::clone(cp),
                                                                        Arc::clone(rp),
                                                                    );
                                                                }
                                                                if cache.len() >= 512 {
                                                                    cache.clear();
                                                                }
                                                                let cp: Arc<str> = Arc::from(
                                                                    one_line_preview(
                                                                        &entry.code_or_summary,
                                                                        72,
                                                                    ),
                                                                );
                                                                let rp: Arc<str> = Arc::from(
                                                                    one_line_preview(
                                                                        &entry.result_text,
                                                                        84,
                                                                    ),
                                                                );
                                                                cache.insert(
                                                                    entry.id,
                                                                    (
                                                                        Arc::clone(&cp),
                                                                        Arc::clone(&rp),
                                                                    ),
                                                                );
                                                                (cp, rp)
                                                            },
                                                        );
                                                        let val_col = result_value_color(
                                                            &t,
                                                            &entry.value_type,
                                                            entry.ok,
                                                        );

                                                        ui.key(("bc_hist", entry.id), |ui| {
                                                            ui.column().fill().children(|ui| {
                                                                ui.stack()
                                                                    .w_fill()
                                                                    .h(53)
                                                                    .bg(if is_sel {
                                                                        sel_bg
                                                                    } else {
                                                                        t.background
                                                                    })
                                                                    .hover(|s| {
                                                                        s.bg(if is_sel {
                                                                            sel_bg
                                                                        } else {
                                                                            hover_bg
                                                                        })
                                                                    })
                                                                    .children(|ui| {
                                                                        ui.column()
                                                                            .fill()
                                                                            .px(12)
                                                                            .py(6)
                                                                            .gap(3)
                                                                            .children(|ui| {
                                                                                ui.row()
                                                                                    .w_fill()
                                                                                    .min_w(0)
                                                                                    .gap(6)
                                                                                    .items_center()
                                                                                    .children(|ui| {
                                                                                        ui.badge(
                                                                                            &entry.source_label,
                                                                                        )
                                                                                        .tone(source_tone(
                                                                                            entry.source,
                                                                                        ));
                                                                                        ui.text(code_preview.as_ref())
                                                                                            .font(FontKind::Mono)
                                                                                            .text_size(11.5)
                                                                                            .truncate();
                                                                                        ui.spacer();
                                                                                        if entry.elapsed_ms > 0 {
                                                                                            ui.text(format_args!(
                                                                                                "{}ms",
                                                                                                entry.elapsed_ms
                                                                                            ))
                                                                                            .text_size(10.5)
                                                                                            .muted()
                                                                                            .tabular_nums(true);
                                                                                        }
                                                                                    });
                                                                                ui.row()
                                                                                    .w_fill()
                                                                                    .min_w(0)
                                                                                    .gap(6)
                                                                                    .items_center()
                                                                                    .children(|ui| {
                                                                                        ui.text("‹")
                                                                                            .font(FontKind::Mono)
                                                                                            .text_size(11.5)
                                                                                            .muted();
                                                                                        ui.text(&res_preview)
                                                                                            .font(FontKind::Mono)
                                                                                            .text_size(11.5)
                                                                                            .text_color(val_col)
                                                                                            .truncate();
                                                                                    });
                                                                            });
                                                                        let hit = ui
                                                                            .canvas(
                                                                                Sizing::FILL,
                                                                                Sizing::FILL,
                                                                            )
                                                                            .aria_role(Role::Button)
                                                                            .aria_label(format_args!(
                                                                                "查看历史记录 #{}",
                                                                                entry.id
                                                                            ))
                                                                            .paint(|_| {});
                                                                        if hit.clicked() {
                                                                            action = Some(
                                                                                ConsoleAction::SelectEntry(
                                                                                    entry.id,
                                                                                    true,
                                                                                ),
                                                                            );
                                                                        }
                                                                    });
                                                                ui.row()
                                                                    .w_fill()
                                                                    .h(1)
                                                                    .bg(divider_color)
                                                                    .children(|_| {});
                                                            });
                                                        });
                                                    });
                                            }
                                        }
                                    }
                                });
                        });

                    if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
                        app.browser_console.split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
                    }
                }
            }
        });

    // VS Code / Winc floating caret-anchored V8 autocomplete overlay for Split mode!
    // Gated on editor focus while preserving in-flight pointer interactions inside the overlay
    // so clicking a candidate row commits cleanly before focus returns to the editor.
    let pointer_in_overlay = ui.pointer().is_some_and(|(px, py)| {
        prev_overlay_rect
            .is_some_and(|r| px >= r.x && px <= r.x + r.w && py >= r.y && py <= r.y + r.h)
    });
    let show_split_overlay = editor_focused
        || overlay_interacting
        || (editor_was_focused && pointer_in_overlay);
    if layout_mode == BrowserConsoleLayoutMode::Split
        && editor_tab == BrowserConsoleEditorTab::Script
        && popup_open
        && show_split_overlay
        && let Some(rs) = completion_replace_start
        && let Some(caret_rect) = split_caret_rect
    {
        let (win_w, win_h) = ui.window_size();
        let eff_w = if win_w > 100.0 { win_w } else { 1280.0 };
        let eff_h = if win_h > 100.0 { win_h } else { 800.0 };
        let popup_w = 320.0_f32.min((eff_w - 24.0).max(220.0));
        let visible_rows = completion_count.min(8);
        let list_h = (visible_rows as f32) * 24.0;
        let popup_h = list_h + 34.0;
        let char_w = app.browser_console.script_editor.last_metrics.0.max(7.2);
        let prefix_offset = (completion_prefix.chars().count() as f32) * char_w;
        let min_x = if split_canvas_rect.w > 1.0 {
            split_canvas_rect.x + 8.0
        } else {
            8.0
        };
        let popup_x = (caret_rect.x - prefix_offset - 8.0)
            .clamp(min_x, (eff_w - popup_w - 8.0).max(min_x));
        let below_y = caret_rect.y + caret_rect.h + 4.0;
        let popup_y = if below_y + popup_h <= eff_h - 12.0 {
            below_y
        } else {
            (caret_rect.y - popup_h - 4.0).max(8.0)
        };
        let overlay_rect = cpui::Rect::new(popup_x, popup_y, popup_w, popup_h);
        next_overlay_rect = Some(overlay_rect);
        let pointer_now_in_overlay = ui.pointer().is_some_and(|(px, py)| {
            px >= overlay_rect.x
                && px <= overlay_rect.x + overlay_rect.w
                && py >= overlay_rect.y
                && py <= overlay_rect.y + overlay_rect.h
        });
        if ui.input().down && (pointer_now_in_overlay || overlay_interacting) {
            next_overlay_interacting = true;
        }

        ui.overlay(cpui::Place::At(popup_x, popup_y))
            .w(popup_w)
            .bg(t.background)
            .border(1.0, crate::views::card_border(is_dark))
            .rounded(8)
            .shadow(18.0, 4.0, crate::views::card_shadow(is_dark))
            .p(4)
            .gap(2)
            .children(|ui| {
                let list_resp = ui
                    .list(completion_count)
                    .row_height(24.0)
                    .w(Sizing::FILL)
                    .h(list_h)
                    .show(|ui, idx| {
                        let item = &app.browser_console.completion_memo_items[idx];
                        render_completion_row(
                            ui,
                            item,
                            &completion_prefix,
                            idx == selected_completion_idx,
                            rs,
                            completion_replace_end,
                            &t,
                            sel_bg,
                            hover_bg,
                            fn_color,
                            obj_color,
                            &mut action,
                        );
                    });
                if nav_moved {
                    ui.scroll_to_row(&list_resp, selected_completion_idx);
                }
                ui.row().w_fill().h(1).bg(row_hairline).children(|_| {});
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h(20)
                    .px(6)
                    .gap(6)
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        let badge = if completions_live {
                            "V8 实时补全"
                        } else if completion_fetching {
                            "读取 V8 属性…"
                        } else {
                            "DevTools 补全"
                        };
                        ui.text(badge)
                            .text_size(10.0)
                            .text_color(if completions_live {
                                t.success
                            } else {
                                t.muted_foreground
                            })
                            .truncate();
                        ui.text(format_args!(
                            "{}/{} · Tab 补全 · Esc",
                            selected_completion_idx + 1,
                            completion_count
                        ))
                        .text_size(10.0)
                        .muted();
                    });
            });
    }

    // Write back editor focus & overlay interaction state at the EXACT same top scope as reads.
    ui.local_mut("bc_editor_focused", || false, |slot| *slot = editor_focused);
    ui.local_mut(
        "bc_split_overlay_interacting",
        || false,
        |slot| *slot = next_overlay_interacting,
    );
    ui.local_mut(
        "bc_split_overlay_rect",
        || Option::<cpui::Rect>::None,
        |slot| *slot = next_overlay_rect,
    );

    if sync_browser_cfg {
        app.sync_plugin_browser_config();
    }

    if let Some(receiver) = dispatch_completion_receiver {
        app.browser_console_request_completions(receiver);
    }

    if let Some(act) = action {
        match act {
            ConsoleAction::LaunchGuiBrowser(bid) => {
                if let Err(err) = app.launch_gui_browser_with_proxy(bid.as_deref(), None, true) {
                    app.browser_console.last_error = Some(err);
                }
            }
            ConsoleAction::StartMoli => {
                app.browser_console_start_moli();
            }
            ConsoleAction::RescanBrowsers => {
                app.refresh_detected_browsers();
            }
            ConsoleAction::OpenBrowserSettings => {
                app.open_settings_tab(SettingsSection::Browser);
            }
            ConsoleAction::ConnectManualCdp => {
                let url = app.browser_console.cdp_url_input.clone();
                app.browser_console_connect_cdp(url, "手动 CDP".to_owned(), false);
            }
            ConsoleAction::Disconnect => {
                app.browser_console_disconnect();
            }
            ConsoleAction::RefreshTargets => {
                app.browser_console_refresh_targets();
            }
            ConsoleAction::SelectTarget(id) => {
                app.browser_console_select_target(id);
            }
            ConsoleAction::NewTab => {
                app.browser_console_new_tab(None);
            }
            ConsoleAction::Navigate => {
                let url = app.browser_console.nav_url_input.clone();
                app.browser_console_navigate(url);
            }
            ConsoleAction::RunConsoleJs(code) => {
                let trimmed = code.trim();
                let can_execute = matches!(trimmed, "clear()" | "clear();")
                    || app.browser_console_active_ws_and_title().is_some();
                if can_execute {
                    app.browser_console.js_input.clear();
                    app.browser_console.js_history_idx = None;
                    app.browser_console.completion_dismissed_for = None;
                    app.browser_console.completion_navigated = false;
                }
                app.browser_console.focus_js_input = true;
                app.browser_console.auto_scroll_bottom = true;
                app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
            }
            ConsoleAction::RunScriptJs(code) => {
                app.browser_console.output_tab = BrowserConsoleOutputTab::Output;
                app.browser_console.focus_js_input = true;
                app.browser_console.auto_scroll_bottom = true;
                app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
            }
            ConsoleAction::RunAllScriptJs => {
                let code = app.browser_console.js_input.clone();
                if !code.trim().is_empty() {
                    app.browser_console.output_tab = BrowserConsoleOutputTab::Output;
                    app.browser_console.focus_js_input = true;
                    app.browser_console.auto_scroll_bottom = true;
                    app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
                }
            }
            ConsoleAction::RunSelectedScriptJs => {
                let code = app
                    .browser_console
                    .selected_script_code()
                    .unwrap_or_else(|| app.browser_console.js_input.clone());
                if !code.trim().is_empty() {
                    app.browser_console.output_tab = BrowserConsoleOutputTab::Output;
                    app.browser_console.focus_js_input = true;
                    app.browser_console.auto_scroll_bottom = true;
                    app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
                }
            }
            ConsoleAction::LoadIntoEditor(code) => {
                app.browser_console.editor_tab = BrowserConsoleEditorTab::Script;
                app.browser_console.js_input = code;
                app.browser_console.js_history_idx = None;
                app.browser_console.focus_js_input = true;
                app.browser_console.move_caret_to_end = true;
            }
            ConsoleAction::FocusPrompt => {
                app.browser_console.focus_js_input = true;
            }
            ConsoleAction::RecallHistory(delta) => {
                let len = app.browser_console.js_history.len();
                if len > 0 {
                    match (app.browser_console.js_history_idx, delta) {
                        (None, d) if d < 0 => {
                            app.browser_console.js_draft_backup =
                                app.browser_console.js_input.clone();
                            let idx = len - 1;
                            app.browser_console.js_history_idx = Some(idx);
                            app.browser_console.js_input =
                                app.browser_console.js_history[idx].clone();
                        }
                        (Some(cur), d) if d < 0 => {
                            let next = cur.saturating_sub(1);
                            app.browser_console.js_history_idx = Some(next);
                            app.browser_console.js_input =
                                app.browser_console.js_history[next].clone();
                        }
                        (Some(cur), d) if d > 0 => {
                            if cur + 1 < len {
                                let next = cur + 1;
                                app.browser_console.js_history_idx = Some(next);
                                app.browser_console.js_input =
                                    app.browser_console.js_history[next].clone();
                            } else {
                                app.browser_console.js_history_idx = None;
                                app.browser_console.js_input =
                                    std::mem::take(&mut app.browser_console.js_draft_backup);
                            }
                        }
                        _ => {}
                    }
                    app.browser_console.completion_dismissed_for =
                        Some(app.browser_console.js_input.clone());
                    app.browser_console.focus_js_input = true;
                    app.browser_console.move_caret_to_end = true;
                }
            }
            ConsoleAction::AcceptCompletion {
                replace_start,
                replace_end,
                label,
            } => {
                let len = app.browser_console.js_input.len();
                let mut start = replace_start.min(len);
                while start > 0 && !app.browser_console.js_input.is_char_boundary(start) {
                    start -= 1;
                }
                let mut end = replace_end.clamp(start, len);
                while end < len && !app.browser_console.js_input.is_char_boundary(end) {
                    end += 1;
                }
                app.browser_console
                    .js_input
                    .replace_range(start..end, &label);
                let next_caret = start + label.len();
                app.browser_console.script_editor.cursor = next_caret;
                app.browser_console.script_editor.anchor = next_caret;
                app.browser_console.script_editor.pending_scroll_to_caret = true;
                app.browser_console.script_editor.bump_content_rev();
                app.browser_console.completion_selected_idx = 0;
                app.browser_console.completion_navigated = false;
                app.browser_console.completion_dismissed_for = None;
                app.browser_console.completion_memo_key = None;
                app.browser_console.focus_js_input = true;
                if app.browser_console.layout_mode == BrowserConsoleLayoutMode::Console {
                    app.browser_console.move_caret_to_end = true;
                }
            }
            ConsoleAction::MoveCompletion(delta) => {
                let count = app.browser_console.completion_memo_items.len();
                if count > 0 {
                    let cur = app.browser_console.completion_selected_idx as isize;
                    let next = (cur + delta).rem_euclid(count as isize) as usize;
                    app.browser_console.completion_selected_idx = next;
                    app.browser_console.completion_navigated = true;
                    app.browser_console.focus_js_input = true;
                }
            }
            ConsoleAction::DismissCompletion => {
                app.browser_console.completion_dismissed_for =
                    Some(app.browser_console.js_input.clone());
                app.browser_console.completion_navigated = false;
                app.browser_console.focus_js_input = true;
            }
            ConsoleAction::SetLayoutMode(mode) => {
                app.browser_console.layout_mode = mode;
                if mode == BrowserConsoleLayoutMode::Console {
                    app.browser_console.auto_scroll_bottom = true;
                    app.browser_console.focus_js_input = true;
                } else {
                    let end = app.browser_console.js_input.len();
                    app.browser_console.script_editor.cursor =
                        app.browser_console.script_editor.cursor.min(end);
                    app.browser_console.script_editor.anchor =
                        app.browser_console.script_editor.anchor.min(end);
                    app.browser_console.focus_js_input = true;
                }
            }
            ConsoleAction::OpenPreRequestEditor => {
                app.browser_console.layout_mode = BrowserConsoleLayoutMode::Split;
                app.browser_console.editor_tab = BrowserConsoleEditorTab::PreRequest;
                app.browser_console.pre_request_expanded = true;
            }
            ConsoleAction::SetEditorTab(tab) => {
                app.browser_console.editor_tab = tab;
                app.browser_console.pre_request_expanded =
                    tab == BrowserConsoleEditorTab::PreRequest;
            }
            ConsoleAction::SetOutputTab(tab) => {
                app.browser_console.output_tab = tab;
            }
            ConsoleAction::SetOutputViewMode(vm) => {
                app.browser_console.output_view_mode = vm;
            }
            ConsoleAction::ToggleJsonPath(key) => {
                if !app.browser_console.expanded_json_paths.remove(&key) {
                    app.browser_console.expanded_json_paths.insert(key);
                }
            }
            ConsoleAction::ExpandAllJson(entry_id, val) => {
                let collapsed_root = format!("{entry_id}:$:collapsed");
                app.browser_console
                    .expanded_json_paths
                    .remove(&collapsed_root);
                let mut added = HashSet::new();
                collect_expandable_json_paths(entry_id, &val, "$", 0, 4, 160, &mut added);
                app.browser_console.expanded_json_paths.extend(added);
            }
            ConsoleAction::CollapseAllJson(entry_id) => {
                let prefix = format!("{entry_id}:");
                app.browser_console
                    .expanded_json_paths
                    .retain(|k| !k.starts_with(&prefix));
                app.browser_console
                    .expanded_json_paths
                    .insert(format!("{entry_id}:$:collapsed"));
            }
            ConsoleAction::SelectEntry(id, switch_to_output) => {
                app.browser_console.selected_entry_id = Some(id);
                if switch_to_output {
                    app.browser_console.output_tab = BrowserConsoleOutputTab::Output;
                }
            }
            ConsoleAction::ToggleExpandEntry(id) => {
                if !app.browser_console.expanded_entries.remove(&id) {
                    app.browser_console.expanded_entries.insert(id);
                }
            }
            ConsoleAction::SetFilter(f) => {
                app.browser_console.source_filter = f;
            }
            ConsoleAction::ClearFilterText => {
                app.browser_console.stream_filter_text.clear();
            }
            ConsoleAction::TogglePreRequestEnabled(en) => {
                app.browser_console.pre_request_enabled = en;
                app.save_browser_console_file();
            }
            ConsoleAction::ToggleTunnel => {
                app.browser_console_toggle_tunnel();
            }
            ConsoleAction::StartOrRestartTunnel => {
                app.browser_console_start_tunnel();
            }
            ConsoleAction::SetTunnelTransport(tr) => {
                app.browser_console_set_tunnel_transport(tr);
            }
            ConsoleAction::SetTunnelHeaderTrigger(en) => {
                app.browser_console_set_tunnel_header_trigger(en);
            }
            ConsoleAction::SetTunnelUsePreRequest(en) => {
                app.browser_console_set_tunnel_use_pre_request(en);
            }
            ConsoleAction::SaveConsoleFile => {
                app.save_browser_console_file();
                app.set_status_message("已保存 console.browser 配置");
            }
            ConsoleAction::ClearEntries => {
                app.browser_console.clear_entries();
            }
            ConsoleAction::DismissError => {
                app.browser_console.last_error = None;
            }
            ConsoleAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.set_status_message("已复制结果到剪贴板");
            }
            ConsoleAction::JumpTo(target) => {
                app.browser_console_jump_to(&target);
            }
            ConsoleAction::EditorAiAction(ai_act) => {
                let (sel, auto_send, prompt) = match ai_act {
                    AiContextAction::Attach { selection, .. } => (selection, false, String::new()),
                    AiContextAction::AnalyzeSecurity { selection, .. } => (
                        selection,
                        true,
                        "请审查这段 Browser Console JavaScript 代码，指出潜在 bug、安全风险与优化建议。"
                            .to_owned(),
                    ),
                    AiContextAction::Explain { selection, .. } => (
                        selection,
                        true,
                        "请简明解释这段 Browser Console JavaScript 代码的逻辑与作用。".to_owned(),
                    ),
                    AiContextAction::GeneratePoc { selection } => (
                        selection,
                        true,
                        "请基于这段 Browser Console JavaScript 代码生成可直接复现的脚本。".to_owned(),
                    ),
                };
                let fallback_src = if app.browser_console.layout_mode
                    == BrowserConsoleLayoutMode::Split
                    && app.browser_console.editor_tab == BrowserConsoleEditorTab::PreRequest
                {
                    &app.browser_console.pre_request_js
                } else {
                    &app.browser_console.js_input
                };
                let snippet = sel
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| fallback_src.clone());
                if !snippet.trim().is_empty() {
                    app.ai_panel_visible = true;
                    app.ai.focus_input_requested = true;
                    let attached = Some(crate::state::AiAttachedContext {
                        label: "console.browser".to_owned(),
                        payload: format!("```javascript\n{snippet}\n```"),
                    });
                    if auto_send && !app.ai.sending {
                        app.send_ai_prompt(prompt, attached);
                    } else {
                        app.ai.attached_context = attached;
                        app.set_status_message("已将代码附加到 AI 助手");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_js_completion_context_handles_globals_chains_calls_and_strings() {
        let g = parse_js_completion_context("const ck = doc").expect("global");
        assert_eq!(g.receiver, "");
        assert_eq!(g.prefix, "doc");
        assert_eq!(g.replace_start, 11);
        assert!(!g.is_member);

        let m1 = parse_js_completion_context("document.").expect("member empty prefix");
        assert_eq!(m1.receiver, "document");
        assert_eq!(m1.prefix, "");
        assert_eq!(m1.replace_start, 9);
        assert!(m1.is_member);

        let m2 = parse_js_completion_context("document.body.classList.to").expect("nested chain");
        assert_eq!(m2.receiver, "document.body.classList");
        assert_eq!(m2.prefix, "to");
        assert_eq!(m2.replace_start, 24);
        assert!(m2.is_member);

        let call = parse_js_completion_context("document.querySelector('form').ac")
            .expect("balanced call receiver");
        assert_eq!(call.receiver, "document.querySelector('form')");
        assert_eq!(call.prefix, "ac");
        assert_eq!(call.replace_start, 31);
        assert!(call.is_member);

        let opt = parse_js_completion_context("window?.loc").expect("optional chaining");
        assert_eq!(opt.receiver, "window");
        assert_eq!(opt.prefix, "loc");
        assert!(opt.is_member);

        assert!(parse_js_completion_context("const s = 'doc").is_none());
        assert!(parse_js_completion_context("// doc").is_none());
        assert!(parse_js_completion_context("3.14").is_none());
        assert!(parse_js_completion_context("...arr").is_none());
    }

    #[test]
    fn flatten_devtools_json_respects_expand_collapse_and_resolves_paths() {
        let val = serde_json::json!({
            "status": 200,
            "items": ["alpha", "beta"]
        });
        let mut expanded = HashSet::new();
        let mut rows = Vec::new();
        let mut nav = Vec::new();
        let mut count = 0;
        flatten_devtools_json_node(
            7,
            None,
            &val,
            "$".to_owned(),
            0,
            true,
            &expanded,
            &mut nav,
            &mut count,
            &mut rows,
        );
        // Root expanded by default: $, $.items (collapsed), $.status
        assert_eq!(rows.len(), 3);

        expanded.insert("7:$.items".to_owned());
        rows.clear();
        nav.clear();
        count = 0;
        flatten_devtools_json_node(
            7,
            None,
            &val,
            "$".to_owned(),
            0,
            true,
            &expanded,
            &mut nav,
            &mut count,
            &mut rows,
        );
        // Root + items + [0] + [1] + length + status = 6 rows
        assert_eq!(rows.len(), 6);
        let beta_row = rows
            .iter()
            .find(|r| r.path == "$.items[1]")
            .expect("second array item row");
        match &beta_row.kind {
            FlatJsonRowKind::Scalar { nav_steps, .. } => {
                assert_eq!(
                    resolve_json_at(&val, nav_steps),
                    Some(&serde_json::Value::String("beta".to_owned()))
                );
            }
            _ => panic!("expected scalar row"),
        }
    }
}
