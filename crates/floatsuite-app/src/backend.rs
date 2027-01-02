//! Non-blocking bridge owning the Tokio runtime, proxy handle, CA authority,
//! `HistoryStore`, and background dispatchers for History, Repeater, and Terminal.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use cpui::Waker;
use crossbeam_channel::{Receiver, Sender, unbounded};
use floatsuite_core::browser_cdp::{
    CdpCompletionItem, CdpEvalResult, CdpHttpFetchResult, CdpHttpFetchSpec, CdpHttpTransport,
    CdpTarget, ManagedMoliServer, cdp_complete_properties, cdp_create_target, cdp_dom_xss_probe,
    cdp_eval_js, cdp_fetch_in_page, cdp_get_version, cdp_list_targets, cdp_navigate,
};
use floatsuite_core::ca::{CA_CERT_FILENAME, CaAuthority};
use floatsuite_core::chat_store::{
    AiSessionSummary, ChatFileDocument, ChatFileMessage, ChatFileMeta, ChatFileSummary,
    PersistedAiImage, PersistedAiMessage, PersistedAiToolCall, list_chat_files, new_chat_id,
    now_unix_secs, read_chat_file_checked, sanitize_chat_filename, unique_chat_path,
    write_chat_file,
};
use floatsuite_core::fuzzer::{
    AttackMode, FuzzControl, FuzzPlan, FuzzResultItem, FuzzRunConfig, PayloadSetConfig,
    run_fuzz_plan,
};
use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RawHttpResponse, TargetEndpoint, decompress_body,
};
use floatsuite_core::proxy_rules::DownstreamProxyRule;
use floatsuite_core::repeater::{
    RepeaterError, RepeaterOutcome, SendOptions, StreamingResponseHeader, send_raw_request,
    send_raw_request_streaming, send_raw_request_streaming_with_head,
};
use floatsuite_core::search::{
    CompiledMatcher, FileSearchResult, SearchQuery, replace_in_disk_file, search_workspace_multi,
};
use floatsuite_core::sqlite_viewer::{
    SqlitePageQuery, SqlitePageResult, SqliteSchemaSummary, SqliteSearchHit, load_sqlite_schema,
    query_sqlite_page, search_sqlite_database,
};
use floatsuite_core::sse::{SseEvent, SseParser};
use floatsuite_core::storage::{
    HistoryDetail, HistoryFilter, HistorySearchHit, HistoryStore, HistorySummary, WsMessageDetail,
    WsMessageFilter, WsMessageSummary,
};
use floatsuite_core::ws_wire::{
    MAX_WS_CAPTURE_BYTES, WsDirection, WsOpcode, connect_ws_raw, inflate_permessage_deflate,
    parse_close_payload, read_ws_frame, write_ws_frame,
};
use floatsuite_core::workspace::{FileTreeNode, GlobalConfigDir, Workspace};
use floatsuite_plugin::{
    ActionContext, ActionEffects, ActionFileData, ActionTarget, HARD_MAX_BODY_BYTES, HeaderEdit,
    PluginEventOutcome, PluginHostEvent, PluginInfo, PluginLogEntry, PluginManager,
    PluginSearchHit, PluginUiContext, PluginUiPage, ReloadReport, RequestHookInput,
    RequestHookMeta, RequestPatch, ResponseHookInput, ResponseHookMeta,
};
use floatsuite_proxy::{
    BrowserRelayMode, BrowserRelayRequest, BrowserRelayResponse, BrowserRelayTransport,
    InterceptController, InterceptDecision, ProxyBrowserRelay, ProxyConfig, ProxyEvent,
    ProxyHandle, ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
    ProxyRequestMutation, ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta,
    start_browser_tunnel_proxy, start_proxy,
};
use floatsuite_terminal::{TerminalConfig, TerminalSession};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{mpsc, oneshot, watch};

use crate::ai_tools::{self, AiWorkspaceContext};
use crate::mcp_client::{McpManager, McpServerStatus, is_mcp_tool_name};

/// Endpoint credentials + model parameters for one AI chat completion call
/// (`.floatsuite/config/ai.toml`).
#[derive(Debug, Clone)]
pub struct AiChatConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// `0` auto-selects output tokens (default 32,768 clamped to context window).
    pub max_tokens: u64,
    /// Optional sampling temperature (`None` omits `temperature` from the request).
    pub temperature: Option<f64>,
    /// Empty omits `reasoning_effort` from the request.
    pub reasoning_effort: String,
    /// Maximum consecutive Agent tool-calling rounds (`0` = unlimited, matching Pi).
    pub max_tool_rounds: usize,
    /// Automatic context compaction trigger percentage (`0` = disabled, `1..=95`, default `80`).
    pub auto_compact_percent: u8,
    /// Known model context window limit (from custom model profile -> top-level setting -> models.dev).
    pub context_limit_tokens: Option<u64>,
}

/// Compact metadata matched from the models.dev catalog for the selected model.
#[derive(Debug, Clone, PartialEq)]
pub struct AiModelInfo {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub reasoning: bool,
    /// Effort levels advertised by models.dev `reasoning_options` (e.g. low / high / max).
    pub reasoning_options: Vec<String>,
    pub temperature: bool,
    pub tool_call: bool,
    pub limit_context: Option<u64>,
    pub limit_output: Option<u64>,
    pub cost_input: Option<f64>,
    pub cost_output: Option<f64>,
    pub modalities_input: Vec<String>,
    pub modalities_output: Vec<String>,
}

/// Result of downloading, sandbox-verifying, and atomically installing a plugin from the Store or GitHub.
#[derive(Debug, Clone)]
pub struct PluginStoreInstallOutcome {
    pub id: String,
    pub display_name: String,
    pub version: String,
    pub commit: String,
    pub sha256: String,
    pub installed_dir: PathBuf,
    pub capabilities: Vec<String>,
    pub warnings: Vec<String>,
    pub auto_enable: bool,
}

/// Exact editable buffer & byte selection captured when a plugin `onAction` is invoked,
/// enabling safe, undoable `ActionEffects.replace_selection` without naive substring search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSelectionTarget {
    pub kind: PluginSelectionTargetKind,
    pub range: std::ops::Range<usize>,
    pub expected_text: String,
}

/// Which editable buffer owns a [`PluginSelectionTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSelectionTargetKind {
    EditorFile { tab_id: u64, file_id: u64 },
    RepeaterInline { tab_id: u64, rep_id: u64 },
    RepeaterHead { tab_id: u64, rep_id: u64 },
    ProxyInline { req_id: u64 },
    ProxyHead { req_id: u64 },
}

/// Originator tag for an entry rendered in the `console.browser` live stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserConsoleSource {
    Manual,
    Repeater,
    Fuzzer,
    Proxy,
    Tunnel,
    Agent,
    Plugin,
}

impl BrowserConsoleSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动",
            Self::Repeater => "Repeater",
            Self::Fuzzer => "Fuzzer",
            Self::Proxy => "Proxy",
            Self::Tunnel => "隧道",
            Self::Agent => "AI Agent",
            Self::Plugin => "插件",
        }
    }
}

/// One-click navigation destination attached to a `console.browser` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserConsoleJumpTarget {
    /// Jump to a specific Repeater/Fuzzer tab (switching to Fuzzer mode if requested).
    RepeaterTab {
        tab_id: u64,
        switch_to_fuzzer: bool,
    },
    /// Jump to `stream.proxy`.
    Proxy,
    /// Jump to `history.flow`.
    History,
    /// Focus or open the active AI Chat session.
    AiChat,
    /// Navigate the active browser tab to this URL.
    BrowserUrl(String),
}

/// One executed JavaScript / browser-fetch / navigation log item in `console.browser`.
#[derive(Debug, Clone)]
pub struct BrowserConsoleEntry {
    pub id: u64,
    pub timestamp_ms: u64,
    pub source: BrowserConsoleSource,
    pub source_label: String,
    pub target_title: String,
    pub code_or_summary: String,
    pub result_text: String,
    pub value_type: String,
    pub console_logs: Vec<String>,
    pub dialogs: Vec<String>,
    pub ok: bool,
    pub elapsed_ms: u64,
    /// Optional structured detail block (HTTP request/response headers, body preview, transport,
    /// target page, or Fuzzer summary) shown when expanding an entry or viewing Output detail.
    pub detail_text: Option<String>,
    /// Optional runnable JS snippet (e.g. `await fetch(...)`) loaded into the console prompt on
    /// "在控制台复现" / "载入".
    pub replay_js: Option<String>,
    /// Optional one-click jump destination (Repeater/Fuzzer tab, Proxy, AI Chat, etc.).
    pub jump_target: Option<BrowserConsoleJumpTarget>,
}

/// Formats a scannable HTTP request + response detail block for `console.browser` inspection.
pub fn format_cdp_http_detail(
    req: &floatsuite_core::browser_cdp::CdpHttpFetchSpec,
    target_title: &str,
    res: Option<&floatsuite_core::browser_cdp::CdpHttpFetchResult>,
    err: Option<&str>,
) -> String {
    let mut out = String::new();
    let transport_label = match req.transport {
        CdpHttpTransport::Xhr => "Browser XHR (XMLHttpRequest)",
        CdpHttpTransport::Fetch => "Browser Fetch (fetch())",
    };
    if target_title.trim().is_empty() {
        out.push_str(&format!("通道: {transport_label}\n"));
    } else {
        out.push_str(&format!("通道: {transport_label}  ·  页面: {target_title}\n"));
    }
    out.push_str(&format!("请求: {} {}\n", req.method, req.url));
    if !req.headers.is_empty() {
        out.push_str("请求头:\n");
        for (k, v) in req.headers.iter().take(24) {
            out.push_str(&format!("  {k}: {v}\n"));
        }
        if req.headers.len() > 24 {
            out.push_str(&format!("  … 其余 {} 条请求头\n", req.headers.len() - 24));
        }
    }
    if let Some(body) = &req.body
        && !body.is_empty()
    {
        let preview: String = body.chars().take(1024).collect();
        out.push_str(&format!("请求体 ({} B):\n{preview}\n", body.len()));
    }
    if let Some(r) = res {
        out.push_str(&format!(
            "\n── 响应: HTTP {} {} ({} B · {} ms) ──\n",
            r.status,
            r.status_text,
            r.body.len(),
            r.elapsed_ms
        ));
        for (k, v) in r.headers.iter().take(32) {
            out.push_str(&format!("{k}: {v}\n"));
        }
        if r.headers.len() > 32 {
            out.push_str(&format!("… 其余 {} 条响应头\n", r.headers.len() - 32));
        }
        if !r.body.is_empty() {
            out.push('\n');
            let preview: String = r.body.chars().take(8192).collect();
            out.push_str(&preview);
            if r.body.chars().nth(8192).is_some() {
                out.push_str("\n…（响应体超过 8 KB，点击「跳转」可在 Repeater 中查看完整响应）");
            }
        }
    } else if let Some(e) = err {
        out.push_str(&format!("\n── 错误 ──\n{e}"));
    }
    out
}

/// Generates a clean, ready-to-run JavaScript snippet to replay `req` directly inside `console.browser`.
pub fn build_cdp_replay_js(req: &floatsuite_core::browser_cdp::CdpHttpFetchSpec) -> String {
    let url_json = serde_json::to_string(&req.url).unwrap_or_else(|_| "\"\"".to_owned());
    let method_json = serde_json::to_string(&req.method).unwrap_or_else(|_| "\"GET\"".to_owned());
    let mut hdr_map = serde_json::Map::new();
    for (k, v) in &req.headers {
        hdr_map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    let headers_json = serde_json::to_string_pretty(&serde_json::Value::Object(hdr_map))
        .unwrap_or_else(|_| "{}".to_owned());
    let body_line = match &req.body {
        Some(b) if !b.is_empty() => {
            let b_json = serde_json::to_string(b).unwrap_or_else(|_| "\"\"".to_owned());
            format!(",\n  body: {b_json}")
        }
        _ => String::new(),
    };
    match req.transport {
        CdpHttpTransport::Xhr => {
            let send_arg = match &req.body {
                Some(b) if !b.is_empty() => {
                    serde_json::to_string(b).unwrap_or_else(|_| "null".to_owned())
                }
                _ => "null".to_owned(),
            };
            format!(
                "await new Promise((resolve, reject) => {{\n  const xhr = new XMLHttpRequest();\n  xhr.open({method_json}, {url_json}, true);\n  xhr.withCredentials = true;\n  for (const [k, v] of Object.entries({headers_json})) {{ try {{ xhr.setRequestHeader(k, v); }} catch (_) {{}} }}\n  xhr.onload = () => resolve({{ status: xhr.status, text: xhr.responseText.slice(0, 2000) }});\n  xhr.onerror = () => reject(new Error('XHR network error'));\n  xhr.send({send_arg});\n}})"
            )
        }
        CdpHttpTransport::Fetch => {
            format!(
                "const r = await fetch({url_json}, {{\n  method: {method_json},\n  credentials: \"include\",\n  headers: {headers_json}{body_line}\n}});\n({{ status: r.status, text: (await r.text()).slice(0, 2000) }})"
            )
        }
    }
}

/// Live CDP session snapshot shared across `console.browser`, Repeater, Fuzzer, Proxy, Browser
/// Tunnel, AI Agent, and QuickJS plugins (`floatsuite.browser.session()`).
#[derive(Debug, Clone, Default)]
pub struct ActiveCdpSession {
    pub cdp_http_url: Option<String>,
    pub selected_target_id: Option<String>,
    pub selected_target_ws_url: Option<String>,
    pub selected_target_title: String,
    pub engine_label: String,
    pub targets: Vec<CdpTarget>,
    pub pre_request_enabled: bool,
    pub pre_request_js: String,
}

/// Live runtime settings for Browser Tunnel (`:8081` dedicated listener + `:8080` header trigger).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserTunnelRuntimeConfig {
    pub transport: CdpHttpTransport,
    pub header_trigger_enabled: bool,
    pub use_pre_request: bool,
}

impl Default for BrowserTunnelRuntimeConfig {
    fn default() -> Self {
        Self {
            transport: CdpHttpTransport::Fetch,
            header_trigger_enabled: true,
            use_pre_request: true,
        }
    }
}

/// Execution transport used by Fuzzer runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzerSendMode {
    /// Native Rust HTTP/HTTPS wire client (highest throughput).
    #[default]
    Native,
    /// Executes requests inside the active Browser Console tab via `fetch(..., { credentials: "include" })`.
    BrowserFetch,
    /// Executes requests inside the active Browser Console tab via `new XMLHttpRequest()`
    /// (`withCredentials = true`), triggering page `XMLHttpRequest.prototype` hooks.
    BrowserXhr,
    /// Navigates temporary CDP tabs per payload to catch DOM-XSS dialogs (`alert`/`confirm`/`prompt`)
    /// and uncaught page JavaScript exceptions.
    BrowserDomXss,
}

pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Converts a raw HTTP/1.1 wire request + [`TargetEndpoint`] into a [`CdpHttpFetchSpec`] suitable
/// for in-page `fetch(..., { credentials: "include" })` execution via Browser Console.
pub fn build_cdp_fetch_request_from_wire(
    target: &TargetEndpoint,
    raw_wire: &[u8],
) -> Result<CdpHttpFetchSpec, String> {
    let (head_bytes, body_bytes) = if let Some(idx) = raw_wire.windows(4).position(|w| w == b"\r\n\r\n") {
        (&raw_wire[..idx], &raw_wire[idx + 4..])
    } else if let Some(idx) = raw_wire.windows(2).position(|w| w == b"\n\n") {
        (&raw_wire[..idx], &raw_wire[idx + 2..])
    } else {
        (raw_wire, &[][..])
    };
    let head_str = String::from_utf8_lossy(head_bytes);
    let mut lines = head_str.lines();
    let req_line = lines
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| "请求首行为空，无法通过 Browser Console 发送".to_owned())?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let raw_path = parts.next().unwrap_or("/");
    let url = if raw_path.starts_with("http://") || raw_path.starts_with("https://") {
        raw_path.to_owned()
    } else {
        let scheme = if target.scheme.eq_ignore_ascii_case("https") {
            "https"
        } else {
            "http"
        };
        let default_port = if scheme == "https" { 443 } else { 80 };
        let host_str = if target.host.contains(':')
            && !(target.host.starts_with('[') && target.host.ends_with(']'))
        {
            format!("[{}]", target.host)
        } else {
            target.host.clone()
        };
        let host_port = if target.port == default_port {
            host_str
        } else {
            format!("{host_str}:{}", target.port)
        };
        let path = if raw_path.starts_with('/') {
            raw_path.to_owned()
        } else {
            format!("/{raw_path}")
        };
        format!("{scheme}://{host_port}{path}")
    };

    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim();
            if !k.is_empty() {
                headers.push((k.to_owned(), val.trim().to_owned()));
            }
        }
    }

    let (body, body_base64) =
        if body_bytes.is_empty() || matches!(method.as_str(), "GET" | "HEAD") {
            (None, None)
        } else if let Ok(text) = std::str::from_utf8(body_bytes) {
            (Some(text.to_owned()), None)
        } else {
            use base64::Engine as _;
            (
                None,
                Some(base64::engine::general_purpose::STANDARD.encode(body_bytes)),
            )
        };

    Ok(CdpHttpFetchSpec {
        method,
        url,
        headers,
        body,
        body_base64,
        transport: CdpHttpTransport::Fetch,
    })
}

pub fn cdp_fetch_result_to_repeater_outcome(
    res: CdpHttpFetchResult,
    transport: CdpHttpTransport,
) -> RepeaterOutcome {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        res.status,
        if res.status_text.is_empty() {
            "OK"
        } else {
            res.status_text.as_str()
        }
    );
    let mut content_type: Option<String> = None;
    for (k, v) in &res.headers {
        if k.eq_ignore_ascii_case("content-type") {
            content_type = Some(v.clone());
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    let transport_hdr = match transport {
        CdpHttpTransport::Fetch => "browser-console-cdp",
        CdpHttpTransport::Xhr => "browser-console-cdp-xhr",
    };
    head.push_str(&format!("X-FloatSuite-Transport: {transport_hdr}"));
    let body = if let Some(b64) = res.body_base64.as_deref().filter(|s| !s.is_empty()) {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap_or_else(|_| res.body.into_bytes())
    } else {
        res.body.into_bytes()
    };
    RepeaterOutcome {
        response: floatsuite_core::http_wire::RawHttpResponse {
            raw_head: head.into_bytes(),
            body,
            status_code: res.status,
            reason: res.status_text,
            content_type,
            content_encoding: None,
            is_chunked: false,
            keep_alive: true,
            is_upgrade_101: false,
            truncated: false,
        },
        duration_ms: res.elapsed_ms,
    }
}

/// Events delivered asynchronously from background tasks to [`crate::FloatSuiteApp`].
#[derive(Debug)]
pub enum BackendEvent {
    Proxy(ProxyEvent),
    HistorySummaries {
        workspace_gen: u64,
        request_id: u64,
        rows: Vec<HistorySummary>,
    },
    HistoryCount {
        workspace_gen: u64,
        count: usize,
    },
    WsHistoryCount {
        workspace_gen: u64,
        count: usize,
    },
    HistoryDetailLoaded {
        workspace_gen: u64,
        id: i64,
        detail: Option<HistoryDetail>,
    },
    HistoryCleared {
        workspace_gen: u64,
    },
    HistoryError {
        workspace_gen: u64,
        error: String,
    },
    RepeaterStreamHead {
        tab_id: u64,
        send_id: u64,
        header: StreamingResponseHeader,
        elapsed_ms: u64,
    },
    RepeaterStreamChunk {
        tab_id: u64,
        send_id: u64,
        chunk: Vec<u8>,
        events: Vec<SseEvent>,
        elapsed_ms: u64,
    },
    RepeaterFinished {
        tab_id: u64,
        send_id: u64,
        result: Result<RepeaterOutcome, String>,
    },
    DownstreamForwardFinished {
        downstream_name: String,
        target_summary: String,
        result: Result<(u16, u64), String>,
    },
    McpStatusUpdated {
        servers: Vec<McpServerStatus>,
    },
    /// Coalesced batch of completed Fuzzer items (flushed every ~50ms or 32 items) plus terminal state.
    FuzzBatch {
        rep_id: u64,
        run_id: u64,
        items: Vec<FuzzResultItem>,
        total: usize,
        completed: usize,
        finished: bool,
        error: Option<String>,
    },
    /// Asynchronously hydrated per-request Fuzz results cache from `.floatsuite/.fuzz-cache/`.
    FuzzResultsLoaded {
        workspace_gen: u64,
        rep_id: u64,
        cache: floatsuite_core::session::PersistedFuzzRunCache,
    },
    /// Completed writing a temporary response preview file and handing it off to the OS browser.
    BrowserPreviewOpened(Result<String, String>),
    PluginsReloaded {
        reload_id: u64,
        plugins: Vec<PluginInfo>,
        global_catalog: Vec<floatsuite_plugin::GlobalPluginCatalogItem>,
        report: ReloadReport,
    },
    /// One or more workspace files were added, modified, or removed on disk (background watcher).
    WorkspaceFilesChanged {
        workspace_gen: u64,
        paths: Vec<PathBuf>,
    },
    /// One or more files inside global `~/.floatsuite` were added, modified, or removed on disk.
    GlobalFilesChanged {
        paths: Vec<PathBuf>,
    },
    /// Asynchronous background file-tree scan completed without blocking the UI thread.
    FileTreeScanned {
        workspace_gen: u64,
        global_tree: Option<Vec<FileTreeNode>>,
        floatsuite_tree: Option<Vec<FileTreeNode>>,
        file_tree: Option<Vec<FileTreeNode>>,
        stream_proxy_template: Option<String>,
    },
    /// Background load of a `.floatsuite/site/**` directory snapshot completed.
    SiteNodeLoaded {
        workspace_gen: u64,
        tab_id: u64,
        req_id: u64,
        snapshot: Box<floatsuite_core::site::SiteNodeSnapshot>,
    },
    /// Background site materialization (live auto-capture, manual capture, or History import) completed.
    SiteSyncCompleted {
        workspace_gen: u64,
        imported: usize,
        manual: bool,
        target_dir: Option<PathBuf>,
        error: Option<String>,
    },
    /// Incremental streamed token/reasoning/tool-arg delta from an active AI chat completion.
    AiChatDelta {
        request_id: u64,
        content: String,
        reasoning: String,
        /// Estimated fractional tokens streamed in `delta.tool_calls[].function.arguments`
        /// during this frame (drives accurate live `tok/s` while generating large tool calls).
        tool_est_tokens: f32,
    },
    /// Live start/completion event for one workspace tool call inside an AI agent turn.
    AiToolCallEvent {
        request_id: u64,
        call_id: String,
        name: String,
        summary: String,
        output_preview: String,
        output_detail: String,
        ok: bool,
        done: bool,
    },
    /// Emitted when an AI tool (`edit_file` / `write_file`) mutates workspace files on disk.
    AiWorkspaceMutated {
        workspace_gen: u64,
        paths: Vec<PathBuf>,
    },
    /// Emitted when the AI agent proactively sends a notification via the `notify_user` tool.
    AiNoticeRequested {
        request_id: u64,
        title: Option<String>,
        message: String,
        tone: String,
    },
    /// Bidirectional workbench command issued by an AI Agent tool (`repeater_edit`,
    /// `repeater_send`, `browser_console_configure`, `proxy_intercept_control`, `fuzzer_prepare`).
    AiWorkbenchRequest {
        cmd: crate::ai_tools::AiWorkbenchCommand,
        reply_tx: Sender<Result<serde_json::Value, String>>,
    },
    /// Emitted when an AI tool attempts to write to global `~/.floatsuite/plugins/` and needs
    /// explicit user confirmation via modal dialog before touching disk.
    AiWriteApprovalRequested {
        request_id: u64,
        request: ai_tools::AiWriteApprovalRequest,
        reply_tx: Sender<ai_tools::AiWriteApprovalDecision>,
    },
    /// Persisted AI session list loaded from `.floatsuite/chat/*.chat` (with optional newest
    /// session messages and corrupt-line count for auto-resume).
    AiSessionsLoaded {
        workspace_gen: u64,
        load_seq: u64,
        sessions: Vec<AiSessionSummary>,
        chat_files: Vec<ChatFileSummary>,
        auto_select: Option<(i64, PathBuf, Vec<PersistedAiMessage>, usize)>,
    },
    /// Messages loaded for one selected historical `.chat` AI session.
    AiSessionMessagesLoaded {
        workspace_gen: u64,
        session_gen: u64,
        session_id: i64,
        chat_path: PathBuf,
        messages: Vec<PersistedAiMessage>,
        corrupt_lines: usize,
    },
    /// Persisted `.chat` JSONL session save completed on the background pool.
    AiSessionSaved {
        workspace_gen: u64,
        session_gen: u64,
        session_id: Option<i64>,
        saved_path: Option<PathBuf>,
        old_path: Option<PathBuf>,
        sessions: Option<Vec<AiSessionSummary>>,
        chat_files: Option<Vec<ChatFileSummary>>,
    },
    /// Token usage & prompt-cache metadata reported by the AI endpoint for the active completion.
    AiChatUsage {
        request_id: u64,
        usage: AiUsageReport,
    },
    /// Emitted when an active multi-round Agent loop auto-compacted older tool turns mid-flight.
    AiChatInLoopCompacted {
        request_id: u64,
        tokens_before: u64,
        tokens_after: u64,
        freed_tokens: u64,
        compacted_messages: usize,
    },
    /// Emitted when an AI chat round encountered a remote/stream error and is waiting before
    /// retrying automatically with the infinite backoff ladder (1s, 3s, 5s, 10s, 15s, 30s, 1m, 2m, 3m…).
    AiChatRetrying {
        request_id: u64,
        attempt: usize,
        delay_secs: u64,
        error: String,
    },
    /// Streaming chunk for an ephemeral `/btw` side-question modal (never persisted to `.chat`).
    AiBtwDelta {
        request_id: u64,
        text_delta: String,
        reasoning_delta: String,
    },
    /// Ephemeral `/btw` side-question stream completed or errored.
    AiBtwFinished {
        request_id: u64,
        cancelled: bool,
        result: Result<(), String>,
    },
    /// A chat completion request to the configured OpenAI-compatible AI endpoint finished.
    AiChatFinished {
        request_id: u64,
        cancelled: bool,
        /// True when the Agent loop exhausted `max_tool_rounds` while still executing tool calls
        /// without producing a final non-tool assistant answer.
        hit_tool_round_limit: bool,
        /// True when the final completion round reported `finish_reason == "length"`.
        truncated_by_length: bool,
        /// Number of completion rounds executed in this turn.
        rounds_used: usize,
        /// `Ok(())` on success (content delivered via [`Self::AiChatDelta`]), or a user-facing error.
        result: Result<(), String>,
    },
    /// Async AI context compaction (manual `/compact` / button or auto-compaction) finished.
    AiContextCompacted {
        request_id: u64,
        session_gen: u64,
        auto: bool,
        compacted_count: usize,
        keep_tail: usize,
        tokens_before: u64,
        result: Result<String, String>,
    },
    /// Explicit connection test from Settings (`GET {base_url}/models` + wall-clock latency in ms).
    AiConnectionTested {
        request_id: u64,
        result: Result<(Vec<String>, u64), String>,
    },
    /// `GET {base_url}/models` returned the list of models exposed by the configured endpoint.
    AiModelsFetched {
        request_id: u64,
        result: Result<Vec<String>, String>,
    },
    /// models.dev lookup for the selected model finished (`Ok(None)` when not listed).
    AiModelInfoFetched {
        request_id: u64,
        result: Result<Option<AiModelInfo>, String>,
    },
    /// Background host browser & Moli discovery finished.
    BrowsersScanned {
        browsers: Vec<floatsuite_core::browser::DetectedBrowser>,
    },
    /// Progress update while downloading Moli headless binary on demand.
    MoliDownloadProgress {
        downloaded: u64,
        total: Option<u64>,
        stage: String,
    },
    /// On-demand Moli download + extraction completed.
    MoliDownloadFinished {
        result: Result<floatsuite_core::browser::MoliInstallResult, String>,
    },
    /// Background or manual app self-update check finished.
    AppUpdateCheckFinished {
        check_id: u64,
        manual: bool,
        result: Result<Option<floatsuite_core::updater::ReleaseInfo>, String>,
    },
    /// Progress update while downloading & verifying a FloatSuite release archive.
    AppUpdateDownloadProgress {
        download_id: u64,
        downloaded: u64,
        total: Option<u64>,
        stage: String,
    },
    /// Downloading, SHA-256 verification, and staging of a FloatSuite release completed.
    AppUpdateDownloadFinished {
        download_id: u64,
        result: Result<floatsuite_core::updater::StagedUpdate, floatsuite_core::updater::UpdateDownloadError>,
    },
    /// Fetching the remote (or cached) Plugin Registry `index.json` completed.
    PluginStoreIndexFetched {
        request_id: u64,
        result: Result<floatsuite_plugin::RegistryIndex, String>,
        from_cache: bool,
    },
    /// Progress update while downloading & verifying a plugin from Registry or GitHub URL.
    PluginStoreInstallProgress {
        target_key: String,
        stage: String,
    },
    /// Downloading, QuickJS-NG verifying, and atomically installing a plugin completed.
    PluginStoreInstallFinished {
        target_key: String,
        result: Result<PluginStoreInstallOutcome, String>,
    },
    /// Uninstalling a community plugin from `~/.floatsuite/plugins/` completed.
    PluginStoreUninstallFinished {
        plugin_id: String,
        result: Result<(), String>,
    },
    /// Connecting `console.browser` to a Chromium or managed Moli CDP endpoint finished.
    BrowserConsoleConnected {
        session_gen: u64,
        cdp_http_url: String,
        engine_label: String,
        managed_moli: bool,
        browser_product: Result<String, String>,
        targets: Vec<CdpTarget>,
    },
    /// Refreshing the list of open browser pages/tabs via CDP `/json/list` finished.
    BrowserConsoleTargetsLoaded {
        session_gen: u64,
        cdp_http_url: String,
        select_target_id: Option<String>,
        result: Result<Vec<CdpTarget>, String>,
    },
    /// Evaluating JavaScript in the active browser tab finished.
    BrowserConsoleEvalFinished {
        session_gen: u64,
        source: BrowserConsoleSource,
        source_label: String,
        target_title: String,
        code: String,
        result: Result<CdpEvalResult, String>,
    },
    /// Navigating the active browser tab finished.
    BrowserConsoleNavFinished {
        session_gen: u64,
        url: String,
        result: Result<String, String>,
    },
    /// Live mirrored entry pushed into `console.browser` from Repeater, Fuzzer, Proxy, AI Agent, or Plugins.
    BrowserConsoleEntryAppended(BrowserConsoleEntry),
    /// Live V8 property completion candidates loaded for `(target_id, receiver)` via CDP.
    BrowserConsoleCompletionsLoaded {
        session_gen: u64,
        target_id: String,
        receiver: String,
        items: Vec<CdpCompletionItem>,
    },
    /// Dedicated Browser Tunnel HTTP/HTTPS MITM listener bound and ready.
    BrowserTunnelStarted {
        tunnel_gen: u64,
        listen_addr: SocketAddr,
    },
    /// Dedicated Browser Tunnel listener stopped cleanly.
    BrowserTunnelStopped {
        tunnel_gen: u64,
    },
    /// Dedicated Browser Tunnel listener failed to bind/start.
    BrowserTunnelStartFailed {
        tunnel_gen: u64,
        error: String,
    },
    /// Dedicated Browser Tunnel encountered a non-fatal runtime error while still listening.
    BrowserTunnelRuntimeError {
        tunnel_gen: u64,
        error: String,
    },
    /// WebSocket History summaries loaded for the active workspace.
    WsHistoryLoaded {
        workspace_gen: u64,
        request_id: u64,
        rows: Vec<WsMessageSummary>,
        total_count: usize,
    },
    /// Full payload + handshake details loaded for a single WebSocket History message.
    WsHistoryDetailLoaded {
        workspace_gen: u64,
        id: i64,
        detail: Option<WsMessageDetail>,
    },
    /// All WebSocket History records cleared for the active workspace.
    WsHistoryCleared {
        workspace_gen: u64,
    },
    /// A `.ws` Repeater tab completed its `101 Switching Protocols` handshake.
    WsSessionConnected {
        tab_id: u64,
        session_id: u64,
        handshake_status: u16,
        handshake_head: String,
    },
    /// A live frame arrived or was sent on a `.ws` Repeater tab session.
    WsSessionMessage {
        tab_id: u64,
        session_id: u64,
        direction: WsDirection,
        opcode: WsOpcode,
        payload: Vec<u8>,
        timestamp_ms: i64,
    },
    /// A `.ws` Repeater tab session closed or failed to connect.
    WsSessionClosed {
        tab_id: u64,
        session_id: u64,
        reason: Option<String>,
        error: Option<String>,
    },
    /// Background `mtime` check for `~/.floatsuite/config/*.toml` detected external edits.
    GlobalConfigMtimeChecked {
        fingerprint: u64,
        reloaded_files: Vec<(PathBuf, String)>,
    },
    PluginActionFinished {
        workspace_gen: u64,
        plugin_name: String,
        action_title: String,
        repeater_tab_id: Option<u64>,
        proxy_req_id: Option<u64>,
        selection_target: Option<PluginSelectionTarget>,
        result: Result<Box<ActionEffects>, String>,
    },
    /// Async `render(ctx)` result for a `.plugin` declarative UI page.
    PluginPageRendered {
        workspace_gen: u64,
        render_id: u64,
        plugin_id: String,
        state_rev: u64,
        result: Result<Option<PluginUiPage>, String>,
    },
    /// Async `onEvent(eventId, payload, ctx)` + re-render result for a `.plugin` UI page.
    PluginPageEventFinished {
        workspace_gen: u64,
        render_id: u64,
        plugin_id: String,
        state_rev: u64,
        result: Result<Box<PluginEventOutcome>, String>,
    },
    /// Emitted when a plugin mutates `fs.state` (e.g. from `onRequest`/`onResponse`).
    PluginStateChanged {
        workspace_gen: u64,
        plugin_id: String,
        revision: u64,
    },
    /// Live host action emitted by a plugin (`fs.notify`, `fs.clipboard`, `fs.repeater`, `fs.terminal`, `fs.history`).
    PluginHost {
        workspace_gen: u64,
        event: PluginHostEvent,
    },
    /// Read-only SQLite viewer finished loading table list & DDL schema.
    SqliteSchemaLoaded {
        tab_id: u64,
        request_id: u64,
        result: Result<SqliteSchemaSummary, String>,
    },
    /// Read-only SQLite viewer finished querying one page of rows.
    SqlitePageLoaded {
        tab_id: u64,
        request_id: u64,
        result: Result<SqlitePageResult, String>,
    },
    /// Incremental batch of workspace file search results streamed from the background pool.
    WorkspaceSearchBatch {
        search_id: u64,
        files: Vec<FileSearchResult>,
        scanned: usize,
    },
    /// Structured module search hits (History FTS5, `data.db` SQLite, Plugins / `onSearch`).
    WorkspaceSearchModuleHits {
        search_id: u64,
        history: Vec<HistorySearchHit>,
        sqlite: Vec<SqliteSearchHit>,
        plugins: Vec<PluginSearchHit>,
    },
    /// Background workspace search completed (or failed with an invalid regex/glob error).
    WorkspaceSearchDone {
        search_id: u64,
        scanned: usize,
        truncated: bool,
        error: Option<String>,
    },
    /// Background workspace disk-replace batch completed.
    WorkspaceReplaceDone {
        workspace_gen: u64,
        files_changed: usize,
        replacements: usize,
        succeeded_paths: Vec<PathBuf>,
        errors: Vec<String>,
    },
    TerminalOutput,
    Error(String),
}

/// Adapts [`PluginManager`] into `floatsuite-proxy`'s [`ProxyPluginHook`] trait with zero
/// coupling between `floatsuite-proxy` and QuickJS.
struct ProxyPluginAdapter(Arc<PluginManager>);

impl ProxyPluginHook for ProxyPluginAdapter {
    fn has_request_hooks(&self) -> bool {
        self.0.has_request_hooks()
    }

    fn has_response_hooks(&self) -> bool {
        self.0.has_response_hooks()
    }

    fn has_ws_message_hooks(&self) -> bool {
        self.0.has_ws_message_hooks()
    }

    fn on_ws_message(
        &self,
        input: floatsuite_proxy::ProxyWsMessageHookInput,
    ) -> floatsuite_proxy::ProxyWsMessageDecision {
        let patch = self
            .0
            .run_ws_message_hooks(floatsuite_plugin::WsMessageHookInput {
                connection_id: input.connection_id,
                scheme: input.scheme,
                host: input.host,
                port: input.port,
                path: input.path,
                query: input.query,
                direction: input.direction,
                opcode: input.opcode,
                payload: input.payload,
                truncated: input.truncated,
            });
        floatsuite_proxy::ProxyWsMessageDecision {
            drop: patch.drop,
            payload: patch.payload,
            opcode: patch.opcode,
            note: patch.note,
        }
    }

    fn matches_request(&self, meta: &ProxyRequestMeta) -> bool {
        self.0.matches_request(&to_plugin_req_meta(meta))
    }

    fn matches_response(&self, meta: &ProxyResponseMeta) -> bool {
        self.0.matches_response(&to_plugin_resp_meta(meta))
    }

    fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision {
        let orig_body = input.body.clone();
        let plugin_input = RequestHookInput {
            meta: to_plugin_req_meta(&input.meta),
            headers: input.headers,
            body: input.body,
        };
        match self.0.run_request_hooks(plugin_input) {
            RequestPatch::Pass => ProxyRequestDecision::Pass,
            RequestPatch::Drop => ProxyRequestDecision::Drop,
            RequestPatch::Modify(m) => {
                let headers = match m.headers {
                    Some(HeaderEdit::FullReplace(list)) => list,
                    _ => Vec::new(),
                };
                ProxyRequestDecision::Modify(ProxyRequestMutation {
                    method: m.method.unwrap_or(input.meta.method),
                    path: m.path.unwrap_or(input.meta.path),
                    query: m.query.unwrap_or(input.meta.query),
                    headers,
                    body: m.body.unwrap_or_else(|| orig_body.to_vec()),
                    auto_content_length: m.auto_content_length,
                })
            }
        }
    }

    fn on_response(&self, input: ProxyResponseHookInput) -> ProxyResponseDecision {
        let plugin_input = ResponseHookInput {
            req_meta: to_plugin_req_meta(&input.req_meta),
            req_headers: input.req_headers,
            req_body: input.req_body,
            status: input.status,
            reason: input.reason,
            resp_headers: input.resp_headers,
            resp_body: input.resp_body,
            content_encoding: input.content_encoding,
        };
        let patch = self.0.run_response_hooks(plugin_input);
        let headers = match patch.headers {
            Some(HeaderEdit::FullReplace(list)) => Some(list),
            _ => None,
        };
        ProxyResponseDecision {
            status: patch.status,
            reason: patch.reason,
            headers,
            body: patch.body,
            auto_content_length: patch.auto_content_length,
            tags: patch.tags,
            note: patch.note,
        }
    }
}

fn to_plugin_req_meta(meta: &ProxyRequestMeta) -> RequestHookMeta {
    RequestHookMeta {
        scheme: meta.scheme.clone(),
        host: meta.host.clone(),
        port: meta.port,
        method: meta.method.clone(),
        path: meta.path.clone(),
        query: meta.query.clone(),
        content_type: meta.content_type.clone(),
        body_len: meta.body_len,
    }
}

fn to_plugin_resp_meta(meta: &ProxyResponseMeta) -> ResponseHookMeta {
    ResponseHookMeta {
        scheme: meta.scheme.clone(),
        host: meta.host.clone(),
        port: meta.port,
        method: meta.method.clone(),
        path: meta.path.clone(),
        query: meta.query.clone(),
        status: meta.status,
        content_type: meta.content_type.clone(),
        content_length: meta.content_length,
    }
}

enum RawBackendEvent {
    Proxy {
        generation: u64,
        event: ProxyEvent,
    },
    Other(BackendEvent),
}

/// Parses an OpenAI-compatible `base_url` into a target endpoint (`scheme://host[:port]`) plus
/// the `.../chat/completions` request path (appending it only when not already present).
/// Parses an `http://` / `https://` URL into a connect target, absolute request path and Host
/// header value (including `:port` for non-default ports).
fn parse_http_endpoint(
    url: &str,
    what: &str,
) -> Result<(TargetEndpoint, String, String), String> {
    let raw_trimmed = url.trim();
    if raw_trimmed.is_empty() {
        return Err(format!("{what}为空"));
    }
    if raw_trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("{what}包含非法控制字符"));
    }
    let trimmed = raw_trimmed.trim_end_matches('/');
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return Err(format!("{what}需以 http:// 或 https:// 开头"));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("不支持的协议: {scheme}"));
    }
    let default_port: u16 = if scheme == "https" { 443 } else { 80 };
    let (authority, path_part) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(format!("{what}缺少主机名"));
    }
    if authority.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("{what}主机名包含非法空白字符"));
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        // IPv6 literal: `[::1]` or `[::1]:8080`.
        match after_bracket.split_once(']') {
            Some((host, rest)) => {
                let port = if let Some(p) = rest.strip_prefix(':') {
                    p.parse::<u16>()
                        .map_err(|_| format!("{what}端口无效: {p}"))?
                } else {
                    default_port
                };
                (format!("[{host}]"), port)
            }
            None => return Err(format!("{what}的 IPv6 字面量缺少 ]")),
        }
    } else if let Some((host, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("{what}端口无效: {p}"))?;
        (host.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };
    if host.is_empty() {
        return Err(format!("{what}缺少主机名"));
    }
    let path_trimmed = path_part.trim_end_matches('/');
    let path_part = if path_trimmed.is_empty() {
        "/".to_owned()
    } else {
        path_trimmed.to_owned()
    };
    let host_header = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let target = TargetEndpoint { scheme, host, port };
    Ok((target, path_part, host_header))
}

/// Parses an OpenAI-compatible `base_url` into a target plus the `/chat/completions` path.
fn parse_ai_endpoint(base_url: &str) -> Result<(TargetEndpoint, String, String), String> {
    let (target, base_path, host_header) = parse_http_endpoint(base_url, "AI 接口地址")?;
    let base_trimmed = base_path.trim_end_matches('/');
    let endpoint = if base_trimmed.ends_with("/chat/completions") {
        base_trimmed.to_owned()
    } else if base_trimmed.is_empty() {
        "/chat/completions".to_owned()
    } else {
        format!("{base_trimmed}/chat/completions")
    };
    Ok((target, endpoint, host_header))
}

/// Derives the `/models` listing path from a base URL path (or a full chat path).
fn ai_models_path(base_path: &str) -> String {
    let trimmed = base_path
        .trim_end_matches('/')
        .strip_suffix("/chat/completions")
        .unwrap_or(base_path.trim_end_matches('/'));
    if trimmed.is_empty() {
        "/models".to_owned()
    } else {
        format!("{trimmed}/models")
    }
}

/// Sends one JSON HTTP/1.1 request to an AI/models.dev endpoint and returns `(status, body)`.
#[allow(clippy::too_many_arguments)]
async fn send_json_http(
    target: &TargetEndpoint,
    method: &str,
    endpoint: &str,
    host_header: &str,
    api_key: &str,
    body: Option<&str>,
    timeout_secs: u64,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
) -> Result<(u16, String), String> {
    let api_key = api_key.trim();
    if api_key.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err("API Key 包含非法换行或控制字符".to_owned());
    }
    let endpoint = if endpoint.is_empty() { "/" } else { endpoint };
    let mut raw = format!(
        "{method} {endpoint} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if body.is_some() {
        raw.push_str("Content-Type: application/json\r\n");
    }
    if !api_key.is_empty() {
        raw.push_str(&format!("Authorization: Bearer {api_key}\r\n"));
    }
    if let Some(body) = body {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("\r\n");
    if let Some(body) = body {
        raw.push_str(body);
    }

    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let outcome = send_raw_request(
        target,
        raw.as_bytes(),
        method,
        SendOptions {
            timeout: Duration::from_secs(timeout_secs),
            strict_tls: true,
            upstream_rules,
        },
        cancel_rx,
    )
    .await
    .map_err(|err| format!("请求失败: {err}"))?;
    let resp = outcome.response;
    let decoded = if resp.content_encoding.is_some() {
        decompress_body(&resp.body, resp.content_encoding.as_deref())
            .unwrap_or_else(|| resp.body.clone())
    } else {
        resp.body.clone()
    };
    Ok((
        resp.status_code,
        String::from_utf8_lossy(&decoded).into_owned(),
    ))
}

/// Extracts a user-facing error detail from a non-2xx JSON response body.
fn json_error_detail(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").and_then(|m| m.as_str()))
                .or_else(|| v.get("message").and_then(|m| m.as_str()))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| truncate_chars(text, 400))
}

/// Incremental SSE line decoder that safely buffers partial lines and split UTF-8 sequences
/// across arbitrary TCP/chunk reads.
#[derive(Default)]
struct SseLineDecoder {
    buf: Vec<u8>,
}

impl SseLineDecoder {
    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut lines = Vec::new();
        let mut start = 0usize;
        while let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let mut trim_end = end;
            while trim_end > start && matches!(self.buf[trim_end - 1], b'\n' | b'\r') {
                trim_end -= 1;
            }
            lines.push(String::from_utf8_lossy(&self.buf[start..trim_end]).into_owned());
            start = end + 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        lines
    }

    fn finish(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        while matches!(self.buf.last(), Some(b'\n' | b'\r')) {
            self.buf.pop();
        }
        let line = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        Some(line)
    }
}

fn has_compressed_content_encoding(content_encoding: Option<&str>) -> bool {
    let Some(raw) = content_encoding else {
        return false;
    };
    raw.split(',').any(|part| {
        let tok = part.trim();
        !tok.is_empty() && !tok.eq_ignore_ascii_case("identity")
    })
}

/// Strips an RFC 1952 gzip header and returns the raw DEFLATE stream slice.
fn strip_gzip_header(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 10 || bytes[0] != 0x1f || bytes[1] != 0x8b || bytes[2] != 0x08 {
        return None;
    }
    let flg = bytes[3];
    let mut pos = 10usize;
    if flg & 0x04 != 0 {
        let xlen = u16::from_le_bytes([*bytes.get(pos)?, *bytes.get(pos + 1)?]) as usize;
        pos = pos.checked_add(2)?.checked_add(xlen)?;
        if pos > bytes.len() {
            return None;
        }
    }
    if flg & 0x08 != 0 {
        let nul = bytes.get(pos..)?.iter().position(|&b| b == 0)?;
        pos = pos.checked_add(nul)?.checked_add(1)?;
    }
    if flg & 0x10 != 0 {
        let nul = bytes.get(pos..)?.iter().position(|&b| b == 0)?;
        pos = pos.checked_add(nul)?.checked_add(1)?;
    }
    if flg & 0x02 != 0 {
        pos = pos.checked_add(2)?;
        if pos > bytes.len() {
            return None;
        }
    }
    bytes.get(pos..)
}

/// Best-effort streaming prefix decompression for compressed SSE responses (`gzip`, `deflate`, `br`).
///
/// For live `gzip`/`deflate` SSE streams flushed per event (`Z_SYNC_FLUSH`), stripping the container
/// header and running raw-DEFLATE inflate decodes all flushed events incrementally before EOF.
fn try_decompress_sse_stream_prefix(
    captured: &[u8],
    content_encoding: Option<&str>,
) -> Option<Vec<u8>> {
    if captured.is_empty() {
        return None;
    }
    let enc = content_encoding?.trim();
    if enc.is_empty() {
        return None;
    }
    if let Some(full) = decompress_body(captured, Some(enc)) {
        return Some(full);
    }
    if enc.eq_ignore_ascii_case("gzip") || enc.eq_ignore_ascii_case("x-gzip") {
        let deflate_payload = strip_gzip_header(captured)?;
        return inflate_permessage_deflate(deflate_payload, MAX_CAPTURE_BODY_BYTES);
    }
    if enc.eq_ignore_ascii_case("deflate") {
        if captured.len() >= 2
            && (captured[0] & 0x0f) == 8
            && (((captured[0] as u16) << 8) | captured[1] as u16).is_multiple_of(31)
        {
            let hdr_len = if captured[1] & 0x20 != 0 { 6 } else { 2 };
            if let Some(deflate_payload) = captured.get(hdr_len..)
                && let Some(out) =
                    inflate_permessage_deflate(deflate_payload, MAX_CAPTURE_BODY_BYTES)
            {
                return Some(out);
            }
        }
        return inflate_permessage_deflate(captured, MAX_CAPTURE_BODY_BYTES);
    }
    None
}

fn extract_text_from_value(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Structured token usage & prompt-cache report extracted from OpenAI, DeepSeek, Anthropic,
/// OpenRouter, and Gemini OpenAI-compatible `usage` objects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AiUsageReport {
    pub total_tokens: u64,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_prompt_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

fn estimate_fractional_tokens_str(text: &str) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let mut ascii = 0u64;
    let mut non_ascii = 0u64;
    for &b in text.as_bytes() {
        if b < 0x80 {
            ascii += 1;
        } else if b >= 0xC0 {
            non_ascii += 1;
        }
    }
    ((ascii as f64) * 0.25 + (non_ascii as f64) * 0.67) as f32
}

fn estimate_tool_deltas_tokens(deltas: &[SseToolCallDelta]) -> f32 {
    let mut sum = 0.0_f32;
    for d in deltas {
        if let Some(name) = d.name.as_deref() {
            sum += estimate_fractional_tokens_str(name);
        }
        if !d.arguments_chunk.is_empty() {
            sum += estimate_fractional_tokens_str(&d.arguments_chunk);
        }
    }
    sum
}

fn extract_usage_report(json: &serde_json::Value) -> Option<AiUsageReport> {
    let usage = json.get("usage")?;
    let cache_read_anthropic = usage
        .get("cache_read_input_tokens")
        .and_then(|v| v.as_u64());
    let cache_write_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_u64());
    let deepseek_hit = usage
        .get("prompt_cache_hit_tokens")
        .and_then(|v| v.as_u64());
    let deepseek_miss = usage
        .get("prompt_cache_miss_tokens")
        .and_then(|v| v.as_u64());
    let openai_cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64());
    let flat_cached = usage.get("cached_tokens").and_then(|v| v.as_u64());

    let cached_prompt_tokens = openai_cached
        .or(deepseek_hit)
        .or(cache_read_anthropic)
        .or(flat_cached);

    let prompt_tokens = if let Some(pt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
        Some(pt)
    } else if let Some(inp) = usage.get("input_tokens").and_then(|v| v.as_u64()) {
        if cache_read_anthropic.is_some() || cache_write_tokens.is_some() {
            Some(
                inp.saturating_add(cache_read_anthropic.unwrap_or(0))
                    .saturating_add(cache_write_tokens.unwrap_or(0)),
            )
        } else {
            Some(inp)
        }
    } else if let (Some(h), Some(m)) = (deepseek_hit, deepseek_miss) {
        Some(h.saturating_add(m))
    } else {
        None
    };

    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64());

    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .filter(|&t| t > 0)
        .unwrap_or_else(|| {
            prompt_tokens
                .unwrap_or(0)
                .saturating_add(completion_tokens.unwrap_or(0))
        });

    if total_tokens == 0 && prompt_tokens.is_none() && completion_tokens.is_none() {
        return None;
    }

    Some(AiUsageReport {
        total_tokens,
        prompt_tokens,
        completion_tokens,
        cached_prompt_tokens: cached_prompt_tokens.map(|c| {
            if let Some(p) = prompt_tokens {
                c.min(p)
            } else {
                c
            }
        }),
        cache_write_tokens,
    })
}

/// Incremental tool-call fragment parsed from one OpenAI SSE `delta.tool_calls[]` item.
#[derive(Debug, Clone, Default)]
struct SseToolCallDelta {
    index: usize,
    id: Option<String>,
    name: Option<String>,
    arguments_chunk: String,
}

/// Complete reassembled OpenAI tool call ready for execution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AiToolCallRequest {
    id: String,
    name: String,
    arguments: String,
}

/// Parsed fields from one OpenAI SSE `data: ...` frame.
#[derive(Debug, Default)]
struct SseParsedFrame {
    content: String,
    reasoning: String,
    usage: Option<AiUsageReport>,
    tool_calls: Vec<SseToolCallDelta>,
    finish_reason: Option<String>,
}

/// Parses one SSE `data: ...` line from an OpenAI-compatible streaming response, including
/// incremental `delta.tool_calls` fragments and `finish_reason`.
fn parse_sse_event_line(line: &str) -> Result<Option<SseParsedFrame>, String> {
    let trimmed = line.trim();
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return Ok(None);
    };
    let payload = payload.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return Ok(None);
    }
    let json: serde_json::Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if let Some(err) = json.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("AI 流式接口返回错误");
        return Err(msg.to_owned());
    }
    let usage = extract_usage_report(&json);
    let first_choice = json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first());
    let finish_reason = first_choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let delta = first_choice
        .and_then(|choice| choice.get("delta").or_else(|| choice.get("message")));
    let content = delta
        .and_then(|d| d.get("content"))
        .map(extract_text_from_value)
        .unwrap_or_default();
    let reasoning = delta
        .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
        .map(extract_text_from_value)
        .unwrap_or_default();
    let mut tool_calls = Vec::new();
    if let Some(arr) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(|v| v.as_array())
    {
        for (fallback_idx, item) in arr.iter().enumerate() {
            let index = item
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(fallback_idx);
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let func = item.get("function");
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let arguments_chunk = func
                .and_then(|f| f.get("arguments"))
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other if !other.is_null() => other.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            if id.is_some() || name.is_some() || !arguments_chunk.is_empty() {
                tool_calls.push(SseToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_chunk,
                });
            }
        }
    }
    if content.is_empty()
        && reasoning.is_empty()
        && usage.is_none()
        && tool_calls.is_empty()
        && finish_reason.is_none()
    {
        Ok(None)
    } else {
        Ok(Some(SseParsedFrame {
            content,
            reasoning,
            usage,
            tool_calls,
            finish_reason,
        }))
    }
}

/// Legacy helper kept for existing unit tests.
#[cfg(test)]
fn parse_sse_data_line(line: &str) -> Result<Option<(String, String, Option<u64>)>, String> {
    Ok(parse_sse_event_line(line)?
        .map(|f| (f.content, f.reasoning, f.usage.map(|u| u.total_tokens))))
}

fn merge_tool_call_deltas(
    acc: &mut BTreeMap<usize, AiToolCallRequest>,
    deltas: Vec<SseToolCallDelta>,
) {
    for d in deltas {
        let entry = acc.entry(d.index).or_default();
        if let Some(id) = d.id {
            entry.id = id;
        }
        if let Some(name) = d.name {
            entry.name.push_str(&name);
        }
        if !d.arguments_chunk.is_empty() {
            entry.arguments.push_str(&d.arguments_chunk);
        }
    }
}

fn finalize_tool_calls(acc: BTreeMap<usize, AiToolCallRequest>) -> Vec<AiToolCallRequest> {
    acc.into_iter()
        .enumerate()
        .filter_map(|(pos, (_, mut call))| {
            if call.name.trim().is_empty() {
                return None;
            }
            if call.id.trim().is_empty() {
                call.id = format!("call_{}", pos + 1);
            }
            if call.arguments.trim().is_empty() {
                call.arguments = "{}".to_owned();
            }
            Some(call)
        })
        .collect()
}

/// Outcome of a single OpenAI chat completions round (streaming or non-streaming).
#[derive(Debug, Default)]
struct AiSingleRoundOutcome {
    content: String,
    reasoning: String,
    tool_calls: Vec<AiToolCallRequest>,
    finish_reason: Option<String>,
}

/// Parses a non-streaming OpenAI-compatible JSON completion body into
/// `(content, reasoning, usage, tool_calls, finish_reason)`.
#[allow(clippy::type_complexity)]
fn parse_non_streaming_chat_round(
    text: &str,
) -> Result<
    (
        String,
        String,
        Option<AiUsageReport>,
        Vec<AiToolCallRequest>,
        Option<String>,
    ),
    String,
> {
    let json: serde_json::Value = serde_json::from_str(text).map_err(|err| {
        format!(
            "解析 AI 响应 JSON 失败: {err}; 响应: {}",
            truncate_chars(text, 300)
        )
    })?;
    let usage = extract_usage_report(&json);
    let first_choice = json
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            format!(
                "AI 响应缺少 choices[0].message: {}",
                truncate_chars(text, 300)
            )
        })?;
    let finish_reason = first_choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let msg = first_choice.get("message").ok_or_else(|| {
        format!(
            "AI 响应缺少 choices[0].message: {}",
            truncate_chars(text, 300)
        )
    })?;
    let content = msg
        .get("content")
        .map(extract_text_from_value)
        .unwrap_or_default();
    let reasoning = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .map(extract_text_from_value)
        .unwrap_or_default();
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let func = item.get("function");
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            if name.is_empty() {
                continue;
            }
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{}", idx + 1));
            let arguments = func
                .and_then(|f| f.get("arguments"))
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other if !other.is_null() => other.to_string(),
                    _ => "{}".to_owned(),
                })
                .unwrap_or_else(|| "{}".to_owned());
            tool_calls.push(AiToolCallRequest {
                id,
                name,
                arguments,
            });
        }
    }
    if content.trim().is_empty() && reasoning.trim().is_empty() && tool_calls.is_empty() {
        return Err("AI 返回了空回复".to_owned());
    }
    Ok((
        content.trim().to_owned(),
        reasoning.trim().to_owned(),
        usage,
        tool_calls,
        finish_reason,
    ))
}

/// Legacy helper kept for existing unit tests.
#[cfg(test)]
fn parse_non_streaming_chat_json(text: &str) -> Result<(String, String, Option<u64>), String> {
    let (c, r, u, _, _) = parse_non_streaming_chat_round(text)?;
    Ok((c, r, u.map(|rep| rep.total_tokens)))
}

/// One base64 data-URL image attached to an outgoing AI chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiWireImage {
    pub data_url: String,
}

/// Outgoing OpenAI-compatible chat message (plain text or multimodal text + images).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiWireMessage {
    pub role: String,
    pub text: String,
    pub images: Vec<AiWireImage>,
}

impl AiWireMessage {
    pub fn to_json(&self) -> serde_json::Value {
        if self.images.is_empty() {
            return serde_json::json!({
                "role": self.role,
                "content": self.text,
            });
        }
        let mut parts: Vec<serde_json::Value> = Vec::with_capacity(self.images.len() + 1);
        if !self.text.trim().is_empty() {
            parts.push(serde_json::json!({
                "type": "text",
                "text": self.text,
            }));
        }
        for img in &self.images {
            parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": {
                    "url": img.data_url,
                },
            }));
        }
        serde_json::json!({
            "role": self.role,
            "content": parts,
        })
    }
}

const MAX_AI_NON_SSE_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Final outcome of a multi-round AI Agent execution turn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AiAgentLoopOutcome {
    hit_tool_round_limit: bool,
    truncated_by_length: bool,
    rounds_used: usize,
}

const ESTIMATED_WIRE_IMAGE_TOKENS: u64 = 1_000;

fn estimate_wire_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_bytes = 0u64;
    let mut non_ascii_chars = 0u64;
    for &b in text.as_bytes() {
        if b < 0x80 {
            ascii_bytes += 1;
        } else if b >= 0xC0 {
            non_ascii_chars += 1;
        }
    }
    let ascii_tok = ascii_bytes.div_ceil(4);
    let non_ascii_tok = (non_ascii_chars * 2).div_ceil(3);
    (ascii_tok + non_ascii_tok).max(1)
}

fn estimate_json_values_tokens(values: &[serde_json::Value]) -> u64 {
    values
        .iter()
        .map(|v| {
            let mut tok = 4u64;
            if let Some(content) = v.get("content") {
                if let Some(s) = content.as_str() {
                    tok += estimate_wire_text_tokens(s);
                } else if let Some(parts) = content.as_array() {
                    for part in parts {
                        match part.get("type").and_then(|t| t.as_str()) {
                            Some("image_url") => tok += ESTIMATED_WIRE_IMAGE_TOKENS,
                            Some("text") => {
                                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                                    tok += estimate_wire_text_tokens(t);
                                }
                            }
                            _ => {
                                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                                    tok += estimate_wire_text_tokens(t);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(tcs) = v.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    tok += 8;
                    if let Some(func) = tc.get("function") {
                        if let Some(name) = func.get("name").and_then(|n| n.as_str()) {
                            tok += estimate_wire_text_tokens(name);
                        }
                        if let Some(args) = func.get("arguments").and_then(|a| a.as_str()) {
                            tok += estimate_wire_text_tokens(args);
                        }
                    }
                }
            }
            tok
        })
        .sum()
}

fn extract_wire_message_summary_text(item: &serde_json::Value) -> String {
    match item.get("content") {
        Some(serde_json::Value::String(s)) => s.trim().to_owned(),
        Some(serde_json::Value::Array(parts)) => {
            let mut texts = Vec::new();
            let mut img_count = 0usize;
            for part in parts {
                match part.get("type").and_then(|t| t.as_str()) {
                    Some("image_url") => img_count += 1,
                    _ => {
                        if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                texts.push(trimmed);
                            }
                        }
                    }
                }
            }
            let mut out = texts.join(" ");
            if img_count > 0 {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&format!("[附 {img_count} 张图片]"));
            }
            out
        }
        _ => String::new(),
    }
}

fn build_local_wire_summary(slice: &[serde_json::Value]) -> String {
    let mut lines = vec![
        "## 对话与工具执行摘要（自动本地压缩）".to_owned(),
        format!("- 已压缩较早的 {} 条工具/对话记录。", slice.len()),
    ];
    let mut kept = 0usize;
    for item in slice {
        if kept >= 10 {
            break;
        }
        let role = item
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("message");
        let text = extract_wire_message_summary_text(item);
        if text.is_empty() {
            if let Some(tcs) = item.get("tool_calls").and_then(|v| v.as_array()) {
                let names: Vec<&str> = tcs
                    .iter()
                    .filter_map(|tc| tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()))
                    .collect();
                if !names.is_empty() {
                    lines.push(format!("- [{role}] 调用工具: {}", names.join(", ")));
                    kept += 1;
                }
            }
            continue;
        }
        let first_line = text.lines().next().unwrap_or(&text).trim();
        let snippet: String = first_line.chars().take(160).collect();
        lines.push(format!("- [{role}] {snippet}"));
        kept += 1;
    }
    lines.join("\n")
}

/// Pi-aligned default output token cap when `max_tokens == 0` (prevents OpenAI-compatible
/// gateways from falling back to a tiny `4096` limit that gets exhausted by reasoning tokens).
const DEFAULT_AI_AUTO_MAX_TOKENS: u64 = 32_768;
/// Generous streaming timeout per LLM round (aligned with Pi so deep reasoning never aborts at 90s).
const AI_CHAT_STREAM_TIMEOUT_SECS: u64 = 300;
/// Infinite retry backoff ladder (seconds): 1s, 3s, 5s, 10s, 15s, 30s, 1m, 2m, 3m, 3m, ...
pub const AI_RETRY_BACKOFF_SECS: &[u64] = &[1, 3, 5, 10, 15, 30, 60, 120, 180];

/// Returns the backoff delay in seconds for 1-based retry `attempt`, repeating `180s` (3m)
/// indefinitely once the tail of [`AI_RETRY_BACKOFF_SECS`] is reached.
pub fn ai_retry_backoff_secs(attempt: usize) -> u64 {
    let idx = attempt
        .saturating_sub(1)
        .min(AI_RETRY_BACKOFF_SECS.len() - 1);
    AI_RETRY_BACKOFF_SECS[idx]
}
/// Pi-aligned reserve token headroom for auto-compaction trigger (`contextWindow - reserveTokens`).
pub const PI_COMPACT_RESERVE_TOKENS: u64 = 16_384;
/// Pi-aligned verbatim tail token budget preserved untouched during compaction.
pub const PI_COMPACT_KEEP_RECENT_TOKENS: u64 = 20_000;

/// Token and message metrics reported when mid-loop Pi compaction completes.
#[derive(Debug, Clone, Copy, Default)]
pub struct InLoopCompactStats {
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub freed_tokens: u64,
    pub compacted_messages: usize,
}

#[derive(Debug, Clone)]
struct AiRoundPayloadOpts {
    include_tools: bool,
    include_stream_usage: bool,
    use_max_completion_tokens: bool,
    send_reasoning_effort: bool,
    send_temperature: bool,
    reasoning_effort_override: Option<String>,
    max_tokens_override: Option<u64>,
}

impl AiRoundPayloadOpts {
    fn for_agent_loop(include_tools: bool) -> Self {
        Self {
            include_tools,
            include_stream_usage: true,
            use_max_completion_tokens: false,
            send_reasoning_effort: true,
            send_temperature: true,
            reasoning_effort_override: None,
            max_tokens_override: None,
        }
    }

    fn for_compaction() -> Self {
        Self {
            include_tools: false,
            include_stream_usage: false,
            use_max_completion_tokens: false,
            send_reasoning_effort: false,
            send_temperature: false,
            reasoning_effort_override: None,
            max_tokens_override: None,
        }
    }
}

/// Computes the Pi-aligned output token budget for a single completion round:
/// - When `override` or `cfg.max_tokens > 0`: respects it while clamping to remaining context
///   window (`context_limit - prompt_tokens - 1024`) when `context_limit_tokens` is known.
/// - When `cfg.max_tokens == 0` (Auto): picks `DEFAULT_AI_AUTO_MAX_TOKENS` (32,768), clamped to
///   `min(context_limit / 3, remaining_context)` so gateways never default to 4,096.
fn compute_effective_max_tokens(
    cfg: &AiChatConfig,
    prompt_tokens: u64,
    override_tokens: Option<u64>,
) -> u64 {
    let base = override_tokens.unwrap_or(cfg.max_tokens);
    let desired = if base > 0 {
        base
    } else if let Some(ctx) = cfg.context_limit_tokens {
        DEFAULT_AI_AUTO_MAX_TOKENS.min((ctx / 3).max(4_096))
    } else {
        DEFAULT_AI_AUTO_MAX_TOKENS
    };
    if let Some(ctx) = cfg.context_limit_tokens {
        let safety_margin = 1_024u64;
        if prompt_tokens.saturating_add(desired) > ctx {
            let remaining = ctx.saturating_sub(prompt_tokens.saturating_add(safety_margin));
            return remaining.max(256);
        }
    }
    desired
}

/// Steps down `reasoning_effort` by one Pi thinking level when a round exhausts its entire output
/// budget on reasoning without producing visible content or tool calls.
fn step_down_reasoning_effort(current: &str) -> Option<&'static str> {
    match current.trim().to_ascii_lowercase().as_str() {
        "max" | "xhigh" => Some("high"),
        "high" => Some("medium"),
        "medium" => Some("low"),
        "low" => Some("minimal"),
        _ => None,
    }
}

fn looks_like_tools_unsupported_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("tool") || lower.contains("function")
}

fn looks_like_temperature_unsupported_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("temperature")
        && (lower.contains("unsupported")
            || lower.contains("not supported")
            || lower.contains("does not support")
            || lower.contains("not allowed")
            || lower.contains("invalid"))
}

fn looks_like_max_completion_tokens_required_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("max_completion_tokens")
        && (lower.contains("max_tokens") || lower.contains("unsupported"))
}

fn looks_like_stream_options_unsupported_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("stream_options") || lower.contains("include_usage")
}

fn looks_like_reasoning_effort_unsupported_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("reasoning_effort")
}

fn looks_like_max_tokens_too_large_400(status: u16, detail: &str) -> bool {
    if status != 400 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    (lower.contains("max_tokens") || lower.contains("max_completion_tokens"))
        && (lower.contains("maximum")
            || lower.contains("exceed")
            || lower.contains("too large")
            || lower.contains("at most")
            || lower.contains("range")
            || lower.contains("less than")
            || lower.contains("<="))
}

fn looks_like_empty_reasoning_exhaustion(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("spent on reasoning")
        || lower.contains("empty reply")
        || lower.contains("answered nothing")
        || lower.contains("未返回有效内容")
}

fn looks_like_context_overflow_400(status: u16, detail: &str) -> bool {
    if status != 400 && status != 413 {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("too many tokens")
        || lower.contains("context window")
        || lower.contains("exceeds the context")
}

/// Computes the Pi-aligned cut index `keep_start` inside `wire_messages` (keeping index `0` as the
/// system prompt and walking backward from the tail until accumulating `keep_recent_tokens`).
/// Never splits an `assistant(tool_calls)` message from its following `role: "tool"` results.
fn compute_pi_compaction_cut_index(
    wire_messages: &[serde_json::Value],
    keep_recent_tokens: u64,
    force: bool,
) -> Option<usize> {
    if wire_messages.len() <= 4 {
        return None;
    }
    let min_keep_tail = 2usize;
    let max_cut = wire_messages.len().saturating_sub(min_keep_tail);
    let mut keep_start = wire_messages.len();
    let mut acc_tokens = 0u64;
    for idx in (2..wire_messages.len()).rev() {
        let msg_tok = estimate_json_values_tokens(&wire_messages[idx..idx + 1]);
        if keep_start <= max_cut && acc_tokens.saturating_add(msg_tok) > keep_recent_tokens {
            break;
        }
        acc_tokens = acc_tokens.saturating_add(msg_tok);
        keep_start = idx;
    }
    keep_start = keep_start.min(max_cut);
    // On reactive HTTP 400/413 context overflow (`force == true`), our local token estimate may
    // undercount the provider's tokenizer, images, or tool schemas so the budget walk can reach
    // index 2 without exceeding `keep_recent_tokens`. Fall back to `max_cut` so compaction still
    // shrinks the earlier history instead of aborting.
    if force && keep_start <= 2 && max_cut > 2 {
        keep_start = max_cut;
    }
    // Never start the kept tail on a `role: "tool"` message — pull back to its owning assistant turn.
    while keep_start > 2
        && wire_messages
            .get(keep_start)
            .and_then(|v| v.get("role"))
            .and_then(|r| r.as_str())
            == Some("tool")
    {
        keep_start -= 1;
    }
    (keep_start > 2).then_some(keep_start)
}

/// Performs Pi-aligned in-loop context compaction over `wire_messages[1..keep_start]`, returning
/// `Some(InLoopCompactStats)` if compaction succeeded.
async fn compact_wire_messages_in_loop(
    wire_messages: &mut Vec<serde_json::Value>,
    cfg: &AiChatConfig,
    keep_recent_tokens: u64,
    force: bool,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
    cancel_rx: watch::Receiver<bool>,
) -> Option<InLoopCompactStats> {
    let keep_start = compute_pi_compaction_cut_index(wire_messages, keep_recent_tokens, force)?;
    let middle = &wire_messages[1..keep_start];
    let compacted_messages = middle.len();
    let before_tok = estimate_json_values_tokens(middle);
    let fallback = build_local_wire_summary(middle);
    let compact_prompt = vec![
        serde_json::json!({
            "role": "system",
            "content": "你是上下文压缩专家（对齐 Pi 架构）。请将较早的对话与工具记录压缩为结构化中文工作记忆，供后续对话无损续接。严格按以下 6 节输出 Markdown：\n## 目标\n## 约束与偏好\n## 进展\n- 已完成\n- 进行中\n- 阻塞项\n## 关键决策\n## 下一步\n## 关键上下文与文件（列出已读取与已修改的文件/插件路径及关键发现）\n只保留事实，禁止编造。",
        }),
        serde_json::json!({
            "role": "user",
            "content": format!("请压缩以下较早的对话与工具记录：\n\n{}", fallback),
        }),
    ];
    let mut compact_cfg = cfg.clone();
    compact_cfg.reasoning_effort.clear();
    if compact_cfg.max_tokens == 0 || compact_cfg.max_tokens > 2048 {
        compact_cfg.max_tokens = 2048;
    }
    let mut noop_delta = |_: String, _: String, _: f32| {};
    let mut noop_usage = |_: AiUsageReport| {};
    let compact_opts = AiRoundPayloadOpts::for_compaction();
    let summary = match send_ai_chat_round_async(
        &compact_cfg,
        &compact_prompt,
        &compact_opts,
        &[],
        0,
        upstream_rules,
        cancel_rx,
        &mut noop_delta,
        &mut noop_usage,
    )
    .await
    {
        Ok(o) if !o.content.trim().is_empty() => o.content.trim().to_owned(),
        _ => fallback,
    };
    let summary_msg = serde_json::json!({
        "role": "system",
        "content": format!("[自动压缩的较早对话与工具执行摘要]\n\n{summary}"),
    });
    let after_tok = estimate_json_values_tokens(std::slice::from_ref(&summary_msg));
    let freed = before_tok.saturating_sub(after_tok);
    let mut next_wire = Vec::with_capacity(wire_messages.len() - middle.len() + 1);
    next_wire.push(wire_messages[0].clone());
    next_wire.push(summary_msg);
    next_wire.extend_from_slice(&wire_messages[keep_start..]);
    *wire_messages = next_wire;
    Some(InLoopCompactStats {
        tokens_before: before_tok,
        tokens_after: after_tok,
        freed_tokens: freed,
        compacted_messages,
    })
}

fn looks_like_non_retryable_local_error(status: Option<u16>, detail: &str) -> bool {
    status.is_none()
        && (detail.starts_with("AI 接口地址")
            || detail.starts_with("API Key 包含非法")
            || detail.starts_with("序列化 AI 请求失败"))
}

#[cfg(test)]
fn looks_like_transient_retryable_error(status: Option<u16>, detail: &str) -> bool {
    if let Some(code) = status {
        return matches!(code, 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529);
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("connection closed")
        || lower.contains("overloaded")
        || lower.contains("rate limit")
        || lower.contains("reply ended")
        || lower.contains("before it was complete")
        || lower.contains("incomplete")
        || lower.contains("bad gateway")
        || lower.contains("unavailable")
        || lower.contains("temporarily")
}

async fn cancellable_retry_sleep(
    delay: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    retry_now_rx: &mut watch::Receiver<u64>,
) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => !*cancel_rx.borrow(),
        res = retry_now_rx.changed() => {
            if res.is_ok() {
                !*cancel_rx.borrow()
            } else {
                tokio::time::sleep(delay).await;
                !*cancel_rx.borrow()
            }
        }
        _ = async {
            while !*cancel_rx.borrow() {
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => false,
    }
}

fn merge_round_usage(acc: &mut Option<AiUsageReport>, incoming: AiUsageReport) {
    match acc {
        None => *acc = Some(incoming),
        Some(prev) => {
            if incoming.prompt_tokens.is_some() {
                prev.prompt_tokens = incoming.prompt_tokens;
            }
            if incoming.completion_tokens.is_some() {
                prev.completion_tokens = incoming.completion_tokens;
            }
            if incoming.cached_prompt_tokens.is_some() {
                prev.cached_prompt_tokens = incoming.cached_prompt_tokens;
            }
            if incoming.cache_write_tokens.is_some() {
                prev.cache_write_tokens = incoming.cache_write_tokens;
            }
            let sum = prev
                .prompt_tokens
                .unwrap_or(0)
                .saturating_add(prev.completion_tokens.unwrap_or(0));
            prev.total_tokens = prev.total_tokens.max(incoming.total_tokens).max(sum);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_ai_chat_round_async<F, U>(
    cfg: &AiChatConfig,
    message_values: &[serde_json::Value],
    opts: &AiRoundPayloadOpts,
    extra_tools: &[serde_json::Value],
    prompt_tokens_hint: u64,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
    cancel_rx: watch::Receiver<bool>,
    on_delta: &mut F,
    on_usage: &mut U,
) -> Result<AiSingleRoundOutcome, (bool, Option<u16>, String)>
where
    F: FnMut(String, String, f32),
    U: FnMut(AiUsageReport),
{
    let (target, endpoint, host_header) =
        parse_ai_endpoint(&cfg.base_url).map_err(|e| (false, None, e))?;
    let mut payload = serde_json::json!({
        "model": if cfg.model.trim().is_empty() { "gpt-4.1-mini" } else { cfg.model.trim() },
        "messages": message_values,
        "stream": true,
    });
    if opts.include_stream_usage {
        payload["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    if opts.include_tools || !extra_tools.is_empty() {
        let mut all_tools = Vec::new();
        if opts.include_tools
            && let Some(arr) = ai_tools::tool_definitions_json_ref().as_array()
        {
            all_tools.extend(arr.iter().cloned());
        }
        all_tools.extend(extra_tools.iter().cloned());
        if !all_tools.is_empty() {
            payload["tools"] = serde_json::Value::Array(all_tools);
            payload["tool_choice"] = serde_json::json!("auto");
        }
    }
    let eff_max_tokens =
        compute_effective_max_tokens(cfg, prompt_tokens_hint, opts.max_tokens_override);
    if eff_max_tokens > 0 {
        let key = if opts.use_max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        payload[key] = serde_json::json!(eff_max_tokens);
    }
    if opts.send_temperature
        && let Some(temp) = cfg.temperature
        && temp.is_finite()
        && (0.0..=2.0).contains(&temp)
    {
        payload["temperature"] = serde_json::json!(temp);
    }
    if opts.send_reasoning_effort {
        let effort = opts
            .reasoning_effort_override
            .as_deref()
            .unwrap_or(cfg.reasoning_effort.as_str())
            .trim();
        if !effort.is_empty() && effort != "none" {
            payload["reasoning_effort"] = serde_json::json!(effort);
        }
    }
    let body = serde_json::to_string(&payload)
        .map_err(|err| (false, None, format!("序列化 AI 请求失败: {err}")))?;

    let api_key = cfg.api_key.trim();
    if api_key.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err((false, None, "API Key 包含非法换行或控制字符".to_owned()));
    }
    let mut raw = format!(
        "POST {endpoint} HTTP/1.1\r\nHost: {host_header}\r\nAccept: text/event-stream, application/json\r\nContent-Type: application/json\r\nConnection: close\r\n"
    );
    if !api_key.is_empty() {
        raw.push_str(&format!("Authorization: Bearer {api_key}\r\n"));
    }
    raw.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));

    let mut decoder = SseLineDecoder::default();
    let mut buffered_non_sse: Vec<u8> = Vec::new();
    let mut is_sse_mode = false;
    let mut saw_any_delta = false;
    let mut stream_err: Option<String> = None;
    let mut non_sse_overflow = false;
    let mut round_content = String::new();
    let mut round_reasoning = String::new();
    let mut tool_acc: BTreeMap<usize, AiToolCallRequest> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut latest_round_usage: Option<AiUsageReport> = None;

    // Bridge external `cancel_rx` with a local abort signal so an oversized non-SSE payload
    // (> 16 MiB) aborts immediately without buffering unbounded memory.
    let (local_cancel_tx, local_cancel_rx) = watch::channel(*cancel_rx.borrow());
    let mut ext_cancel_watch = cancel_rx.clone();
    let fwd_tx = local_cancel_tx.clone();
    let cancel_bridge = tokio::spawn(async move {
        while !*ext_cancel_watch.borrow() {
            if ext_cancel_watch.changed().await.is_err() {
                break;
            }
        }
        if *ext_cancel_watch.borrow() {
            let _ = fwd_tx.send(true);
        }
    });

    let stream_result = send_raw_request_streaming(
        &target,
        raw.as_bytes(),
        SendOptions {
            timeout: Duration::from_secs(AI_CHAT_STREAM_TIMEOUT_SECS),
            strict_tls: true,
            upstream_rules,
        },
        local_cancel_rx,
        |hdr, chunk| {
            let ct_is_sse = hdr
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
            if (200..300).contains(&hdr.status_code) && ct_is_sse && hdr.content_encoding.is_none() {
                is_sse_mode = true;
                for line in decoder.push_bytes(chunk) {
                    match parse_sse_event_line(&line) {
                        Ok(Some(frame)) => {
                            if let Some(usage) = frame.usage {
                                merge_round_usage(&mut latest_round_usage, usage);
                            }
                            if let Some(fr) = frame.finish_reason {
                                finish_reason = Some(fr);
                            }
                            let tool_est = if !frame.tool_calls.is_empty() {
                                saw_any_delta = true;
                                let est = estimate_tool_deltas_tokens(&frame.tool_calls);
                                merge_tool_call_deltas(&mut tool_acc, frame.tool_calls);
                                est
                            } else {
                                0.0
                            };
                            if !frame.content.is_empty()
                                || !frame.reasoning.is_empty()
                                || tool_est > 0.0
                            {
                                saw_any_delta = true;
                                round_content.push_str(&frame.content);
                                round_reasoning.push_str(&frame.reasoning);
                                on_delta(frame.content, frame.reasoning, tool_est);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            if stream_err.is_none() {
                                stream_err = Some(err);
                            }
                        }
                    }
                }
            } else if !non_sse_overflow {
                if buffered_non_sse.len().saturating_add(chunk.len()) > MAX_AI_NON_SSE_BODY_BYTES {
                    non_sse_overflow = true;
                    buffered_non_sse.clear();
                    let _ = local_cancel_tx.send(true);
                } else {
                    buffered_non_sse.extend_from_slice(chunk);
                }
            }
        },
    )
    .await;
    cancel_bridge.abort();

    if non_sse_overflow {
        return Err((
            false,
            None,
            format!(
                "AI 非流式响应体超过 {} MiB 上限，已中止接收",
                MAX_AI_NON_SSE_BODY_BYTES / (1024 * 1024)
            ),
        ));
    }

    let header = stream_result.map_err(|err| match err {
        RepeaterError::Cancelled => (true, None, String::new()),
        other => (false, None, format!("AI 请求失败: {other}")),
    })?;

    if let Some(err) = stream_err {
        return Err((false, None, err));
    }

    if !(200..300).contains(&header.status_code) {
        let decoded = if header.content_encoding.is_some() {
            decompress_body(&buffered_non_sse, header.content_encoding.as_deref())
                .unwrap_or(buffered_non_sse)
        } else {
            buffered_non_sse
        };
        let text = String::from_utf8_lossy(&decoded);
        let detail = json_error_detail(&text).trim().to_owned();
        return Err((
            false,
            Some(header.status_code),
            format!("AI 接口返回 HTTP {}: {detail}", header.status_code),
        ));
    }

    if is_sse_mode {
        if let Some(last_line) = decoder.finish() {
            match parse_sse_event_line(&last_line) {
                Ok(Some(frame)) => {
                    if let Some(usage) = frame.usage {
                        merge_round_usage(&mut latest_round_usage, usage);
                    }
                    if let Some(fr) = frame.finish_reason {
                        finish_reason = Some(fr);
                    }
                    let tool_est = if !frame.tool_calls.is_empty() {
                        saw_any_delta = true;
                        let est = estimate_tool_deltas_tokens(&frame.tool_calls);
                        merge_tool_call_deltas(&mut tool_acc, frame.tool_calls);
                        est
                    } else {
                        0.0
                    };
                    if !frame.content.is_empty() || !frame.reasoning.is_empty() || tool_est > 0.0 {
                        saw_any_delta = true;
                        round_content.push_str(&frame.content);
                        round_reasoning.push_str(&frame.reasoning);
                        on_delta(frame.content, frame.reasoning, tool_est);
                    }
                }
                Ok(None) => {}
                Err(err) => return Err((false, None, err)),
            }
        }
        let tool_calls = finalize_tool_calls(tool_acc);
        if !saw_any_delta && tool_calls.is_empty() {
            return Err((false, None, "AI 流式接口未返回有效内容".to_owned()));
        }
        if let Some(usage) = latest_round_usage.take() {
            on_usage(usage);
        }
        return Ok(AiSingleRoundOutcome {
            content: round_content,
            reasoning: round_reasoning,
            tool_calls,
            finish_reason,
        });
    }

    // Fallback: upstream ignored `"stream": true` and returned a plain JSON body (or compressed SSE).
    let decoded = if header.content_encoding.is_some() {
        decompress_body(&buffered_non_sse, header.content_encoding.as_deref())
            .unwrap_or(buffered_non_sse)
    } else {
        buffered_non_sse
    };
    let text = String::from_utf8_lossy(&decoded);
    if text.trim_start().starts_with("data:") {
        let mut any = false;
        for line in text.lines() {
            match parse_sse_event_line(line) {
                Ok(Some(frame)) => {
                    if let Some(usage) = frame.usage {
                        merge_round_usage(&mut latest_round_usage, usage);
                    }
                    if let Some(fr) = frame.finish_reason {
                        finish_reason = Some(fr);
                    }
                    let tool_est = if !frame.tool_calls.is_empty() {
                        any = true;
                        let est = estimate_tool_deltas_tokens(&frame.tool_calls);
                        merge_tool_call_deltas(&mut tool_acc, frame.tool_calls);
                        est
                    } else {
                        0.0
                    };
                    if !frame.content.is_empty() || !frame.reasoning.is_empty() || tool_est > 0.0 {
                        any = true;
                        round_content.push_str(&frame.content);
                        round_reasoning.push_str(&frame.reasoning);
                        on_delta(frame.content, frame.reasoning, tool_est);
                    }
                }
                Ok(None) => {}
                Err(err) => return Err((false, None, err)),
            }
        }
        let tool_calls = finalize_tool_calls(tool_acc);
        if any || !tool_calls.is_empty() {
            if let Some(usage) = latest_round_usage.take() {
                on_usage(usage);
            }
            return Ok(AiSingleRoundOutcome {
                content: round_content,
                reasoning: round_reasoning,
                tool_calls,
                finish_reason,
            });
        }
    }
    let (content, reasoning, usage, tool_calls, non_sse_finish) =
        parse_non_streaming_chat_round(&text).map_err(|err| (false, None, err))?;
    if let Some(usage) = usage {
        on_usage(usage);
    }
    if !content.is_empty() || !reasoning.is_empty() {
        on_delta(content.clone(), reasoning.clone(), 0.0);
    }
    Ok(AiSingleRoundOutcome {
        content,
        reasoning,
        tool_calls,
        finish_reason: non_sse_finish.or(finish_reason),
    })
}

#[allow(clippy::too_many_arguments)]
async fn send_ai_chat_agent_loop_async<F, U, T, M, C, R>(
    cfg: &AiChatConfig,
    messages: &[AiWireMessage],
    workspace_ctx: Option<AiWorkspaceContext>,
    mcp_manager: Option<Arc<McpManager>>,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
    cancel_rx: watch::Receiver<bool>,
    retry_now_rx: watch::Receiver<u64>,
    mut on_delta: F,
    mut on_usage: U,
    mut on_tool: T,
    mut on_mutated: M,
    mut on_in_loop_compact: C,
    mut on_retrying: R,
) -> Result<AiAgentLoopOutcome, (bool, String)>
where
    F: FnMut(String, String, f32),
    U: FnMut(AiUsageReport),
    T: FnMut(String, String, String, String, String, bool, bool),
    M: FnMut(PathBuf),
    C: FnMut(InLoopCompactStats),
    R: FnMut(usize, u64, String),
{
    let mcp_tools: Vec<serde_json::Value> = if let Some(ref mgr) = mcp_manager {
        mgr.openai_tool_definitions().await
    } else {
        Vec::new()
    };
    let mut wire_messages: Vec<serde_json::Value> =
        messages.iter().map(AiWireMessage::to_json).collect();
    let mut payload_opts =
        AiRoundPayloadOpts::for_agent_loop(workspace_ctx.is_some() || !mcp_tools.is_empty());
    let mut emitted_content_before = false;
    // Pi-aligned default: `0` means unlimited tool rounds (runs until the model finishes
    // naturally or the user cancels). Any positive value acts as an optional safety cap.
    let max_rounds: Option<usize> = (cfg.max_tool_rounds > 0).then(|| cfg.max_tool_rounds.min(1000));
    let mut last_reported_tokens: Option<u64> = None;
    let mut round = 0usize;

    loop {
        if let Some(cap) = max_rounds
            && round >= cap
        {
            return Ok(AiAgentLoopOutcome {
                hit_tool_round_limit: true,
                truncated_by_length: false,
                rounds_used: cap,
            });
        }
        if *cancel_rx.borrow() {
            return Err((true, String::new()));
        }
        payload_opts.reasoning_effort_override = None;
        let mut round_opts = payload_opts.clone();
        let mut retry_attempt = 0usize;
        let mut compat_negotiations = 0usize;
        let mut overflow_compactions = 0usize;
        let mut cancel_watch = cancel_rx.clone();
        let mut retry_now_watch = retry_now_rx.clone();

        let outcome = loop {
            let prompt_tokens_hint = last_reported_tokens
                .unwrap_or_else(|| estimate_json_values_tokens(&wire_messages));
            let mut need_separator = emitted_content_before;
            let mut emitted_content_this_attempt = false;
            let mut wrapped_delta = |content: String, reasoning: String, tool_est: f32| {
                let out_content = if !content.is_empty() && need_separator {
                    need_separator = false;
                    format!("\n\n{content}")
                } else {
                    content
                };
                if !out_content.is_empty() {
                    emitted_content_this_attempt = true;
                    emitted_content_before = true;
                }
                on_delta(out_content, reasoning, tool_est);
            };
            let mut wrapped_usage = |usage: AiUsageReport| {
                if usage.total_tokens > 0 {
                    last_reported_tokens = Some(usage.total_tokens);
                }
                on_usage(usage);
            };

            let round_res = send_ai_chat_round_async(
                cfg,
                &wire_messages,
                &round_opts,
                &mcp_tools,
                prompt_tokens_hint,
                upstream_rules.clone(),
                cancel_rx.clone(),
                &mut wrapped_delta,
                &mut wrapped_usage,
            )
            .await;

            match round_res {
                Ok(o) => {
                    // Pi-style recovery: if the model spent the entire output budget on reasoning
                    // and emitted neither content nor tool calls, bump output budget + step down
                    // reasoning effort one notch and retry with the infinite backoff ladder.
                    if o.content.trim().is_empty() && o.tool_calls.is_empty() {
                        retry_attempt = retry_attempt.saturating_add(1);
                        let delay_secs = ai_retry_backoff_secs(retry_attempt);
                        let cur_max = compute_effective_max_tokens(
                            cfg,
                            prompt_tokens_hint,
                            round_opts.max_tokens_override,
                        );
                        round_opts.max_tokens_override =
                            Some(cur_max.saturating_mul(2).clamp(32_768, 65_536));
                        let cur_eff = round_opts
                            .reasoning_effort_override
                            .as_deref()
                            .unwrap_or(cfg.reasoning_effort.as_str());
                        if let Some(lower) = step_down_reasoning_effort(cur_eff) {
                            round_opts.reasoning_effort_override = Some(lower.to_owned());
                        }
                        on_retrying(
                            retry_attempt,
                            delay_secs,
                            "模型返回空回复（输出预算可能被思考耗尽），已自动调优预算准备重试".to_owned(),
                        );
                        if !cancellable_retry_sleep(
                            Duration::from_secs(delay_secs),
                            &mut cancel_watch,
                            &mut retry_now_watch,
                        )
                        .await
                        {
                            return Err((true, String::new()));
                        }
                        continue;
                    }
                    break o;
                }
                Err((true, _, _)) => return Err((true, String::new())),
                Err((false, Some(status), msg))
                    if overflow_compactions < 2 && looks_like_context_overflow_400(status, &msg) =>
                {
                    // Pi-style overflow auto-compaction: shrink middle turns and retry immediately!
                    overflow_compactions += 1;
                    let keep_budget = if overflow_compactions == 1 {
                        PI_COMPACT_KEEP_RECENT_TOKENS
                    } else {
                        6_000
                    };
                    if let Some(stats) = compact_wire_messages_in_loop(
                        &mut wire_messages,
                        cfg,
                        keep_budget,
                        true,
                        upstream_rules.clone(),
                        cancel_rx.clone(),
                    )
                    .await
                    {
                        last_reported_tokens = None;
                        on_in_loop_compact(stats);
                        continue;
                    }
                    return Err((false, msg));
                }
                Err((false, Some(status), msg)) if compat_negotiations < 4 => {
                    // Pi-style automatic provider compatibility negotiation on HTTP 400.
                    let mut adapted = false;
                    if !round_opts.use_max_completion_tokens
                        && looks_like_max_completion_tokens_required_400(status, &msg)
                    {
                        round_opts.use_max_completion_tokens = true;
                        payload_opts.use_max_completion_tokens = true;
                        adapted = true;
                    } else if round_opts.include_stream_usage
                        && looks_like_stream_options_unsupported_400(status, &msg)
                    {
                        round_opts.include_stream_usage = false;
                        payload_opts.include_stream_usage = false;
                        adapted = true;
                    } else if round_opts.send_reasoning_effort
                        && looks_like_reasoning_effort_unsupported_400(status, &msg)
                    {
                        round_opts.send_reasoning_effort = false;
                        payload_opts.send_reasoning_effort = false;
                        adapted = true;
                    } else if round_opts.send_temperature
                        && cfg.temperature.is_some()
                        && looks_like_temperature_unsupported_400(status, &msg)
                    {
                        round_opts.send_temperature = false;
                        payload_opts.send_temperature = false;
                        adapted = true;
                    } else if round == 0
                        && round_opts.include_tools
                        && looks_like_tools_unsupported_400(status, &msg)
                    {
                        round_opts.include_tools = false;
                        payload_opts.include_tools = false;
                        adapted = true;
                    } else if looks_like_max_tokens_too_large_400(status, &msg) {
                        let cur = compute_effective_max_tokens(
                            cfg,
                            prompt_tokens_hint,
                            round_opts.max_tokens_override,
                        );
                        if cur > 4_096 {
                            let halved = (cur / 2).max(4_096);
                            round_opts.max_tokens_override = Some(halved);
                            payload_opts.max_tokens_override = Some(halved);
                            adapted = true;
                        }
                    }
                    if adapted {
                        compat_negotiations += 1;
                        continue;
                    }
                    // Infinite backoff retry for remote HTTP errors: report error & sleep on
                    // 1s, 3s, 5s, 10s, 15s, 30s, 1m, 2m, 3m, 3m, ... until success or user cancel.
                    retry_attempt = retry_attempt.saturating_add(1);
                    let delay_secs = ai_retry_backoff_secs(retry_attempt);
                    if looks_like_empty_reasoning_exhaustion(&msg) {
                        let cur_max = compute_effective_max_tokens(
                            cfg,
                            prompt_tokens_hint,
                            round_opts.max_tokens_override,
                        );
                        round_opts.max_tokens_override =
                            Some(cur_max.saturating_mul(2).clamp(32_768, 65_536));
                        let cur_eff = round_opts
                            .reasoning_effort_override
                            .as_deref()
                            .unwrap_or(cfg.reasoning_effort.as_str());
                        if let Some(lower) = step_down_reasoning_effort(cur_eff) {
                            round_opts.reasoning_effort_override = Some(lower.to_owned());
                        }
                    }
                    if emitted_content_this_attempt {
                        emitted_content_before = true;
                    }
                    on_retrying(retry_attempt, delay_secs, msg);
                    if !cancellable_retry_sleep(
                        Duration::from_secs(delay_secs),
                        &mut cancel_watch,
                        &mut retry_now_watch,
                    )
                    .await
                    {
                        return Err((true, String::new()));
                    }
                    continue;
                }
                Err((false, status, msg)) => {
                    if looks_like_non_retryable_local_error(status, &msg) {
                        return Err((false, msg));
                    }
                    // Infinite backoff retry for all remote/stream/gateway errors (including
                    // mid-stream cutoffs such as "the reply ended before it was complete").
                    retry_attempt = retry_attempt.saturating_add(1);
                    let delay_secs = ai_retry_backoff_secs(retry_attempt);
                    if looks_like_empty_reasoning_exhaustion(&msg) {
                        let cur_max = compute_effective_max_tokens(
                            cfg,
                            prompt_tokens_hint,
                            round_opts.max_tokens_override,
                        );
                        round_opts.max_tokens_override =
                            Some(cur_max.saturating_mul(2).clamp(32_768, 65_536));
                        let cur_eff = round_opts
                            .reasoning_effort_override
                            .as_deref()
                            .unwrap_or(cfg.reasoning_effort.as_str());
                        if let Some(lower) = step_down_reasoning_effort(cur_eff) {
                            round_opts.reasoning_effort_override = Some(lower.to_owned());
                        }
                    }
                    if emitted_content_this_attempt {
                        emitted_content_before = true;
                    }
                    on_retrying(retry_attempt, delay_secs, msg);
                    if !cancellable_retry_sleep(
                        Duration::from_secs(delay_secs),
                        &mut cancel_watch,
                        &mut retry_now_watch,
                    )
                    .await
                    {
                        return Err((true, String::new()));
                    }
                    continue;
                }
            }
        };

        if outcome.tool_calls.is_empty() {
            return Ok(AiAgentLoopOutcome {
                hit_tool_round_limit: false,
                truncated_by_length: outcome.finish_reason.as_deref() == Some("length"),
                rounds_used: round + 1,
            });
        }
        if workspace_ctx.is_none() && mcp_manager.is_none() {
            return Ok(AiAgentLoopOutcome {
                hit_tool_round_limit: false,
                truncated_by_length: outcome.finish_reason.as_deref() == Some("length"),
                rounds_used: round + 1,
            });
        }

        let pre_round_wire_len = wire_messages.len();
        // Append assistant tool-call turn to conversation history for the next round,
        // preserving `reasoning_content` for DeepSeek / thinking models (aligned with Pi).
        let tc_json: Vec<serde_json::Value> = outcome
            .tool_calls
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "arguments": c.arguments,
                    }
                })
            })
            .collect();
        let mut assistant_turn = serde_json::json!({
            "role": "assistant",
            "content": if outcome.content.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(outcome.content.clone())
            },
            "tool_calls": tc_json,
        });
        if !outcome.reasoning.is_empty() {
            assistant_turn["reasoning_content"] = serde_json::Value::String(outcome.reasoning);
        }
        wire_messages.push(assistant_turn);

        // Pi-aligned truncated tool-call safety guard: when `finish_reason == "length"` cut off
        // tool call generation mid-JSON, NEVER execute partial writes/edits — return synthetic
        // error tool results so the model immediately retries cleanly with smaller chunks.
        if outcome.finish_reason.as_deref() == Some("length") {
            for call in outcome.tool_calls {
                let summary = ai_tools::summarize_tool_call(&call.name, &call.arguments);
                let err_msg = "Error: tool call arguments were truncated because the response hit max_tokens (finish_reason=length). This tool was NOT executed. Please retry with valid JSON or split large edits into smaller calls.";
                on_tool(
                    call.id.clone(),
                    call.name.clone(),
                    summary,
                    "输出达上限，参数被截断（未执行，将自动重试）".to_owned(),
                    err_msg.to_owned(),
                    false,
                    true,
                );
                wire_messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": err_msg,
                }));
            }
        } else {
            // Pi-aligned tool execution policy: execute contiguous read-only tool batches in
            // parallel (preserving deterministic output order), while running mutating/check
            // tools sequentially to keep edits and approval prompts ordered.
            let mut idx = 0usize;
            let total_calls = outcome.tool_calls.len();
            while idx < total_calls {
                if *cancel_rx.borrow() {
                    return Err((true, String::new()));
                }
                let batch_end = if ai_tools::is_read_only_tool(&outcome.tool_calls[idx].name) {
                    let mut end = idx + 1;
                    while end < total_calls
                        && ai_tools::is_read_only_tool(&outcome.tool_calls[end].name)
                    {
                        end += 1;
                    }
                    end
                } else {
                    idx + 1
                };
                let batch = &outcome.tool_calls[idx..batch_end];
                if batch.len() > 1
                    && let Some(ws_ctx) = workspace_ctx.as_ref()
                {
                    let mut handles = Vec::with_capacity(batch.len());
                    for call in batch {
                        let summary = ai_tools::summarize_tool_call(&call.name, &call.arguments);
                        on_tool(
                            call.id.clone(),
                            call.name.clone(),
                            summary.clone(),
                            String::new(),
                            String::new(),
                            true,
                            false,
                        );
                        let ctx_clone = ws_ctx.clone();
                        let name_clone = call.name.clone();
                        let args_clone = call.arguments.clone();
                        let handle = tokio::task::spawn_blocking(move || {
                            ai_tools::execute_tool(&ctx_clone, &name_clone, &args_clone)
                        });
                        handles.push((call, summary, handle));
                    }
                    let mut outcomes = Vec::with_capacity(handles.len());
                    let mut cancelled = false;
                    for (call, summary, mut handle) in handles {
                        if cancelled || *cancel_rx.borrow() {
                            handle.abort();
                            cancelled = true;
                            continue;
                        }
                        let mut c_watch = cancel_rx.clone();
                        let joined = tokio::select! {
                            res = &mut handle => Some(res),
                            _ = async {
                                while !*c_watch.borrow() {
                                    if c_watch.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => None,
                        };
                        let Some(join_res) = joined else {
                            handle.abort();
                            cancelled = true;
                            continue;
                        };
                        let tool_out = join_res.unwrap_or_else(|e| ai_tools::AiToolOutcome {
                            ok: false,
                            summary: summary.clone(),
                            output_preview: format!("工具执行异常: {e}"),
                            tool_result: format!("Error: tool execution panicked: {e}"),
                            mutated_path: None,
                        });
                        outcomes.push((call, tool_out));
                    }
                    if cancelled || *cancel_rx.borrow() {
                        return Err((true, String::new()));
                    }
                    for (call, tool_out) in outcomes {
                        let detail = tool_out.detail_preview();
                        if let Some(mutated) = tool_out.mutated_path {
                            on_mutated(mutated);
                        }
                        on_tool(
                            call.id.clone(),
                            call.name.clone(),
                            tool_out.summary,
                            tool_out.output_preview,
                            detail,
                            tool_out.ok,
                            true,
                        );
                        wire_messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": tool_out.tool_result,
                        }));
                    }
                } else {
                    let call = &batch[0];
                    let summary = ai_tools::summarize_tool_call(&call.name, &call.arguments);
                    on_tool(
                        call.id.clone(),
                        call.name.clone(),
                        summary.clone(),
                        String::new(),
                        String::new(),
                        true,
                        false,
                    );
                    let tool_out = if is_mcp_tool_name(&call.name) {
                        if let Some(ref mgr) = mcp_manager {
                            mgr.call_tool(
                                &call.name,
                                &call.arguments,
                                upstream_rules.clone(),
                                cancel_rx.clone(),
                            )
                            .await
                        } else {
                            ai_tools::AiToolOutcome {
                                ok: false,
                                summary: summary.clone(),
                                output_preview: "MCP 未启用".to_owned(),
                                tool_result: format!(
                                    "Error: MCP tool '{}' requested but MCP manager is unavailable.",
                                    call.name
                                ),
                                mutated_path: None,
                            }
                        }
                    } else if let Some(ws_ctx) = workspace_ctx.as_ref() {
                        let cancel_flag = Arc::new(AtomicBool::new(false));
                        let mut ctx_clone = ws_ctx.clone();
                        ctx_clone.cancel_flag = Some(Arc::clone(&cancel_flag));
                        let name_clone = call.name.clone();
                        let args_clone = call.arguments.clone();
                        let mut tool_handle = tokio::task::spawn_blocking(move || {
                            ai_tools::execute_tool(&ctx_clone, &name_clone, &args_clone)
                        });
                        let mut c_watch = cancel_rx.clone();
                        let tool_join = tokio::select! {
                            res = &mut tool_handle => Some(res),
                            _ = async {
                                while !*c_watch.borrow() {
                                    if c_watch.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => None,
                        };
                        let Some(join_res) = tool_join else {
                            cancel_flag.store(true, Ordering::Release);
                            tool_handle.abort();
                            return Err((true, String::new()));
                        };
                        if *cancel_rx.borrow() {
                            return Err((true, String::new()));
                        }
                        join_res.unwrap_or_else(|e| ai_tools::AiToolOutcome {
                            ok: false,
                            summary: summary.clone(),
                            output_preview: format!("工具执行异常: {e}"),
                            tool_result: format!("Error: tool execution panicked: {e}"),
                            mutated_path: None,
                        })
                    } else {
                        ai_tools::AiToolOutcome {
                            ok: false,
                            summary: summary.clone(),
                            output_preview: "当前未打开工作区".to_owned(),
                            tool_result: format!(
                                "Error: built-in workspace tool '{}' requires an open workspace.",
                                call.name
                            ),
                            mutated_path: None,
                        }
                    };
                    if *cancel_rx.borrow() {
                        return Err((true, String::new()));
                    }
                    let detail = tool_out.detail_preview();
                    if let Some(mutated) = tool_out.mutated_path {
                        on_mutated(mutated);
                    }
                    on_tool(
                        call.id.clone(),
                        call.name.clone(),
                        tool_out.summary,
                        tool_out.output_preview,
                        detail,
                        tool_out.ok,
                        true,
                    );
                    wire_messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": call.id,
                        "content": tool_out.tool_result,
                    }));
                }
                idx = batch_end;
            }
        }

        // Mid-loop Pi-aligned auto-compaction: triggers when context exceeds
        // `min(auto_compact_percent, context_limit - 16384)` and preserves the latest 20K tokens
        // verbatim so recent file reads and edits are never lost to amnesia.
        let has_more_rounds = max_rounds.is_none_or(|cap| round + 1 < cap);
        if has_more_rounds
            && cfg.auto_compact_percent > 0
            && wire_messages.len() > 4
        {
            let limit = cfg.context_limit_tokens.unwrap_or(128_000).max(1);
            let pct_threshold =
                limit.saturating_mul(u64::from(cfg.auto_compact_percent.min(95))) / 100;
            let reserve_threshold = limit.saturating_sub(PI_COMPACT_RESERVE_TOKENS).max(4_096);
            let threshold = pct_threshold.min(reserve_threshold);
            let added_this_round = estimate_json_values_tokens(&wire_messages[pre_round_wire_len..]);
            let current_tokens = match last_reported_tokens {
                Some(api_tok) => api_tok.saturating_add(added_this_round),
                None => estimate_json_values_tokens(&wire_messages),
            };
            if current_tokens >= threshold
                && let Some(stats) = compact_wire_messages_in_loop(
                    &mut wire_messages,
                    cfg,
                    PI_COMPACT_KEEP_RECENT_TOKENS,
                    false,
                    upstream_rules.clone(),
                    cancel_rx.clone(),
                )
                .await
            {
                last_reported_tokens = None;
                on_in_loop_compact(stats);
            }
        }
        round = round.saturating_add(1);
    }
}

async fn fetch_ai_models_async(
    cfg: &AiChatConfig,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
) -> Result<Vec<String>, String> {
    let (target, base_path, host_header) = parse_http_endpoint(&cfg.base_url, "AI 接口地址")?;
    let endpoint = ai_models_path(&base_path);
    let (status, text) = send_json_http(
        &target,
        "GET",
        &endpoint,
        &host_header,
        &cfg.api_key,
        None,
        30,
        upstream_rules,
    )
    .await
    .map_err(|err| format!("获取 AI 模型列表{err}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "AI 模型列表返回 HTTP {status}: {}",
            json_error_detail(&text).trim()
        ));
    }
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
        format!(
            "解析 AI 模型列表 JSON 失败: {err}; 响应: {}",
            truncate_chars(&text, 300)
        )
    })?;
    let entries = json
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| json.get("models").and_then(|v| v.as_array()))
        .or_else(|| json.as_array())
        .ok_or_else(|| {
            format!(
                "AI 模型列表响应缺少 data 数组: {}",
                truncate_chars(&text, 300)
            )
        })?;
    let mut models: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            entry.as_str().map(str::to_owned).or_else(|| {
                entry
                    .get("id")
                    .or_else(|| entry.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
        })
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    models.sort();
    models.dedup();
    if models.is_empty() {
        return Err("AI 模型列表为空".to_owned());
    }
    Ok(models)
}

fn value_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    value.and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
}

fn value_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    value.and_then(|v| v.as_f64())
}

fn value_string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn model_info_from_value(provider: &str, id: &str, model: &serde_json::Value) -> AiModelInfo {
    let mut reasoning_options: Vec<String> = Vec::new();
    if let Some(options) = model.get("reasoning_options").and_then(|v| v.as_array()) {
        for option in options {
            let kind = option.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !kind.is_empty() && kind != "effort" {
                continue;
            }
            for value in value_string_list(option.get("values")) {
                if !reasoning_options.contains(&value) {
                    reasoning_options.push(value);
                }
            }
        }
    }
    AiModelInfo {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: model
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_owned(),
        reasoning: model
            .get("reasoning")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        reasoning_options,
        temperature: model
            .get("temperature")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        tool_call: model
            .get("tool_call")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        limit_context: value_u64(model.get("limit").and_then(|v| v.get("context"))),
        limit_output: value_u64(model.get("limit").and_then(|v| v.get("output"))),
        cost_input: value_f64(model.get("cost").and_then(|v| v.get("input"))),
        cost_output: value_f64(model.get("cost").and_then(|v| v.get("output"))),
        modalities_input: value_string_list(
            model.get("modalities").and_then(|v| v.get("input")),
        ),
        modalities_output: value_string_list(
            model.get("modalities").and_then(|v| v.get("output")),
        ),
    }
}

/// Parses an explicit context window suffix such as `@500k`, `@128K`, `@1m`, or `@200000`
/// appended by local gateways (e.g. `grok/grok-4.5@500k`), returning `(stripped_id, context_limit)`.
fn split_explicit_context_suffix(model_id: &str) -> (&str, Option<u64>) {
    let Some((head, tail)) = model_id.rsplit_once('@') else {
        return (model_id, None);
    };
    let t = tail.trim().to_ascii_lowercase();
    if t.is_empty() || head.trim().is_empty() {
        return (model_id, None);
    }
    let parsed = if let Some(num) = t.strip_suffix('k') {
        num.parse::<f64>().ok().map(|v| (v * 1_000.0).round() as u64)
    } else if let Some(num) = t.strip_suffix('m') {
        num.parse::<f64>()
            .ok()
            .map(|v| (v * 1_000_000.0).round() as u64)
    } else {
        t.parse::<u64>().ok()
    };
    match parsed.filter(|&n| n >= 1000) {
        Some(limit) => (head.trim(), Some(limit)),
        None => (model_id, None),
    }
}

/// Strips `:tag` gateway suffixes (e.g. `:thinking`, `:free`, `:beta`) from a model id.
fn strip_colon_tag(model_id: &str) -> &str {
    match model_id.rsplit_once(':') {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) =>
        {
            head
        }
        _ => model_id,
    }
}

/// Normalizes a model identifier for fuzzy version matching (lowercase, dots/underscores → hyphens).
fn normalize_model_key(s: &str) -> String {
    s.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            '.' | '_' => '-',
            other => other,
        })
        .collect()
}

/// Strips trailing date/build/preview/latest tags (e.g. `-20250929`, `-2025-04-14`, `-0711`,
/// `-preview`, `-latest`, `-exp`, `-beta`, `-instruct`) from a normalized model key so dated
/// snapshots still match their canonical catalog entry.
fn strip_date_and_release_suffixes(norm: &str) -> String {
    let mut parts: Vec<&str> = norm.split('-').filter(|p| !p.is_empty()).collect();
    while parts.len() > 2 {
        let last = *parts.last().unwrap_or(&"");
        let is_release_tag = matches!(
            last,
            "preview" | "latest" | "exp" | "experimental" | "beta" | "alpha" | "instruct" | "chat"
        );
        let is_yyyymmdd = last.len() == 8 && last.bytes().all(|b| b.is_ascii_digit());
        let is_mmdd = last.len() == 4
            && last.bytes().all(|b| b.is_ascii_digit())
            && last.starts_with(['0', '1']);
        // `YYYY-MM-DD` at tail (3 segments)
        let is_iso_date_tail = parts.len() >= 5 && {
            let n = parts.len();
            let y = parts[n - 3];
            let m = parts[n - 2];
            let d = parts[n - 1];
            y.len() == 4
                && y.starts_with("20")
                && y.bytes().all(|b| b.is_ascii_digit())
                && m.len() == 2
                && m.bytes().all(|b| b.is_ascii_digit())
                && d.len() == 2
                && d.bytes().all(|b| b.is_ascii_digit())
        };
        if is_iso_date_tail {
            parts.truncate(parts.len() - 3);
            continue;
        }
        // `MM-DD` at tail (e.g. `gemini-2-5-pro-preview-06-05`)
        let is_mm_dd_tail = parts.len() >= 4 && {
            let n = parts.len();
            let m = parts[n - 2];
            let d = parts[n - 1];
            m.len() == 2
                && d.len() == 2
                && m.bytes().all(|b| b.is_ascii_digit())
                && d.bytes().all(|b| b.is_ascii_digit())
        };
        if is_mm_dd_tail {
            parts.truncate(parts.len() - 2);
            continue;
        }
        if is_release_tag || is_yyyymmdd || is_mmdd {
            parts.pop();
            continue;
        }
        break;
    }
    parts.join("-")
}

/// Built-in offline fallback metadata for mainstream LLM families so parameter recognition and
/// auto-fill still work reliably when `models.dev` is unreachable, slow, or lags behind a new
/// gateway/snapshot alias.
pub fn lookup_builtin_fallback_model_info(model_id: &str) -> Option<AiModelInfo> {
    let raw = model_id.trim();
    if raw.is_empty() {
        return None;
    }
    let (without_ctx, explicit_ctx) = split_explicit_context_suffix(raw);
    let clean = strip_colon_tag(without_ctx).trim();
    let leaf = clean.rsplit('/').next().unwrap_or(clean);
    let norm = normalize_model_key(leaf);
    let stem = strip_date_and_release_suffixes(&norm);

    let make = |provider: &str,
                name: &str,
                ctx: u64,
                out: u64,
                reasoning: bool,
                levels: &[&str],
                vision: bool|
     -> AiModelInfo {
        let mut modalities_input = vec!["text".to_owned()];
        if vision {
            modalities_input.push("image".to_owned());
        }
        AiModelInfo {
            provider: format!("{provider}（内置模型库）"),
            id: raw.to_owned(),
            name: name.to_owned(),
            reasoning,
            reasoning_options: levels.iter().map(|s| (*s).to_owned()).collect(),
            temperature: !reasoning,
            tool_call: true,
            limit_context: Some(explicit_ctx.unwrap_or(ctx)),
            limit_output: Some(out),
            cost_input: None,
            cost_output: None,
            modalities_input,
            modalities_output: vec!["text".to_owned()],
        }
    };

    // Anthropic Claude 4.x / 3.7 / 3.5
    if stem.starts_with("claude-opus-4-6")
        || stem.starts_with("claude-sonnet-4-6")
        || stem.starts_with("claude-opus-4-5")
        || stem.starts_with("claude-sonnet-4-5")
        || stem.starts_with("claude-opus-4")
        || stem.starts_with("claude-sonnet-4")
    {
        return Some(make(
            "Anthropic",
            leaf,
            200_000,
            64_000,
            true,
            &["low", "medium", "high", "max"],
            true,
        ));
    }
    if stem.starts_with("claude-haiku-4") || stem.starts_with("claude-3-7-sonnet") {
        return Some(make(
            "Anthropic",
            leaf,
            200_000,
            64_000,
            true,
            &["low", "medium", "high"],
            true,
        ));
    }
    if stem.starts_with("claude-3-5-") {
        return Some(make("Anthropic", leaf, 200_000, 8_192, false, &[], true));
    }

    // OpenAI GPT-5 / GPT-4.1 / GPT-4o / o3 / o4
    if stem.starts_with("gpt-5") {
        return Some(make(
            "OpenAI",
            leaf,
            400_000,
            128_000,
            true,
            &["minimal", "low", "medium", "high", "xhigh"],
            true,
        ));
    }
    if stem.starts_with("gpt-4-1") {
        return Some(make("OpenAI", leaf, 1_047_576, 32_768, false, &[], true));
    }
    if stem.starts_with("gpt-4o") {
        return Some(make("OpenAI", leaf, 128_000, 16_384, false, &[], true));
    }
    if stem.starts_with("o3") || stem.starts_with("o4-mini") || stem.starts_with("o1") {
        return Some(make(
            "OpenAI",
            leaf,
            200_000,
            100_000,
            true,
            &["low", "medium", "high"],
            true,
        ));
    }

    // Google Gemini 3 / 2.5 / 2.0
    if stem.starts_with("gemini-3") || stem.starts_with("gemini-2-5") {
        return Some(make(
            "Google",
            leaf,
            1_048_576,
            65_536,
            true,
            &["low", "medium", "high"],
            true,
        ));
    }
    if stem.starts_with("gemini-2-0") {
        return Some(make("Google", leaf, 1_048_576, 8_192, false, &[], true));
    }

    // DeepSeek V4 / V3 / R1 / Reasoner / Chat
    if stem.starts_with("deepseek-r1") || stem.starts_with("deepseek-reasoner") {
        return Some(make(
            "DeepSeek",
            leaf,
            128_000,
            64_000,
            true,
            &["low", "medium", "high"],
            false,
        ));
    }
    if stem.starts_with("deepseek-v4") {
        return Some(make(
            "DeepSeek",
            leaf,
            1_000_000,
            64_000,
            true,
            &["low", "medium", "high"],
            false,
        ));
    }
    if stem.starts_with("deepseek-v3") || stem.starts_with("deepseek-chat") {
        return Some(make("DeepSeek", leaf, 128_000, 8_192, false, &[], false));
    }

    // Qwen 3 / Qwen 2.5 / QwQ
    if stem.starts_with("qwen3-coder") || stem.starts_with("qwen3-") || stem == "qwen3" {
        let reasoning = !stem.contains("instruct") && !stem.contains("coder");
        return Some(make(
            "Qwen",
            leaf,
            262_144,
            65_536,
            reasoning,
            if reasoning { &["low", "medium", "high"] } else { &[] },
            stem.contains("vl"),
        ));
    }
    if stem.starts_with("qwq") {
        return Some(make(
            "Qwen",
            leaf,
            131_072,
            16_384,
            true,
            &["low", "medium", "high"],
            false,
        ));
    }
    if stem.starts_with("qwen2-5") || stem.starts_with("qwen-max") || stem.starts_with("qwen-plus")
    {
        return Some(make(
            "Qwen",
            leaf,
            131_072,
            8_192,
            false,
            &[],
            stem.contains("vl"),
        ));
    }

    // Zhipu GLM-4.5 / 4.6 / 4.7
    if stem.starts_with("glm-4-7") || stem.starts_with("glm-4-6") || stem.starts_with("glm-4-5") {
        return Some(make(
            "Zhipu",
            leaf,
            200_000,
            65_536,
            true,
            &["low", "medium", "high"],
            stem.contains("v"),
        ));
    }

    // Moonshot Kimi K2
    if stem.starts_with("kimi-k2") {
        let reasoning = stem.contains("thinking");
        return Some(make(
            "Moonshot",
            leaf,
            256_000,
            32_768,
            reasoning,
            if reasoning { &["low", "medium", "high"] } else { &[] },
            false,
        ));
    }

    // xAI Grok 3 / 4
    if stem.starts_with("grok-4") || stem.starts_with("grok-3") {
        return Some(make(
            "xAI",
            leaf,
            256_000,
            32_768,
            true,
            &["low", "medium", "high"],
            true,
        ));
    }

    None
}

/// Maps common gateway vendor prefixes (e.g. `grok` → `xai`, `gemini` → `google`) to models.dev
/// provider ids so routed models prefer their canonical provider entry.
fn vendor_prefix_matches_provider(prefix: &str, provider_key: &str, provider_name: &str) -> bool {
    let p = prefix.to_ascii_lowercase();
    let pk = provider_key.to_ascii_lowercase();
    let pn = provider_name.to_ascii_lowercase();
    if p == pk || pn.contains(&p) {
        return true;
    }
    matches!(
        (p.as_str(), pk.as_str()),
        ("grok", "xai")
            | ("gemini", "google")
            | ("claude", "anthropic")
            | ("gpt", "openai")
            | ("o1" | "o3" | "o4", "openai")
            | ("glm", "zhipuai" | "zai")
            | ("kimi", "moonshotai")
            | ("qwen", "alibaba" | "qwen")
    )
}

/// Scores how well a models.dev provider corresponds to the configured `base_url` host:
/// `3` = provider `api` host matches exactly, `2` = provider id / name appears as a host label
/// (covers providers like `openai` that omit `api` in the catalog), `0` = no signal.
fn provider_host_score(provider_key: &str, provider: &serde_json::Value, base_host: &str) -> u8 {
    if let Some(api) = provider.get("api").and_then(|v| v.as_str())
        && let Ok((target, _, _)) = parse_http_endpoint(api, "provider api")
    {
        let api_host = target.host.trim_matches(['[', ']']).to_ascii_lowercase();
        if api_host == base_host {
            return 3;
        }
    }
    let id_lower = provider_key.to_ascii_lowercase();
    if !id_lower.is_empty()
        && (base_host == id_lower
            || base_host.split('.').any(|label| label == id_lower)
            || base_host.contains(&id_lower))
    {
        return 2;
    }
    if let Some(name) = provider.get("name").and_then(|v| v.as_str()) {
        let name_lower: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .flat_map(|c| c.to_lowercase())
            .collect();
        if !name_lower.is_empty() && base_host.contains(&name_lower) {
            return 2;
        }
    }
    0
}

/// Matches `model_id` inside the models.dev catalog, supporting:
/// - direct / `canonical_model_id` match
/// - gateway prefix stripping (`auto/deepseek-v4.1-flash`, `commandcode/deepseek/...`, `grok/...`)
/// - `@500k` / `@1m` explicit context overrides and `:thinking` / `:free` tag suffixes
/// - provider preference by `base_url` host and model vendor prefix
fn match_models_dev_model(
    catalog: &serde_json::Value,
    base_url: &str,
    model_id: &str,
) -> Option<AiModelInfo> {
    let raw_model = model_id.trim();
    if raw_model.is_empty() {
        return None;
    }
    let (without_ctx, explicit_ctx) = split_explicit_context_suffix(raw_model);
    let clean_id = strip_colon_tag(without_ctx).trim();
    let segments: Vec<&str> = clean_id.split('/').filter(|s| !s.is_empty()).collect();
    let leaf = segments.last().copied().unwrap_or(clean_id);
    let last_two = if segments.len() >= 2 {
        Some(format!(
            "{}/{}",
            segments[segments.len() - 2],
            segments[segments.len() - 1]
        ))
    } else {
        None
    };
    let leaf_lower = leaf.to_ascii_lowercase();
    let leaf_norm = normalize_model_key(leaf);
    let leaf_stem = strip_date_and_release_suffixes(&leaf_norm);

    let base_host = parse_http_endpoint(base_url, "AI 接口地址")
        .ok()
        .map(|(target, _, _)| target.host.trim_matches(['[', ']']).to_ascii_lowercase());
    let providers = catalog.as_object()?;
    let mut best: Option<(u16, AiModelInfo)> = None;

    for (provider_key, provider) in providers {
        let provider_name = provider
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(provider_key.as_str());
        let host_score = u16::from(
            base_host
                .as_deref()
                .map_or(0, |host| provider_host_score(provider_key, provider, host)),
        );
        let vendor_bonus: u16 = if segments
            .iter()
            .take(segments.len().saturating_sub(1))
            .any(|seg| vendor_prefix_matches_provider(seg, provider_key, provider_name))
            || leaf
                .split('-')
                .next()
                .is_some_and(|head| vendor_prefix_matches_provider(head, provider_key, provider_name))
        {
            2
        } else {
            0
        };
        let Some(models) = provider.get("models").and_then(|v| v.as_object()) else {
            continue;
        };

        // Rank match quality (higher is better):
        // 60 = exact raw id, 55 = exact clean id, 50 = last-two `vendor/model` exact,
        // 45 = leaf exact / canonical exact, 35 = catalog leaf exact (e.g. `deepseek/foo` vs `auto/foo`),
        // 25 = normalized leaf (`4.5` vs `4-5`)
        let matched: Option<(u16, &str, &serde_json::Value)> =
            if let Some(meta) = models.get(raw_model) {
                Some((60, raw_model, meta))
            } else if clean_id != raw_model
                && let Some(meta) = models.get(clean_id)
            {
                Some((55, clean_id, meta))
            } else if let Some(ref two) = last_two
                && let Some(meta) = models.get(two.as_str())
            {
                Some((50, two.as_str(), meta))
            } else if let Some(meta) = models.get(leaf) {
                Some((45, leaf, meta))
            } else {
                let mut fallback: Option<(u16, &str, &serde_json::Value)> = None;
                for (key, meta) in models {
                    let canonical = meta
                        .get("canonical_model_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let key_leaf = key.rsplit('/').next().unwrap_or(key);
                    let canon_leaf = canonical.rsplit('/').next().unwrap_or(canonical);
                    let key_norm = normalize_model_key(key_leaf);
                    let canon_norm = if canon_leaf.is_empty() {
                        String::new()
                    } else {
                        normalize_model_key(canon_leaf)
                    };
                    let rank = if canonical == raw_model || canonical == clean_id {
                        48
                    } else if key.eq_ignore_ascii_case(clean_id)
                        || key.eq_ignore_ascii_case(leaf)
                        || canonical.eq_ignore_ascii_case(leaf)
                    {
                        44
                    } else if key_leaf.eq_ignore_ascii_case(&leaf_lower)
                        || (!canon_leaf.is_empty() && canon_leaf.eq_ignore_ascii_case(&leaf_lower))
                    {
                        35
                    } else if !leaf_norm.is_empty()
                        && (key_norm == leaf_norm
                            || (!canon_norm.is_empty() && canon_norm == leaf_norm))
                    {
                        25
                    } else if !leaf_stem.is_empty()
                        && (key_norm == leaf_stem
                            || strip_date_and_release_suffixes(&key_norm) == leaf_stem
                            || (!canon_norm.is_empty()
                                && (canon_norm == leaf_stem
                                    || strip_date_and_release_suffixes(&canon_norm) == leaf_stem)))
                    {
                        20
                    } else {
                        0
                    };
                    if rank > 0
                        && fallback
                            .as_ref()
                            .is_none_or(|(best_r, _, _)| rank > *best_r)
                    {
                        fallback = Some((rank, key.as_str(), meta));
                    }
                }
                fallback
            };

        if let Some((match_rank, id, meta)) = matched {
            let mut info = model_info_from_value(provider_name, id, meta);
            if let Some(ctx) = explicit_ctx {
                info.limit_context = Some(ctx);
            }
            let has_ctx_bonus: u16 = u16::from(info.limit_context.is_some());
            let total_score = match_rank * 10 + host_score * 15 + vendor_bonus * 4 + has_ctx_bonus;
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| total_score > *best_score)
            {
                best = Some((total_score, info));
            }
        }
    }

    if let Some((_, info)) = best {
        return Some(info);
    }

    if let Some(fallback) = lookup_builtin_fallback_model_info(raw_model) {
        return Some(fallback);
    }

    // Even when a brand-new or private model is absent from models.dev, honor explicit `@500k`/`@1m`.
    explicit_ctx.map(|ctx| AiModelInfo {
        provider: "自定义".to_owned(),
        id: raw_model.to_owned(),
        name: leaf.to_owned(),
        reasoning: false,
        reasoning_options: Vec::new(),
        temperature: true,
        tool_call: false,
        limit_context: Some(ctx),
        limit_output: None,
        cost_input: None,
        cost_output: None,
        modalities_input: Vec::new(),
        modalities_output: Vec::new(),
    })
}

/// Fetches (or reuses the cached) models.dev catalog and matches the selected model, falling back
/// cleanly to the built-in offline catalog when `models.dev` is disabled or unreachable.
async fn lookup_ai_model_info_async(
    cache: ModelsDevCache,
    models_dev_url: &str,
    base_url: &str,
    model_id: &str,
    force_refresh: bool,
    upstream_rules: Option<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
) -> Result<Option<AiModelInfo>, String> {
    let model_trimmed = model_id.trim();
    if model_trimmed.is_empty() {
        return Ok(None);
    }
    let url = models_dev_url.trim();
    if url.is_empty() {
        return Ok(lookup_builtin_fallback_model_info(model_trimmed));
    }
    let cached = if force_refresh {
        None
    } else {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .filter(|(cached_url, _)| cached_url == url)
            .map(|(_, value)| Arc::clone(value))
    };
    let catalog = match cached {
        Some(value) => value,
        None => {
            let fetch_res: Result<serde_json::Value, String> = async {
                let (target, endpoint, host_header) = parse_http_endpoint(url, "models.dev 地址")?;
                let (status, text) = send_json_http(
                    &target,
                    "GET",
                    &endpoint,
                    &host_header,
                    "",
                    None,
                    20,
                    upstream_rules,
                )
                .await
                .map_err(|err| format!("获取 models.dev 目录{err}"))?;
                if !(200..300).contains(&status) {
                    return Err(format!(
                        "models.dev 返回 HTTP {status}: {}",
                        json_error_detail(&text).trim()
                    ));
                }
                serde_json::from_str(&text).map_err(|err| {
                    format!(
                        "解析 models.dev 目录 JSON 失败: {err}; 响应: {}",
                        truncate_chars(&text, 300)
                    )
                })
            }
            .await;
            match fetch_res {
                Ok(value) => {
                    let value = Arc::new(value);
                    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
                    *guard = Some((url.to_owned(), Arc::clone(&value)));
                    value
                }
                Err(err) => {
                    if let Some(fallback) = lookup_builtin_fallback_model_info(model_trimmed) {
                        return Ok(Some(fallback));
                    }
                    return Err(err);
                }
            }
        }
    };
    Ok(match_models_dev_model(&catalog, base_url, model_trimmed))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

enum ProxyControlMsg {
    Started {
        generation: u64,
        listen_addr: std::net::SocketAddr,
        intercept: InterceptController,
        plugin_internal_token: String,
    },
    StartFailed {
        generation: u64,
        error: String,
    },
}

enum BrowserTunnelActorCmd {
    Start {
        generation: u64,
        listen_addr: String,
        ca: Arc<CaAuthority>,
        relay: Arc<dyn ProxyBrowserRelay>,
        event_tx: Sender<RawBackendEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
    },
    Stop {
        done: Option<oneshot::Sender<()>>,
    },
}

struct ActiveBrowserTunnel {
    generation: u64,
    handle: ProxyHandle,
    event_tx: Sender<RawBackendEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

async fn run_browser_tunnel_actor(
    mut rx: mpsc::UnboundedReceiver<BrowserTunnelActorCmd>,
    latest_gen: Arc<AtomicU64>,
) {
    let mut active: Option<ActiveBrowserTunnel> = None;
    while let Some(cmd) = rx.recv().await {
        match cmd {
            BrowserTunnelActorCmd::Stop { done } => {
                if let Some(t) = active.take() {
                    t.handle.stop().await;
                    let _ = t.event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserTunnelStopped {
                            tunnel_gen: t.generation,
                        },
                    ));
                    (t.wake)();
                }
                if let Some(tx) = done {
                    let _ = tx.send(());
                }
            }
            BrowserTunnelActorCmd::Start {
                generation,
                listen_addr,
                ca,
                relay,
                event_tx,
                wake,
            } => {
                if let Some(prev) = active.take() {
                    prev.handle.stop().await;
                }
                if generation != latest_gen.load(Ordering::Acquire) {
                    continue;
                }
                let (proxy_ev_tx, proxy_ev_rx) = unbounded::<ProxyEvent>();
                let ev_tx_fwd = event_tx.clone();
                let wake_fwd = Arc::clone(&wake);
                let latest_fwd = Arc::clone(&latest_gen);
                tokio::task::spawn_blocking(move || {
                    while let Ok(ev) = proxy_ev_rx.recv() {
                        if generation != latest_fwd.load(Ordering::Acquire) {
                            continue;
                        }
                        if let ProxyEvent::Error(err) = ev {
                            let _ = ev_tx_fwd.send(RawBackendEvent::Other(
                                BackendEvent::BrowserTunnelRuntimeError {
                                    tunnel_gen: generation,
                                    error: err,
                                },
                            ));
                            wake_fwd();
                        }
                    }
                });
                match start_browser_tunnel_proxy(
                    listen_addr,
                    ca,
                    relay,
                    proxy_ev_tx,
                    Arc::clone(&wake),
                )
                .await
                {
                    Ok(handle) => {
                        if generation != latest_gen.load(Ordering::Acquire) {
                            handle.stop().await;
                            continue;
                        }
                        let bound = handle.listen_addr;
                        active = Some(ActiveBrowserTunnel {
                            generation,
                            handle,
                            event_tx: event_tx.clone(),
                            wake: Arc::clone(&wake),
                        });
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::BrowserTunnelStarted {
                                tunnel_gen: generation,
                                listen_addr: bound,
                            },
                        ));
                        wake();
                    }
                    Err(err) => {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::BrowserTunnelStartFailed {
                                tunnel_gen: generation,
                                error: err.to_string(),
                            },
                        ));
                        wake();
                    }
                }
            }
        }
    }
    if let Some(t) = active.take() {
        t.handle.stop().await;
    }
}

const UNMATCHED_ORIGIN_REFRESH_TTL: Duration = Duration::from_secs(2);

fn is_cdp_ws_connect_error(err: &str) -> bool {
    err.contains("WebSocket")
        || err.contains("CDP 端点")
        || err.contains("No such target")
        || err.contains("Target closed")
        || err.contains("Session closed")
}

fn update_active_cdp_targets(
    active_cdp: &Arc<RwLock<ActiveCdpSession>>,
    cdp_http_url: &str,
    live_targets: &[CdpTarget],
) {
    let mut guard = active_cdp
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if guard.cdp_http_url.as_deref() != Some(cdp_http_url) {
        return;
    }
    guard.targets = live_targets.to_vec();
    let selected_still_present = guard
        .selected_target_id
        .as_deref()
        .and_then(|id| live_targets.iter().find(|t| t.id == id));
    let chosen = selected_still_present.or_else(|| live_targets.first());
    if let Some(t) = chosen {
        guard.selected_target_id = Some(t.id.clone());
        guard.selected_target_ws_url = Some(t.ws_debugger_url.clone());
        guard.selected_target_title = if !t.title.trim().is_empty() {
            t.title.clone()
        } else if !t.url.trim().is_empty() {
            t.url.clone()
        } else {
            t.id.clone()
        };
    } else {
        guard.selected_target_id = None;
        guard.selected_target_ws_url = None;
        guard.selected_target_title.clear();
    }
}

fn target_ws_and_title(t: CdpTarget) -> (String, String) {
    let title = if !t.title.trim().is_empty() {
        t.title
    } else if !t.url.trim().is_empty() {
        t.url
    } else {
        t.id
    };
    (t.ws_debugger_url, title)
}

struct AppBrowserRelay {
    active_cdp: Arc<RwLock<ActiveCdpSession>>,
    tunnel_cfg: Arc<RwLock<BrowserTunnelRuntimeConfig>>,
    log_sink: Arc<dyn Fn(BrowserConsoleEntry) + Send + Sync>,
    last_targets_refresh: Arc<Mutex<Option<(String, Instant)>>>,
}

impl AppBrowserRelay {
    fn build_fetch_spec(
        req: &BrowserRelayRequest,
        transport: CdpHttpTransport,
    ) -> CdpHttpFetchSpec {
        let scheme = if req.target.scheme.eq_ignore_ascii_case("https") {
            "https"
        } else {
            "http"
        };
        let default_port = if scheme == "https" { 443 } else { 80 };
        let host_str = if req.target.host.contains(':')
            && !(req.target.host.starts_with('[') && req.target.host.ends_with(']'))
        {
            format!("[{}]", req.target.host)
        } else {
            req.target.host.clone()
        };
        let host_port = if req.target.port == default_port {
            host_str
        } else {
            format!("{host_str}:{}", req.target.port)
        };
        let path = if req.origin_target.starts_with('/') {
            req.origin_target.clone()
        } else {
            format!("/{}", req.origin_target)
        };
        let url = format!("{scheme}://{host_port}{path}");

        let head_str = String::from_utf8_lossy(&req.raw_head);
        let mut headers = Vec::new();
        for line in head_str.lines().skip(1) {
            if let Some((name, val)) = line.split_once(':') {
                let k = name.trim();
                if !k.is_empty() {
                    headers.push((k.to_owned(), val.trim().to_owned()));
                }
            }
        }

        let method = req.method.to_ascii_uppercase();
        let (body, body_base64) =
            if req.body.is_empty() || matches!(method.as_str(), "GET" | "HEAD") {
                (None, None)
            } else if let Ok(text) = std::str::from_utf8(&req.body) {
                (Some(text.to_owned()), None)
            } else {
                use base64::Engine as _;
                (
                    None,
                    Some(base64::engine::general_purpose::STANDARD.encode(&req.body)),
                )
            };

        CdpHttpFetchSpec {
            method,
            url,
            headers,
            body,
            body_base64,
            transport,
        }
    }
}

impl ProxyBrowserRelay for AppBrowserRelay {
    fn should_relay_on_header(&self) -> bool {
        self.tunnel_cfg
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .header_trigger_enabled
    }

    fn relay(
        &self,
        req: BrowserRelayRequest,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserRelayResponse, String>> + Send>> {
        let active_cdp = Arc::clone(&self.active_cdp);
        let tunnel_cfg = Arc::clone(&self.tunnel_cfg);
        let log_sink = Arc::clone(&self.log_sink);
        let last_targets_refresh = Arc::clone(&self.last_targets_refresh);

        Box::pin(async move {
            let session = active_cdp
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let cfg = *tunnel_cfg
                .read()
                .unwrap_or_else(PoisonError::into_inner);

            let transport = match req.transport_override {
                Some(BrowserRelayTransport::Fetch) => CdpHttpTransport::Fetch,
                Some(BrowserRelayTransport::Xhr) => CdpHttpTransport::Xhr,
                None => cfg.transport,
            };
            let spec = Self::build_fetch_spec(&req, transport);
            let mode_tag = match (req.via_dedicated_tunnel, transport) {
                (true, CdpHttpTransport::Fetch) => "隧道 · Fetch",
                (true, CdpHttpTransport::Xhr) => "隧道 · XHR",
                (false, CdpHttpTransport::Fetch) => "头触发 · Fetch",
                (false, CdpHttpTransport::Xhr) => "头触发 · XHR",
            };
            let transport_label = match transport {
                CdpHttpTransport::Fetch => "browser-tunnel-cdp",
                CdpHttpTransport::Xhr => "browser-tunnel-cdp-xhr",
            };

            let Some(cdp_http_url) = session
                .cdp_http_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
            else {
                let err = "Browser Tunnel 未连接浏览器：请先在 FloatSuite 中打开 console.browser 启动浏览器或连接 CDP"
                    .to_owned();
                log_sink(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Tunnel,
                    source_label: mode_tag.to_owned(),
                    target_title: String::new(),
                    code_or_summary: format!("{} {}", spec.method, spec.url),
                    result_text: err.clone(),
                    value_type: "error".to_owned(),
                    console_logs: Vec::new(),
                    dialogs: Vec::new(),
                    ok: false,
                    elapsed_ms: 0,
                    detail_text: Some(format_cdp_http_detail(&spec, "", None, Some(&err))),
                    replay_js: Some(build_cdp_replay_js(&spec)),
                    jump_target: None,
                });
                return Err(err);
            };

            let req_origin = crate::state::normalize_url_origin(&spec.url);
            let mut resolved = crate::state::resolve_browser_target_in_list(
                true,
                &session.targets,
                session.selected_target_id.as_deref(),
                &crate::state::BrowserTargetSelection::AutoOrigin,
                req_origin.as_deref(),
            );
            // If cached tabs did not include a same-origin page (or cache is empty), refresh live
            // targets (throttled to 2s when falling back on unmatched origins) and write back to
            // `active_cdp.targets` so subsequent requests reuse the fresh list.
            let mut used_live_refresh = false;
            let should_refresh = if resolved.target.is_none() {
                true
            } else if !resolved.origin_matched {
                let guard = last_targets_refresh
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                !matches!(
                    guard.as_ref(),
                    Some((prev_url, prev_at))
                        if prev_url == &cdp_http_url
                            && prev_at.elapsed() < UNMATCHED_ORIGIN_REFRESH_TTL
                )
            } else {
                false
            };
            if should_refresh {
                {
                    let mut guard = last_targets_refresh
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *guard = Some((cdp_http_url.clone(), Instant::now()));
                }
                if let Ok(live_targets) =
                    cdp_list_targets(&cdp_http_url, Duration::from_secs(2)).await
                    && !live_targets.is_empty()
                {
                    update_active_cdp_targets(&active_cdp, &cdp_http_url, &live_targets);
                    let live_resolved = crate::state::resolve_browser_target_in_list(
                        true,
                        &live_targets,
                        session.selected_target_id.as_deref(),
                        &crate::state::BrowserTargetSelection::AutoOrigin,
                        req_origin.as_deref(),
                    );
                    if live_resolved.target.is_some() {
                        resolved = live_resolved;
                        used_live_refresh = true;
                    }
                }
            }

            let (mut ws_url, mut target_title) = if let Some(t) = resolved.target {
                target_ws_and_title(t)
            } else if let Some(ws) = session
                .selected_target_ws_url
                .filter(|s| !s.trim().is_empty())
            {
                (ws, session.selected_target_title.clone())
            } else {
                let err = "Browser Tunnel 未找到可用的浏览器页面标签：请先在已连接的浏览器中打开任意网页标签页"
                    .to_owned();
                log_sink(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Tunnel,
                    source_label: mode_tag.to_owned(),
                    target_title: String::new(),
                    code_or_summary: format!("{} {}", spec.method, spec.url),
                    result_text: err.clone(),
                    value_type: "error".to_owned(),
                    console_logs: Vec::new(),
                    dialogs: Vec::new(),
                    ok: false,
                    elapsed_ms: 0,
                    detail_text: Some(format_cdp_http_detail(&spec, "", None, Some(&err))),
                    replay_js: Some(build_cdp_replay_js(&spec)),
                    jump_target: None,
                });
                return Err(err);
            };

            let pre_script = if cfg.use_pre_request
                && session.pre_request_enabled
                && !session.pre_request_js.trim().is_empty()
            {
                Some(session.pre_request_js)
            } else {
                None
            };

            let mut res =
                cdp_fetch_in_page(&ws_url, &spec, pre_script.as_deref(), Duration::from_secs(30))
                    .await;
            // If we connected via a cached target WS URL and the connection/handshake failed
            // (e.g. tab was closed), refresh live targets once and retry on a live target.
            if !used_live_refresh
                && !res.ok
                && res.error.as_deref().is_some_and(is_cdp_ws_connect_error)
            {
                {
                    let mut guard = last_targets_refresh
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *guard = Some((cdp_http_url.clone(), Instant::now()));
                }
                if let Ok(live_targets) =
                    cdp_list_targets(&cdp_http_url, Duration::from_secs(2)).await
                    && !live_targets.is_empty()
                {
                    update_active_cdp_targets(&active_cdp, &cdp_http_url, &live_targets);
                    let live_resolved = crate::state::resolve_browser_target_in_list(
                        true,
                        &live_targets,
                        session.selected_target_id.as_deref(),
                        &crate::state::BrowserTargetSelection::AutoOrigin,
                        req_origin.as_deref(),
                    );
                    if let Some(t) = live_resolved.target {
                        let (new_ws_url, new_title) = target_ws_and_title(t);
                        if !new_ws_url.is_empty() && new_ws_url != ws_url {
                            ws_url = new_ws_url;
                            target_title = new_title;
                            res = cdp_fetch_in_page(
                                &ws_url,
                                &spec,
                                pre_script.as_deref(),
                                Duration::from_secs(30),
                            )
                            .await;
                        }
                    }
                }
            }
            let logs: Vec<String> = res
                .console_logs
                .iter()
                .map(|l| format!("[{}] {}", l.level, l.text))
                .collect();

            if res.ok {
                let detail = format_cdp_http_detail(&spec, &target_title, Some(&res), None);
                let body_bytes = if let Some(b64) =
                    res.body_base64.as_deref().filter(|s| !s.is_empty())
                {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_else(|_| res.body.into_bytes())
                } else {
                    res.body.into_bytes()
                };
                let summary_body_len = body_bytes.len();
                log_sink(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Tunnel,
                    source_label: mode_tag.to_owned(),
                    target_title,
                    code_or_summary: format!("{} {}", spec.method, spec.url),
                    result_text: format!(
                        "HTTP {} {} ({} B · {} ms)",
                        res.status, res.status_text, summary_body_len, res.elapsed_ms
                    ),
                    value_type: "http".to_owned(),
                    console_logs: logs,
                    dialogs: Vec::new(),
                    ok: true,
                    elapsed_ms: res.elapsed_ms,
                    detail_text: Some(detail),
                    replay_js: Some(build_cdp_replay_js(&spec)),
                    jump_target: Some(BrowserConsoleJumpTarget::History),
                });
                Ok(BrowserRelayResponse {
                    status: res.status,
                    status_text: res.status_text,
                    headers: res.headers,
                    body: body_bytes,
                    elapsed_ms: res.elapsed_ms,
                    transport_label,
                })
            } else {
                let err = res
                    .error
                    .clone()
                    .unwrap_or_else(|| "Browser Tunnel CDP 请求执行失败".to_owned());
                let detail = format_cdp_http_detail(&spec, &target_title, None, Some(&err));
                log_sink(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Tunnel,
                    source_label: mode_tag.to_owned(),
                    target_title,
                    code_or_summary: format!("{} {}", spec.method, spec.url),
                    result_text: err.clone(),
                    value_type: "error".to_owned(),
                    console_logs: logs,
                    dialogs: Vec::new(),
                    ok: false,
                    elapsed_ms: res.elapsed_ms,
                    detail_text: Some(detail),
                    replay_js: Some(build_cdp_replay_js(&spec)),
                    jump_target: None,
                });
                Err(err)
            }
        })
    }
}

enum WsRepeaterCmd {
    Send { opcode: WsOpcode, payload: Vec<u8> },
    Disconnect,
}

enum ProxyActorCmd {
    Start {
        generation: u64,
        cfg: Box<ProxyConfig>,
        ca: Arc<CaAuthority>,
        store: Arc<HistoryStore>,
        proxy_ev_tx: Sender<ProxyEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
        desired_intercept: bool,
        desired_rules: Box<floatsuite_core::proxy_rules::ProxyRuntimeRules>,
    },
    Stop {
        done: Option<oneshot::Sender<()>>,
    },
    SetIntercept(bool),
    UpdateRules(Box<floatsuite_core::proxy_rules::ProxyRuntimeRules>),
}

async fn run_proxy_actor(
    mut rx: mpsc::UnboundedReceiver<ProxyActorCmd>,
    latest_gen: Arc<AtomicU64>,
    ctl_tx: Sender<ProxyControlMsg>,
    wake_ctl: Arc<dyn Fn() + Send + Sync>,
) {
    let mut active: Option<ProxyHandle> = None;
    while let Some(cmd) = rx.recv().await {
        match cmd {
            ProxyActorCmd::Stop { done } => {
                if let Some(handle) = active.take() {
                    handle.stop().await;
                }
                if let Some(tx) = done {
                    let _ = tx.send(());
                }
            }
            ProxyActorCmd::Start {
                generation,
                cfg,
                ca,
                store,
                proxy_ev_tx,
                wake,
                desired_intercept,
                desired_rules,
            } => {
                if let Some(prev) = active.take() {
                    prev.stop().await;
                }
                if generation != latest_gen.load(Ordering::Acquire) {
                    continue;
                }
                match start_proxy(*cfg, ca, store, proxy_ev_tx, wake).await {
                    Ok(handle) => {
                        if generation != latest_gen.load(Ordering::Acquire) {
                            handle.stop().await;
                            continue;
                        }
                        handle.intercept.set_enabled(desired_intercept);
                        handle.update_rules(*desired_rules);
                        let listen_addr = handle.listen_addr;
                        let intercept = handle.intercept.clone();
                        let plugin_internal_token = handle.plugin_internal_token().to_owned();
                        active = Some(handle);
                        let _ = ctl_tx.send(ProxyControlMsg::Started {
                            generation,
                            listen_addr,
                            intercept,
                            plugin_internal_token,
                        });
                        wake_ctl();
                    }
                    Err(err) => {
                        let _ = ctl_tx.send(ProxyControlMsg::StartFailed {
                            generation,
                            error: err.to_string(),
                        });
                        wake_ctl();
                    }
                }
            }
            ProxyActorCmd::SetIntercept(enabled) => {
                if let Some(handle) = active.as_ref() {
                    handle.intercept.set_enabled(enabled);
                }
            }
            ProxyActorCmd::UpdateRules(rules) => {
                if let Some(handle) = active.as_ref() {
                    handle.update_rules(*rules);
                }
            }
        }
    }
    if let Some(handle) = active.take() {
        handle.stop().await;
    }
}

/// Process-wide cached models.dev catalog keyed by its source URL.
type ModelsDevCache = Arc<Mutex<Option<(String, Arc<serde_json::Value>)>>>;
type BtwCancelSlot = Arc<Mutex<Option<(u64, watch::Sender<bool>)>>>;

/// Reusable in-place file stamp tracker that scans a directory tree with zero `PathBuf` or
/// `HashMap` reallocations on unchanged/idle ticks.
struct WorkspaceWatchState {
    root: PathBuf,
    /// `path -> (mtime_nanos, len, last_seen_tick)`
    entries: HashMap<PathBuf, (u128, u64, u64)>,
    tick: u64,
    path_buf: PathBuf,
}

impl WorkspaceWatchState {
    fn new(root: PathBuf) -> Self {
        let mut state = Self {
            path_buf: root.clone(),
            root,
            entries: HashMap::new(),
            tick: 1,
        };
        let mut ignored = Vec::new();
        state.scan_dir_in_place(&mut ignored, false);
        state
    }

    /// Scans the watched tree in-place and returns only paths that were added, modified, or removed.
    /// When nothing changed on disk, returns an empty `Vec` with zero heap allocations.
    fn poll_changes(&mut self) -> Vec<PathBuf> {
        self.tick = self.tick.saturating_add(1);
        self.path_buf.clear();
        self.path_buf.push(&self.root);
        let mut changed = Vec::new();
        self.scan_dir_in_place(&mut changed, true);
        let cur_tick = self.tick;
        self.entries.retain(|path, entry| {
            if entry.2 != cur_tick {
                changed.push(path.clone());
                false
            } else {
                true
            }
        });
        changed
    }

    fn scan_dir_in_place(&mut self, changed: &mut Vec<PathBuf>, record_changes: bool) {
        let Ok(read_dir) = std::fs::read_dir(&self.path_buf) else {
            return;
        };
        let cur_tick = self.tick;
        for entry in read_dir.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if file_type.is_symlink() {
                // Track symlinks (including `.plugin` bundles and general workspace symlinks) so
                // external creation/removal triggers tree refresh and plugin hot-reload.
                let is_plugin_link = Path::new(&name)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("plugin"));
                self.path_buf.push(&name);
                let stamp = if is_plugin_link {
                    std::fs::canonicalize(&self.path_buf)
                        .ok()
                        .and_then(|canon| std::fs::metadata(canon).ok())
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(1)
                } else {
                    std::fs::symlink_metadata(&self.path_buf)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(1)
                };
                self.record_stamp(stamp, 1, cur_tick, changed, record_changes);
                self.path_buf.pop();
                continue;
            }
            if file_type.is_dir() {
                if name_str == "node_modules" {
                    // Never recurse into `node_modules/` (can hold thousands of files), but record
                    // a single O(1) directory mtime stamp when inside a `.plugin/` bundle so
                    // `npm install` / `npm uninstall` triggers instant plugin hot-reload.
                    if self
                        .path_buf
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("plugin"))
                        && let Ok(meta) = entry.metadata()
                    {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        self.path_buf.push(&name);
                        self.record_stamp(mtime, 1, cur_tick, changed, record_changes);
                        self.path_buf.pop();
                    }
                    continue;
                }
                if matches!(name_str.as_ref(), ".git" | "target") {
                    continue;
                }
                self.path_buf.push(&name);
                // Record a stamp for every directory itself (including empty directories) so
                // `mkdir` / `rmdir` / rename of empty folders immediately refreshes the sidebar tree.
                let dir_mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(1);
                self.record_stamp(dir_mtime, 0, cur_tick, changed, record_changes);
                self.scan_dir_in_place(changed, record_changes);
                self.path_buf.pop();
            } else if file_type.is_file() {
                if name_str.starts_with("history.flow")
                    || name_str.eq_ignore_ascii_case("session.json")
                    || name_str.ends_with("-wal")
                    || name_str.ends_with("-shm")
                    || name_str.ends_with("-journal")
                    || name_str.contains(".floatsuite-tmp-")
                {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    self.path_buf.push(&name);
                    self.record_stamp(mtime, meta.len(), cur_tick, changed, record_changes);
                    self.path_buf.pop();
                }
            }
        }
    }

    fn record_stamp(
        &mut self,
        mtime: u128,
        len: u64,
        cur_tick: u64,
        changed: &mut Vec<PathBuf>,
        record_changes: bool,
    ) {
        if let Some(existing) = self.entries.get_mut(self.path_buf.as_path()) {
            existing.2 = cur_tick;
            if existing.0 != mtime || existing.1 != len {
                existing.0 = mtime;
                existing.1 = len;
                if record_changes {
                    changed.push(self.path_buf.clone());
                }
            }
        } else {
            let owned = self.path_buf.clone();
            self.entries.insert(owned.clone(), (mtime, len, cur_tick));
            if record_changes {
                changed.push(owned);
            }
        }
    }
}

/// Parameters for executing a plugin action on a workspace file off the UI thread.
pub struct FilePluginActionRequest {
    pub path: PathBuf,
    pub relative_path: String,
    pub name: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub action_id: String,
    pub action_title: String,
}

/// Scope flags selecting which sidebar directory trees to rescan asynchronously.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileTreeScanScope {
    pub scan_global: bool,
    pub scan_floatsuite: bool,
    pub scan_workspace: bool,
}

impl FileTreeScanScope {
    pub const ALL: Self = Self {
        scan_global: true,
        scan_floatsuite: true,
        scan_workspace: true,
    };
    pub const GLOBAL_ONLY: Self = Self {
        scan_global: true,
        scan_floatsuite: false,
        scan_workspace: false,
    };
    pub const FLOATSUITE_ONLY: Self = Self {
        scan_global: false,
        scan_floatsuite: true,
        scan_workspace: false,
    };
    pub const WORKSPACE_ALL: Self = Self {
        scan_global: false,
        scan_floatsuite: true,
        scan_workspace: true,
    };

    pub const fn is_empty(self) -> bool {
        !self.scan_global && !self.scan_floatsuite && !self.scan_workspace
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            scan_global: self.scan_global || other.scan_global,
            scan_floatsuite: self.scan_floatsuite || other.scan_floatsuite,
            scan_workspace: self.scan_workspace || other.scan_workspace,
        }
    }
}

/// Lightweight summary fields used to evaluate `scope.toml` auto-capture rules before fetching
/// full up-to-20 MiB request/response blobs from SQLite.
#[derive(Debug, Clone)]
pub struct SiteSyncCandidate {
    pub id: i64,
    pub host: String,
    pub port: u16,
    pub path: String,
}

#[derive(Debug, Clone)]
struct PendingFileTreeScan {
    global_root: PathBuf,
    workspace_root: Option<PathBuf>,
    scope: FileTreeScanScope,
}

#[derive(Debug, Default)]
struct FileTreeScanCoalescer {
    in_flight: bool,
    pending: Option<PendingFileTreeScan>,
}

type SiteScopeCacheEntry = (
    PathBuf,
    Option<(Option<std::time::SystemTime>, u64)>,
    floatsuite_core::site::SiteScopeConfig,
);

fn load_site_scope_cached(
    cache: &Mutex<Option<SiteScopeCacheEntry>>,
    site_dir: &Path,
) -> floatsuite_core::site::SiteScopeConfig {
    let scope_path = site_dir.join(floatsuite_core::site::SITE_SCOPE_FILENAME);
    let stamp = std::fs::metadata(&scope_path)
        .ok()
        .map(|m| (m.modified().ok(), m.len()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_dir, cached_stamp, cached_cfg)) = guard.as_ref()
            && cached_dir == site_dir
            && cached_stamp == &stamp
        {
            return cached_cfg.clone();
        }
    }
    let loaded = floatsuite_core::site::SiteScopeConfig::load_from_site_dir(site_dir);
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some((site_dir.to_path_buf(), stamp, loaded.clone()));
    loaded
}

/// Pending native file/folder dialog requested by a plugin on a worker thread.
pub struct PendingPluginDialog {
    pub request: floatsuite_plugin::PluginDialogRequest,
    pub reply_tx: Sender<Option<Vec<PathBuf>>>,
}

/// Bridges synchronous `floatsuite.dialog.*` calls on QuickJS worker threads to the workbench's
/// native `file_dialog` dispatcher on the UI thread without blocking UI responsiveness.
struct WorkbenchDialogProvider {
    req_tx: Sender<PendingPluginDialog>,
    wake_cb: Arc<dyn Fn() + Send + Sync>,
}

impl floatsuite_plugin::DialogProvider for WorkbenchDialogProvider {
    fn pick(
        &self,
        req: &floatsuite_plugin::PluginDialogRequest,
    ) -> Result<Option<Vec<PathBuf>>, String> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.req_tx
            .send(PendingPluginDialog {
                request: req.clone(),
                reply_tx,
            })
            .map_err(|_| "workbench dialog channel closed".to_owned())?;
        (self.wake_cb)();
        reply_rx
            .recv_timeout(std::time::Duration::from_secs(300))
            .map_err(|_| "dialog timed out or cancelled".to_owned())
    }
}

/// Owns background IO resources so `cpui` UI passes never block.
pub struct BackendBridge {
    runtime: Runtime,
    config_dir: PathBuf,
    event_tx: Sender<RawBackendEvent>,
    event_rx: Receiver<RawBackendEvent>,
    proxy_ctl_rx: Receiver<ProxyControlMsg>,
    plugin_dialog_tx: Sender<PendingPluginDialog>,
    plugin_dialog_rx: Receiver<PendingPluginDialog>,
    waker: Arc<Mutex<Option<Waker>>>,
    wake_pending: Arc<AtomicBool>,
    wake_cb: Arc<dyn Fn() + Send + Sync>,
    wake_epoch: Instant,
    scheduled_wakes: Arc<Mutex<Vec<Instant>>>,
    #[cfg(test)]
    wake_dispatch_count: Arc<AtomicU64>,
    ca: Option<Arc<CaAuthority>>,
    ca_cert_sha256: Option<String>,
    history_store: Option<Arc<HistoryStore>>,
    workspace_chat_dir: Option<PathBuf>,
    proxy_actor_tx: mpsc::UnboundedSender<ProxyActorCmd>,
    proxy_latest_gen: Arc<AtomicU64>,
    proxy_running: bool,
    proxy_intercept: Option<InterceptController>,
    desired_intercept: bool,
    desired_proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
    proxy_gen: u64,
    proxy_starting: bool,
    workspace_gen: Arc<AtomicU64>,
    ai_sessions_load_seq: AtomicU64,
    history_cancel: Arc<AtomicBool>,
    ws_history_cancel: Arc<AtomicBool>,
    history_req_id: u64,
    ws_history_req_id: u64,
    repeater_cancels: HashMap<u64, (u64, watch::Sender<bool>)>,
    next_repeater_send_id: u64,
    ws_sessions: HashMap<u64, (u64, mpsc::UnboundedSender<WsRepeaterCmd>)>,
    next_ws_session_id: u64,
    fuzz_controls: HashMap<u64, (u64, watch::Sender<FuzzControl>)>,
    next_fuzz_run_id: u64,
    plugin_manager: Arc<PluginManager>,
    plugin_reload_seq: std::sync::atomic::AtomicU64,
    workspace_watch_cancel: Option<Arc<AtomicBool>>,
    global_watch_cancel: Option<Arc<AtomicBool>>,
    models_dev_cache: ModelsDevCache,
    ai_cancel_txs: Arc<Mutex<HashMap<u64, watch::Sender<bool>>>>,
    ai_retry_now_txs: Arc<Mutex<HashMap<u64, watch::Sender<u64>>>>,
    btw_cancel_tx: BtwCancelSlot,
    mcp_manager: Arc<McpManager>,
    managed_moli: Arc<Mutex<Option<ManagedMoliServer>>>,
    browser_console_gen: Arc<AtomicU64>,
    config_mtime_checking: Arc<AtomicBool>,
    active_cdp: Arc<RwLock<ActiveCdpSession>>,
    browser_tunnel_cfg: Arc<RwLock<BrowserTunnelRuntimeConfig>>,
    browser_relay_last_refresh: Arc<Mutex<Option<(String, Instant)>>>,
    browser_tunnel_actor_tx: mpsc::UnboundedSender<BrowserTunnelActorCmd>,
    browser_tunnel_latest_gen: Arc<AtomicU64>,
    browser_tunnel_gen: u64,
    file_tree_scan_state: Arc<Mutex<FileTreeScanCoalescer>>,
    site_scope_cache: Arc<Mutex<Option<SiteScopeCacheEntry>>>,
}

impl BackendBridge {
    /// Creates a new backend bridge backed by `config_dir` (for global Root CA & `recent.json`).
    pub fn new(config_dir: PathBuf) -> Self {
        let global_root = config_dir.clone();
        Self::new_with_global_dir(config_dir, global_root)
    }

    /// Creates a new backend bridge with an explicit global `~/.floatsuite` directory
    /// (`~/.floatsuite` in production, isolated temp dir in tests).
    pub fn new_with_global_dir(config_dir: PathBuf, global_root: PathBuf) -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("floatsuite-bg")
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");
        let (event_tx, event_rx) = unbounded();
        let (proxy_ctl_tx, proxy_ctl_rx) = unbounded();
        let global_plugins_dir = global_root.join("plugins");
        let plugin_manager = Arc::new(PluginManager::new(global_plugins_dir));
        let _ = std::fs::create_dir_all(&global_root);
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let wake_pending = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let wake_dispatch_count = Arc::new(AtomicU64::new(0));
        let wake_cb: Arc<dyn Fn() + Send + Sync> = {
            let slot = Arc::clone(&waker);
            let pending = Arc::clone(&wake_pending);
            #[cfg(test)]
            let dispatch_count = Arc::clone(&wake_dispatch_count);
            Arc::new(move || {
                // Lock-free atomic wake coalescing: paired with `wake_pending.store(false, SeqCst)`
                // at the start of `drain_events()`, bursts of thousands of background events incur
                // at most one `Mutex` lock and one OS event-loop wakeup per UI drain cycle.
                if !pending.swap(true, Ordering::SeqCst) {
                    #[cfg(test)]
                    dispatch_count.fetch_add(1, Ordering::Relaxed);
                    let guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(w) = guard.as_ref() {
                        w.wake();
                    } else {
                        pending.store(false, Ordering::SeqCst);
                    }
                }
            })
        };
        let workspace_gen = Arc::new(AtomicU64::new(0));
        let proxy_latest_gen = Arc::new(AtomicU64::new(0));
        let (proxy_actor_tx, proxy_actor_rx) = mpsc::unbounded_channel();
        let browser_tunnel_latest_gen = Arc::new(AtomicU64::new(0));
        let (browser_tunnel_actor_tx, browser_tunnel_actor_rx) = mpsc::unbounded_channel();
        {
            let latest_gen = Arc::clone(&browser_tunnel_latest_gen);
            runtime.spawn(run_browser_tunnel_actor(
                browser_tunnel_actor_rx,
                latest_gen,
            ));
        }
        {
            let latest_gen = Arc::clone(&proxy_latest_gen);
            let ctl_tx = proxy_ctl_tx.clone();
            let wake_ctl = Arc::clone(&wake_cb);
            runtime.spawn(run_proxy_actor(
                proxy_actor_rx,
                latest_gen,
                ctl_tx,
                wake_ctl,
            ));
        }
        {
            let state_tx = event_tx.clone();
            let state_wake = Arc::clone(&wake_cb);
            let state_ws_gen = Arc::clone(&workspace_gen);
            plugin_manager.set_state_change_sink(Some(Arc::new(move |plugin_id, revision| {
                let _ = state_tx.send(RawBackendEvent::Other(BackendEvent::PluginStateChanged {
                    workspace_gen: state_ws_gen.load(Ordering::Acquire),
                    plugin_id: plugin_id.to_owned(),
                    revision,
                }));
                state_wake();
            })));
        }
        {
            let host_tx = event_tx.clone();
            let host_wake = Arc::clone(&wake_cb);
            let host_ws_gen = Arc::clone(&workspace_gen);
            plugin_manager.set_host_event_sink(Some(Arc::new(move |ev| {
                let _ = host_tx.send(RawBackendEvent::Other(BackendEvent::PluginHost {
                    workspace_gen: host_ws_gen.load(Ordering::Acquire),
                    event: ev,
                }));
                host_wake();
            })));
        }
        let (plugin_dialog_tx, plugin_dialog_rx) = unbounded();
        let ca_cert_sha256 = floatsuite_core::ca::read_existing_ca_sha256_fingerprint(
            &config_dir.join("ca").join(CA_CERT_FILENAME),
        );
        let mut bridge = Self {
            runtime,
            config_dir,
            event_tx,
            event_rx,
            proxy_ctl_rx,
            plugin_dialog_tx,
            plugin_dialog_rx,
            waker,
            wake_pending,
            wake_cb,
            wake_epoch: Instant::now(),
            scheduled_wakes: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            wake_dispatch_count,
            ca: None,
            ca_cert_sha256,
            history_store: None,
            workspace_chat_dir: None,
            proxy_actor_tx,
            proxy_latest_gen,
            proxy_running: false,
            proxy_intercept: None,
            desired_intercept: false,
            desired_proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules::default(),
            proxy_gen: 0,
            proxy_starting: false,
            workspace_gen,
            ai_sessions_load_seq: AtomicU64::new(0),
            history_cancel: Arc::new(AtomicBool::new(false)),
            ws_history_cancel: Arc::new(AtomicBool::new(false)),
            history_req_id: 0,
            ws_history_req_id: 0,
            repeater_cancels: HashMap::new(),
            next_repeater_send_id: 1,
            ws_sessions: HashMap::new(),
            next_ws_session_id: 1,
            fuzz_controls: HashMap::new(),
            next_fuzz_run_id: 1,
            plugin_manager,
            plugin_reload_seq: std::sync::atomic::AtomicU64::new(0),
            workspace_watch_cancel: None,
            global_watch_cancel: None,
            models_dev_cache: Arc::new(Mutex::new(None)),
            ai_cancel_txs: Arc::new(Mutex::new(HashMap::new())),
            ai_retry_now_txs: Arc::new(Mutex::new(HashMap::new())),
            btw_cancel_tx: Arc::new(Mutex::new(None)),
            mcp_manager: Arc::new(McpManager::new()),
            managed_moli: Arc::new(Mutex::new(None)),
            browser_console_gen: Arc::new(AtomicU64::new(0)),
            config_mtime_checking: Arc::new(AtomicBool::new(false)),
            active_cdp: Arc::new(RwLock::new(ActiveCdpSession::default())),
            browser_tunnel_cfg: Arc::new(RwLock::new(BrowserTunnelRuntimeConfig::default())),
            browser_relay_last_refresh: Arc::new(Mutex::new(None)),
            browser_tunnel_actor_tx,
            browser_tunnel_latest_gen,
            browser_tunnel_gen: 0,
            file_tree_scan_state: Arc::new(Mutex::new(FileTreeScanCoalescer::default())),
            site_scope_cache: Arc::new(Mutex::new(None)),
        };
        bridge.start_global_watch(&global_root);
        bridge
    }

    /// Injects a synthetic [`BackendEvent`] into the UI event queue (used by regression tests).
    pub fn push_backend_event(&self, event: BackendEvent) {
        let _ = self.event_tx.send(RawBackendEvent::Other(event));
    }

    /// Returns the current Browser Console connection generation token.
    pub fn browser_console_gen(&self) -> u64 {
        self.browser_console_gen.load(Ordering::Acquire)
    }

    /// Returns the current Browser Tunnel generation token.
    pub fn browser_tunnel_gen(&self) -> u64 {
        self.browser_tunnel_gen
    }

    /// Performs a non-blocking `mtime` check for `~/.floatsuite/config/*.toml` on the background
    /// blocking pool and reads modified open config files off the UI thread.
    pub fn check_global_config_mtime_async(
        &self,
        global_dir: GlobalConfigDir,
        last_fingerprint: u64,
        clean_open_config_paths: Vec<PathBuf>,
    ) {
        if self
            .config_mtime_checking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let flag = Arc::clone(&self.config_mtime_checking);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            struct ResetFlag(Arc<AtomicBool>);
            impl Drop for ResetFlag {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = ResetFlag(flag);
            let fp = global_dir.config_mtime_fingerprint();
            if fp == last_fingerprint {
                return;
            }
            let mut reloaded_files = Vec::new();
            for path in clean_open_config_paths {
                if let Ok(disk) = std::fs::read_to_string(&path) {
                    reloaded_files.push((path, disk));
                }
            }
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::GlobalConfigMtimeChecked {
                    fingerprint: fp,
                    reloaded_files,
                },
            ));
            wake();
        });
    }

    /// Returns the shared [`PluginManager`].
    pub fn plugin_manager(&self) -> &Arc<PluginManager> {
        &self.plugin_manager
    }

    /// Asynchronously reloads `~/.floatsuite/agents/mcp.json` (and optional trusted workspace
    /// `.floatsuite/mcp.json`), connects enabled servers, and emits [`BackendEvent::McpStatusUpdated`].
    pub fn refresh_mcp_servers_async(
        &self,
        global_mcp_path: PathBuf,
        workspace_root: Option<PathBuf>,
        workspace_trusted: bool,
    ) {
        let mgr = Arc::clone(&self.mcp_manager);
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let servers = mgr
                .sync_from_disk(
                    &global_mcp_path,
                    workspace_root.as_deref(),
                    workspace_trusted,
                    upstream_rules,
                )
                .await;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::McpStatusUpdated {
                servers,
            }));
            wake();
        });
    }

    /// Updates the active workspace generation stamped on all workspace-scoped async events.
    pub fn set_workspace_gen(&self, workspace_gen: u64) {
        self.workspace_gen.store(workspace_gen, Ordering::Release);
    }

    /// Returns the current workspace generation stamped on workspace-scoped async events.
    pub fn workspace_gen(&self) -> u64 {
        self.workspace_gen.load(Ordering::Acquire)
    }

    /// Scans global (`~/.floatsuite`) and optional workspace directory trees asynchronously on the
    /// background blocking pool and emits [`BackendEvent::FileTreeScanned`].
    pub fn scan_file_trees_async(
        &self,
        global_root: PathBuf,
        workspace_root: Option<PathBuf>,
    ) {
        self.scan_file_trees_async_scoped(global_root, workspace_root, FileTreeScanScope::ALL);
    }

    /// Scoped, coalesced background tree scan that only traverses the requested trees
    /// (`scan_global`, `scan_floatsuite`, `scan_workspace`) and avoids calling `Workspace::open`
    /// (zero redundant `create_dir_all` / `scope.toml` / `stream.proxy` side-effect I/O).
    pub fn scan_file_trees_async_scoped(
        &self,
        global_root: PathBuf,
        workspace_root: Option<PathBuf>,
        scope: FileTreeScanScope,
    ) {
        if scope.is_empty() {
            return;
        }
        {
            let mut st = self
                .file_tree_scan_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if st.in_flight {
                match st.pending.as_mut() {
                    Some(pend) => {
                        pend.global_root = global_root;
                        pend.workspace_root = workspace_root;
                        pend.scope = pend.scope.union(scope);
                    }
                    None => {
                        st.pending = Some(PendingFileTreeScan {
                            global_root,
                            workspace_root,
                            scope,
                        });
                    }
                }
                return;
            }
            st.in_flight = true;
        }

        let scan_state = Arc::clone(&self.file_tree_scan_state);
        let workspace_gen_atomic = Arc::clone(&self.workspace_gen);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            struct InFlightGuard(Arc<Mutex<FileTreeScanCoalescer>>);
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    let mut st = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                    st.in_flight = false;
                }
            }
            let _guard = InFlightGuard(Arc::clone(&scan_state));

            let mut cur_global = global_root;
            let mut cur_ws = workspace_root;
            let mut cur_scope = scope;

            loop {
                let workspace_gen = workspace_gen_atomic.load(Ordering::Acquire);
                let global_tree = if cur_scope.scan_global {
                    let global_dir = GlobalConfigDir {
                        root: cur_global,
                        config: Default::default(),
                    };
                    global_dir.scan_tree().ok()
                } else {
                    None
                };

                let (floatsuite_tree, file_tree, stream_proxy_template) =
                    if (cur_scope.scan_floatsuite || cur_scope.scan_workspace)
                        && let Some(ws_root) = cur_ws
                        && ws_root.is_dir()
                    {
                        let ws = Workspace {
                            root: ws_root,
                            name: String::new(),
                            config: Default::default(),
                        };
                        let fs_tree = if cur_scope.scan_floatsuite {
                            ws.scan_floatsuite_tree().ok()
                        } else {
                            None
                        };
                        let ws_tree = if cur_scope.scan_workspace {
                            ws.scan_tree().ok()
                        } else {
                            None
                        };
                        let tpl = if cur_scope.scan_floatsuite {
                            Some(ws.read_stream_proxy_content())
                        } else {
                            None
                        };
                        (fs_tree, ws_tree, tpl)
                    } else {
                        (None, None, None)
                    };

                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FileTreeScanned {
                    workspace_gen,
                    global_tree,
                    floatsuite_tree,
                    file_tree,
                    stream_proxy_template,
                }));
                wake();

                let next = {
                    let mut st = scan_state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(pend) = st.pending.take() {
                        Some(pend)
                    } else {
                        st.in_flight = false;
                        None
                    }
                };
                match next {
                    Some(pend) => {
                        cur_global = pend.global_root;
                        cur_ws = pend.workspace_root;
                        cur_scope = pend.scope;
                    }
                    None => break,
                }
            }
        });
    }

    /// Reloads active workspace plugins asynchronously on the background blocking pool and
    /// refreshes the read-only global plugin catalog (`~/.floatsuite/plugins`).
    ///
    /// `active_workspace_dir` MUST be `None` when no workspace is open or the workspace is
    /// untrusted so zero plugins execute. `catalog_workspace_dir` is the workspace's
    /// `.floatsuite/plugins` path (if open) used only to check which global plugins are symlinked.
    pub fn reload_plugins(
        &self,
        active_workspace_dir: Option<PathBuf>,
        catalog_workspace_dir: Option<PathBuf>,
        disabled_ids: Option<Vec<String>>,
    ) -> u64 {
        let reload_id = self
            .plugin_reload_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let report = match disabled_ids {
                Some(ids) => mgr.reload_with_seq(reload_id, active_workspace_dir.as_deref(), &ids),
                None => mgr.reload_preserving_disabled_with_seq(
                    reload_id,
                    active_workspace_dir.as_deref(),
                ),
            };
            let plugins = mgr.list_plugins();
            let global_catalog = mgr.list_global_catalog(catalog_workspace_dir.as_deref());
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::PluginsReloaded {
                reload_id,
                plugins,
                global_catalog,
                report,
            }));
            wake();
        });
        reload_id
    }

    /// Updates plugin enabled/disabled state in-place without recompiling files from disk.
    pub fn set_disabled_plugins(&self, disabled_ids: &[String]) -> Vec<PluginInfo> {
        self.plugin_manager.set_disabled(disabled_ids);
        self.plugin_manager.list_plugins()
    }

    /// Applies updated plugin worker-pool, concurrency, timeout, and VM memory settings live.
    pub fn apply_plugin_runtime_config(
        &self,
        config: floatsuite_core::workspace::PluginRuntimeConfig,
    ) {
        self.plugin_manager.apply_runtime_config(config);
    }

    /// Sets the cross-workspace persistent plugin home root (`~/.floatsuite/plugin-home`) exposed
    /// to plugins via `floatsuite.home.*`.
    pub fn set_plugin_home_dir(&self, root: Option<PathBuf>) {
        self.plugin_manager.set_plugin_home_dir(root);
    }

    /// Installs the live workbench native dialog provider on `PluginManager` so
    /// `floatsuite.dialog.*` opens real OS file/folder pickers via the UI thread.
    pub fn enable_live_plugin_dialog_provider(&self) {
        self.plugin_manager
            .set_dialog_provider(Arc::new(WorkbenchDialogProvider {
                req_tx: self.plugin_dialog_tx.clone(),
                wake_cb: Arc::clone(&self.wake_cb),
            }));
    }

    /// Pops the next pending plugin file dialog request (if any) for the UI thread to display.
    pub fn try_recv_plugin_dialog(&self) -> Option<PendingPluginDialog> {
        self.plugin_dialog_rx.try_recv().ok()
    }

    /// Dispatches `onWorkspaceOpen(info)` asynchronously off the UI thread.
    pub fn dispatch_plugin_workspace_open(&self, info: floatsuite_plugin::LifecycleWorkspaceInfo) {
        let mgr = Arc::clone(&self.plugin_manager);
        self.runtime.spawn_blocking(move || {
            mgr.dispatch_workspace_open(info);
        });
    }

    /// Dispatches `onProxyState(state)` asynchronously off the UI thread.
    pub fn dispatch_plugin_proxy_state(&self, state: floatsuite_plugin::LifecycleProxyState) {
        let mgr = Arc::clone(&self.plugin_manager);
        self.runtime.spawn_blocking(move || {
            mgr.dispatch_proxy_state(state);
        });
    }

    /// Polls due periodic `onTick` lifecycle hooks asynchronously off the UI thread.
    pub fn dispatch_plugin_due_ticks(&self) {
        let mgr = Arc::clone(&self.plugin_manager);
        self.runtime.spawn_blocking(move || {
            let _ = mgr.dispatch_due_ticks();
        });
    }

    /// Syncs the current user AI settings snapshot into `PluginManager` so plugins can borrow
    /// configured models/profiles via `floatsuite.ai.*` without seeing raw credentials.
    pub fn set_plugin_ai_config(&self, config: floatsuite_plugin::PluginAiHostConfig) {
        self.plugin_manager.set_ai_config(config);
    }

    /// Syncs the detected GUI browsers & Moli headless snapshot into `PluginManager` for
    /// `floatsuite.browser.*`.
    pub fn set_plugin_browser_config(&self, config: floatsuite_plugin::PluginBrowserHostConfig) {
        self.plugin_manager.set_browser_config(config);
    }

    /// Scans system Chromium-based GUI browsers and optional Moli binary off the UI thread.
    pub fn scan_browsers(
        &self,
        cfg: floatsuite_core::browser::BrowserFileConfig,
        global_root: PathBuf,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let browsers = floatsuite_core::browser::detect_installed_browsers(&cfg, &global_root);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::BrowsersScanned {
                browsers,
            }));
            wake();
        });
    }

    /// Downloads and installs the official prebuilt Moli binary into `<global_root>/bin/moli(.exe)`
    /// asynchronously, reporting progress via [`BackendEvent::MoliDownloadProgress`].
    pub fn download_moli(
        &self,
        global_root: PathBuf,
        release_base_url: String,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        cancel: Arc<AtomicBool>,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let tx_prog = event_tx.clone();
            let wake_prog = wake.clone();
            let result = floatsuite_core::browser::download_moli_binary(
                &global_root,
                &release_base_url,
                &proxy_rules,
                cancel,
                move |downloaded, total, stage| {
                    let _ = tx_prog.send(RawBackendEvent::Other(
                        BackendEvent::MoliDownloadProgress {
                            downloaded,
                            total,
                            stage: stage.to_owned(),
                        },
                    ));
                    wake_prog();
                },
            )
            .await;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::MoliDownloadFinished {
                result,
            }));
            wake();
        });
    }

    /// Asynchronously checks GitHub Releases (with 302 fallback on rate limit) for a newer
    /// FloatSuite version.
    pub fn check_for_updates(
        &self,
        check_id: u64,
        current_version: String,
        cfg: floatsuite_core::updater::UpdatesFileConfig,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        manual: bool,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let result = floatsuite_core::updater::fetch_latest_release(
                &current_version,
                &cfg,
                &proxy_rules,
            )
            .await;
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::AppUpdateCheckFinished {
                    check_id,
                    manual,
                    result,
                },
            ));
            wake();
        });
    }

    /// Asynchronously downloads, SHA-256 verifies, and stages `release` beside `target`.
    #[allow(clippy::too_many_arguments)]
    pub fn download_app_update(
        &self,
        download_id: u64,
        release: floatsuite_core::updater::ReleaseInfo,
        target: floatsuite_core::updater::InstallTarget,
        cfg: floatsuite_core::updater::UpdatesFileConfig,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        bypass_mirror: bool,
        cancel: Arc<AtomicBool>,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let tx_prog = event_tx.clone();
            let wake_prog = wake.clone();
            // Coalesce high-frequency byte-chunk callbacks (~13 Hz) while always forwarding
            // stage transitions and completion immediately.
            let throttle = std::sync::Mutex::new((None::<std::time::Instant>, String::new()));
            let result = floatsuite_core::updater::download_and_stage_update(
                &release,
                &target,
                &cfg,
                &proxy_rules,
                bypass_mirror,
                cancel,
                move |downloaded, total, stage| {
                    let should_emit = if let Ok(mut guard) = throttle.lock() {
                        let now = std::time::Instant::now();
                        let stage_changed = guard.1 != stage;
                        let finished = total.is_some_and(|t| t > 0 && downloaded >= t);
                        let due = guard
                            .0
                            .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(75));
                        if stage_changed || finished || due {
                            guard.0 = Some(now);
                            if stage_changed {
                                guard.1.clear();
                                guard.1.push_str(stage);
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        true
                    };
                    if should_emit {
                        let _ = tx_prog.send(RawBackendEvent::Other(
                            BackendEvent::AppUpdateDownloadProgress {
                                download_id,
                                downloaded,
                                total,
                                stage: stage.to_owned(),
                            },
                        ));
                        wake_prog();
                    }
                },
            )
            .await;
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::AppUpdateDownloadFinished {
                    download_id,
                    result,
                },
            ));
            wake();
        });
    }

    /// Persists `UpdateCheckState` on the blocking pool so `App::update` / `App::ui` never do
    /// synchronous disk writes after an update check completes.
    pub fn save_update_check_state(&self, state: floatsuite_core::updater::UpdateCheckState) {
        let dir = self.config_dir.clone();
        self.runtime.spawn_blocking(move || {
            let _ = state.save(&dir);
        });
    }

    /// Fetches the remote Plugin Registry `index.json` asynchronously (caching on success and
    /// falling back to local cache when offline).
    pub fn fetch_plugin_store_index(
        &self,
        request_id: u64,
        registry_url: String,
        cache_path: PathBuf,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        cancel: Arc<AtomicBool>,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            match floatsuite_plugin::fetch_registry_index(&registry_url, &proxy_rules, cancel).await
            {
                Ok(index) => {
                    if let Some(parent) = cache_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Ok(json) = serde_json::to_string_pretty(&index) {
                        let _ = std::fs::write(&cache_path, json);
                    }
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::PluginStoreIndexFetched {
                            request_id,
                            result: Ok(index),
                            from_cache: false,
                        },
                    ));
                }
                Err(remote_err) => {
                    let cached = std::fs::read_to_string(&cache_path).ok().and_then(|raw| {
                        serde_json::from_str::<floatsuite_plugin::RegistryIndex>(&raw).ok()
                    });
                    if let Some(index) = cached {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::PluginStoreIndexFetched {
                                request_id,
                                result: Ok(index),
                                from_cache: true,
                            },
                        ));
                    } else {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::PluginStoreIndexFetched {
                                request_id,
                                result: Err(remote_err),
                                from_cache: false,
                            },
                        ));
                    }
                }
            }
            wake();
        });
    }

    /// Downloads a registry-listed plugin at its pinned 40-char commit SHA, verifies its SHA-256
    /// and runs a live QuickJS-NG sandbox dry-run before atomically installing into
    /// `<global_plugins_dir>/<id>.plugin/`.
    pub fn install_registry_plugin(
        &self,
        target_key: String,
        item: floatsuite_plugin::RegistryIndexEntry,
        global_plugins_dir: PathBuf,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        auto_enable: bool,
        cancel: Arc<AtomicBool>,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let outcome = async {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                std::fs::create_dir_all(&global_plugins_dir).map_err(|e| {
                    format!(
                        "创建全局插件目录 '{}' 失败: {e}",
                        global_plugins_dir.display()
                    )
                })?;
                let staging =
                    global_plugins_dir.join(format!(".staging-{}-{ts}", item.entry.id));

                let tx_prog = event_tx.clone();
                let wake_prog = wake.clone();
                let key_prog = target_key.clone();
                let expected_sha =
                    (!item.sha256.trim().is_empty()).then_some(item.sha256.as_str());
                let report = floatsuite_plugin::download_and_verify_github_plugin(
                    &item.entry.repo,
                    &item.entry.commit,
                    &item.entry.subdir,
                    Some(&item.entry),
                    expected_sha,
                    &staging,
                    &proxy_rules,
                    cancel,
                    move |stage| {
                        let _ = tx_prog.send(RawBackendEvent::Other(
                            BackendEvent::PluginStoreInstallProgress {
                                target_key: key_prog.clone(),
                                stage: stage.to_owned(),
                            },
                        ));
                        wake_prog();
                    },
                )
                .await;

                let report = match report {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&staging);
                        return Err(e);
                    }
                };
                if !report.ok {
                    let _ = std::fs::remove_dir_all(&staging);
                    return Err(format!(
                        "插件有效性校验未通过，已阻止安装：\n• {}",
                        report.errors.join("\n• ")
                    ));
                }

                let prov = floatsuite_plugin::InstalledPluginProvenance {
                    source: "registry".to_owned(),
                    id: report.id.clone(),
                    repo: item.entry.repo.clone(),
                    commit: item.entry.commit.clone(),
                    version: report.version.clone(),
                    sha256: report.sha256.clone(),
                    subdir: item.entry.subdir.clone(),
                    homepage: item.entry.homepage.clone(),
                    installed_at_ms: ts as u64,
                };
                let installed_dir = match floatsuite_plugin::install_verified_plugin_atomic(
                    &staging,
                    &global_plugins_dir,
                    &prov,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&staging);
                        return Err(e);
                    }
                };

                Ok(PluginStoreInstallOutcome {
                    id: report.id,
                    display_name: report.display_name,
                    version: report.version,
                    commit: item.entry.commit,
                    sha256: report.sha256,
                    installed_dir,
                    capabilities: report.capabilities,
                    warnings: report.warnings,
                    auto_enable,
                })
            }
            .await;

            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginStoreInstallFinished {
                    target_key,
                    result: outcome,
                },
            ));
            wake();
        });
    }

    /// Downloads any user-specified GitHub plugin repo (`owner/repo[@ref]`), runs full 5-layer
    /// QuickJS-NG sandbox verification, and atomically installs into `<global_plugins_dir>/<id>.plugin/`.
    pub fn install_github_plugin_url(
        &self,
        target_key: String,
        spec: floatsuite_plugin::GitHubRepoSpec,
        global_plugins_dir: PathBuf,
        proxy_rules: floatsuite_core::proxy_rules::ProxyRuntimeRules,
        auto_enable: bool,
        cancel: Arc<AtomicBool>,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let outcome = async {
                let slug = spec.slug();
                let git_ref = match spec.git_ref.clone() {
                    Some(r) => r,
                    None => {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::PluginStoreInstallProgress {
                                target_key: target_key.clone(),
                                stage: format!("正在解析 {slug} 默认分支最新提交..."),
                            },
                        ));
                        wake();
                        floatsuite_plugin::resolve_github_head_ref(
                            &slug,
                            &proxy_rules,
                            Arc::clone(&cancel),
                        )
                        .await
                    }
                };

                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                std::fs::create_dir_all(&global_plugins_dir).map_err(|e| {
                    format!(
                        "创建全局插件目录 '{}' 失败: {e}",
                        global_plugins_dir.display()
                    )
                })?;
                let staging = global_plugins_dir.join(format!(".staging-gh-{ts}"));

                let tx_prog = event_tx.clone();
                let wake_prog = wake.clone();
                let key_prog = target_key.clone();
                let report = floatsuite_plugin::download_and_verify_github_plugin(
                    &slug,
                    &git_ref,
                    &spec.subdir,
                    None,
                    None,
                    &staging,
                    &proxy_rules,
                    cancel,
                    move |stage| {
                        let _ = tx_prog.send(RawBackendEvent::Other(
                            BackendEvent::PluginStoreInstallProgress {
                                target_key: key_prog.clone(),
                                stage: stage.to_owned(),
                            },
                        ));
                        wake_prog();
                    },
                )
                .await;

                let report = match report {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&staging);
                        return Err(e);
                    }
                };
                if !report.ok {
                    let _ = std::fs::remove_dir_all(&staging);
                    return Err(format!(
                        "仓库 {slug}@{git_ref} 插件有效性校验未通过，已阻止安装：\n• {}",
                        report.errors.join("\n• ")
                    ));
                }

                let prov = floatsuite_plugin::InstalledPluginProvenance {
                    source: "github".to_owned(),
                    id: report.id.clone(),
                    repo: slug.clone(),
                    commit: git_ref.clone(),
                    version: report.version.clone(),
                    sha256: report.sha256.clone(),
                    subdir: spec.subdir.clone(),
                    homepage: format!("https://github.com/{slug}"),
                    installed_at_ms: ts as u64,
                };
                let installed_dir = match floatsuite_plugin::install_verified_plugin_atomic(
                    &staging,
                    &global_plugins_dir,
                    &prov,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&staging);
                        return Err(e);
                    }
                };

                Ok(PluginStoreInstallOutcome {
                    id: report.id,
                    display_name: report.display_name,
                    version: report.version,
                    commit: git_ref,
                    sha256: report.sha256,
                    installed_dir,
                    capabilities: report.capabilities,
                    warnings: report.warnings,
                    auto_enable,
                })
            }
            .await;

            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginStoreInstallFinished {
                    target_key,
                    result: outcome,
                },
            ));
            wake();
        });
    }

    /// Uninstalls a community plugin from `<global_plugins_dir>/<id>.plugin/` on a blocking thread.
    pub fn uninstall_store_plugin(&self, plugin_id: String, global_plugins_dir: PathBuf) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let result =
                floatsuite_plugin::uninstall_global_plugin(&global_plugins_dir, &plugin_id);
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginStoreUninstallFinished { plugin_id, result },
            ));
            wake();
        });
    }

    /// Returns a snapshot of the currently active Browser Console CDP session.
    pub fn active_cdp_session(&self) -> ActiveCdpSession {
        self.active_cdp
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the shared `Arc<RwLock<ActiveCdpSession>>` so background AI Agent tools can
    /// read live CDP targets and mirror logs back to `console.browser`.
    pub fn active_cdp_handle(&self) -> Arc<RwLock<ActiveCdpSession>> {
        Arc::clone(&self.active_cdp)
    }

    /// Updates the shared active Browser Console CDP session snapshot.
    pub fn set_active_cdp_session(&self, session: ActiveCdpSession) {
        let mut guard = self
            .active_cdp
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = session;
    }

    /// Updates the shared live Browser Tunnel runtime settings (`Fetch/XHR`, `:8080` header
    /// trigger, and `pre_request_js` toggle) immediately without restarting listeners.
    pub fn set_browser_tunnel_config(&self, cfg: BrowserTunnelRuntimeConfig) {
        let mut guard = self
            .browser_tunnel_cfg
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = cfg;
    }

    fn build_browser_relay(&self) -> Arc<dyn ProxyBrowserRelay> {
        Arc::new(AppBrowserRelay {
            active_cdp: Arc::clone(&self.active_cdp),
            tunnel_cfg: Arc::clone(&self.browser_tunnel_cfg),
            log_sink: self.browser_console_log_sink(),
            last_targets_refresh: Arc::clone(&self.browser_relay_last_refresh),
        })
    }

    /// Starts the dedicated Browser Tunnel HTTP/HTTPS MITM listener on `listen_addr`.
    pub fn start_browser_tunnel(&mut self, listen_addr: String) -> Result<u64, String> {
        let trimmed = listen_addr.trim().to_owned();
        if trimmed.is_empty() {
            return Err("请输入有效的隧道监听地址（如 127.0.0.1:8081）".to_owned());
        }
        let ca = self.ensure_ca()?;
        self.browser_tunnel_gen = self.browser_tunnel_gen.saturating_add(1);
        let generation = self.browser_tunnel_gen;
        self.browser_tunnel_latest_gen
            .store(generation, Ordering::Release);
        let relay = self.build_browser_relay();
        let _ = self
            .browser_tunnel_actor_tx
            .send(BrowserTunnelActorCmd::Start {
                generation,
                listen_addr: trimmed,
                ca,
                relay,
                event_tx: self.event_tx.clone(),
                wake: self.wake_callback(),
            });
        Ok(generation)
    }

    /// Stops the dedicated Browser Tunnel listener asynchronously without blocking the UI thread.
    pub fn stop_browser_tunnel(&mut self) -> u64 {
        self.browser_tunnel_gen = self.browser_tunnel_gen.saturating_add(1);
        let generation = self.browser_tunnel_gen;
        self.browser_tunnel_latest_gen
            .store(generation, Ordering::Release);
        let _ = self
            .browser_tunnel_actor_tx
            .send(BrowserTunnelActorCmd::Stop { done: None });
        generation
    }

    /// Returns a thread-safe sink callback that appends a [`BrowserConsoleEntry`] to the UI stream.
    pub fn browser_console_log_sink(&self) -> Arc<dyn Fn(BrowserConsoleEntry) + Send + Sync> {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        Arc::new(move |entry| {
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleEntryAppended(entry),
            ));
            wake();
        })
    }

    /// Probes a CDP HTTP endpoint (retrying briefly for freshly spawned Chrome/Edge processes)
    /// and emits [`BackendEvent::BrowserConsoleConnected`].
    pub fn connect_browser_console(
        &self,
        cdp_http_url: String,
        engine_label: String,
        managed_moli: bool,
    ) -> u64 {
        let session_gen = self
            .browser_console_gen
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        if !managed_moli {
            let orphaned = self
                .managed_moli
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(moli) = orphaned {
                self.runtime.spawn_blocking(move || drop(moli));
            }
        }
        let gen_counter = Arc::clone(&self.browser_console_gen);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let mut last_err = String::new();
            let mut product_ok: Option<String> = None;
            // Poll up to ~10s because freshly launched system Chrome/Edge on cold boot may take
            // a few seconds to initialize its isolated temp profile and bind the CDP port.
            for attempt in 0..40usize {
                if gen_counter.load(Ordering::Acquire) != session_gen {
                    return;
                }
                match cdp_get_version(&cdp_http_url, Duration::from_millis(1500)).await {
                    Ok(v) => {
                        let prod = v
                            .get("Browser")
                            .and_then(|s| s.as_str())
                            .unwrap_or("CDP Browser")
                            .to_owned();
                        product_ok = Some(prod);
                        break;
                    }
                    Err(e) => {
                        last_err = e;
                        if attempt < 39 {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            }
            if gen_counter.load(Ordering::Acquire) != session_gen {
                return;
            }
            let (browser_product, targets) = match product_ok {
                Some(prod) => {
                    let mut targets = Vec::new();
                    for attempt in 0..8usize {
                        if gen_counter.load(Ordering::Acquire) != session_gen {
                            return;
                        }
                        match cdp_list_targets(&cdp_http_url, Duration::from_secs(4)).await {
                            Ok(list) if !list.is_empty() => {
                                targets = list;
                                break;
                            }
                            Ok(_) if attempt < 7 => {
                                tokio::time::sleep(Duration::from_millis(160)).await;
                            }
                            _ => break,
                        }
                    }
                    (Ok(prod), targets)
                }
                None => (Err(last_err), Vec::new()),
            };
            if gen_counter.load(Ordering::Acquire) != session_gen {
                return;
            }
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleConnected {
                    session_gen,
                    cdp_http_url,
                    engine_label,
                    managed_moli,
                    browser_product,
                    targets,
                },
            ));
            wake();
        });
        session_gen
    }

    /// Launches a FloatSuite-managed headless `moli serve` CDP daemon (stopping any previous one)
    /// and emits [`BackendEvent::BrowserConsoleConnected`].
    pub fn start_managed_moli_console(&self, moli_path: PathBuf, proxy_addr: Option<String>) -> u64 {
        let session_gen = self
            .browser_console_gen
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let gen_counter = Arc::clone(&self.browser_console_gen);
        let managed_slot = Arc::clone(&self.managed_moli);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            // Stop previous managed instance first.
            {
                let mut guard = managed_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *guard = None;
            }
            if gen_counter.load(Ordering::Acquire) != session_gen {
                return;
            }
            match ManagedMoliServer::start(
                &moli_path,
                proxy_addr.as_deref(),
                false,
                Duration::from_secs(12),
            )
            .await
            {
                Ok(mut server) => {
                    if gen_counter.load(Ordering::Acquire) != session_gen {
                        server.stop();
                        return;
                    }
                    let url = server.http_endpoint().to_owned();
                    let browser_product = cdp_get_version(&url, Duration::from_secs(3))
                        .await
                        .map(|v| {
                            v.get("Browser")
                                .and_then(|s| s.as_str())
                                .unwrap_or("Moli CDP")
                                .to_owned()
                        });
                    if gen_counter.load(Ordering::Acquire) != session_gen {
                        server.stop();
                        return;
                    }
                    let mut targets = cdp_list_targets(&url, Duration::from_secs(3))
                        .await
                        .unwrap_or_default();
                    if targets.is_empty()
                        && let Ok(created) =
                            cdp_create_target(&url, "about:blank", Duration::from_secs(4))
                                .await
                    {
                        targets.push(created);
                    }
                    {
                        let mut guard = managed_slot
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if gen_counter.load(Ordering::Acquire) != session_gen {
                            server.stop();
                            return;
                        }
                        *guard = Some(server);
                    }
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserConsoleConnected {
                            session_gen,
                            cdp_http_url: url,
                            engine_label: "Moli 无头引擎 (CDP)".to_owned(),
                            managed_moli: true,
                            browser_product,
                            targets,
                        },
                    ));
                }
                Err(err) => {
                    if gen_counter.load(Ordering::Acquire) != session_gen {
                        return;
                    }
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserConsoleConnected {
                            session_gen,
                            cdp_http_url: String::new(),
                            engine_label: "Moli 无头引擎 (CDP)".to_owned(),
                            managed_moli: false,
                            browser_product: Err(err),
                            targets: Vec::new(),
                        },
                    ));
                }
            }
            wake();
        });
        session_gen
    }

    /// Terminates any FloatSuite-managed `moli serve` child process and invalidates any
    /// in-flight Browser Console connect/boot/nav/completion tasks.
    pub fn stop_managed_moli_console(&self) -> u64 {
        let session_gen = self
            .browser_console_gen
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let mut guard = self
            .managed_moli
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
        session_gen
    }

    /// Refreshes the open page/tab list for `cdp_http_url`.
    pub fn refresh_browser_console_targets(
        &self,
        cdp_http_url: String,
        select_target_id: Option<String>,
    ) {
        let session_gen = self.browser_console_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let result = cdp_list_targets(&cdp_http_url, Duration::from_secs(4)).await;
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleTargetsLoaded {
                    session_gen,
                    cdp_http_url,
                    select_target_id,
                    result,
                },
            ));
            wake();
        });
    }

    /// Opens a new browser tab on the connected CDP endpoint and refreshes the target list.
    pub fn create_browser_console_tab(&self, cdp_http_url: String, url: Option<String>) {
        let session_gen = self.browser_console_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let created_id = cdp_create_target(
                &cdp_http_url,
                url.as_deref().unwrap_or("about:blank"),
                Duration::from_secs(5),
            )
            .await
            .ok()
            .map(|t| t.id);
            let result = cdp_list_targets(&cdp_http_url, Duration::from_secs(4)).await;
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleTargetsLoaded {
                    session_gen,
                    cdp_http_url,
                    select_target_id: created_id,
                    result,
                },
            ));
            wake();
        });
    }

    /// Queries live JavaScript properties of `receiver` (or `globalThis` when empty) via CDP
    /// `Runtime.evaluate(throwOnSideEffect: true)` + `Runtime.getProperties` for DevTools autocomplete.
    pub fn complete_browser_console_properties(
        &self,
        target_id: String,
        ws_url: String,
        receiver: String,
    ) {
        let session_gen = self.browser_console_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let items = cdp_complete_properties(&ws_url, &receiver, Duration::from_millis(1200))
                .await
                .unwrap_or_default();
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleCompletionsLoaded {
                    session_gen,
                    target_id,
                    receiver,
                    items,
                },
            ));
            wake();
        });
    }

    /// Evaluates JavaScript (supporting top-level `await`) inside the specified CDP page target.
    pub fn eval_in_browser_console(
        &self,
        ws_url: String,
        code: String,
        source: BrowserConsoleSource,
        source_label: String,
        target_title: String,
    ) {
        let session_gen = self.browser_console_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let eval = cdp_eval_js(&ws_url, &code, true, Duration::from_secs(20)).await;
            let result = if !eval.ok && eval.exception.is_none() {
                Err("CDP 执行失败".to_owned())
            } else {
                Ok(eval)
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleEvalFinished {
                    session_gen,
                    source,
                    source_label,
                    target_title,
                    code,
                    result,
                },
            ));
            wake();
        });
    }

    /// Navigates the active browser tab (creating one first if none exists) and refreshes targets.
    pub fn navigate_browser_console(
        &self,
        cdp_http_url: String,
        ws_url: Option<String>,
        url: String,
    ) {
        let session_gen = self.browser_console_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let normalized_url = if url.contains("://") || url == "about:blank" {
                url.clone()
            } else {
                format!("https://{url}")
            };
            let (nav_res, select_id) = if let Some(ws) = ws_url {
                let r = cdp_navigate(&ws, &normalized_url, Duration::from_secs(15)).await;
                let mapped = if r.ok {
                    Ok(r.url)
                } else {
                    Err(r.error.unwrap_or_else(|| "页面跳转失败".to_owned()))
                };
                (mapped, None)
            } else {
                match cdp_create_target(&cdp_http_url, &normalized_url, Duration::from_secs(8))
                    .await
                {
                    Ok(t) => (Ok(t.url.clone()), Some(t.id)),
                    Err(e) => (Err(e), None),
                }
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleNavFinished {
                    session_gen,
                    url: normalized_url,
                    result: nav_res,
                },
            ));
            if let Ok(targets) = cdp_list_targets(&cdp_http_url, Duration::from_secs(4)).await {
                let _ = event_tx.send(RawBackendEvent::Other(
                    BackendEvent::BrowserConsoleTargetsLoaded {
                        session_gen,
                        cdp_http_url,
                        select_target_id: select_id,
                        result: Ok(targets),
                    },
                ));
            }
            wake();
        });
    }

    /// Replays a raw HTTP request (e.g. from Proxy queue) through the active Browser Console tab
    /// and logs the live fetch summary directly into `console.browser`.
    #[allow(clippy::too_many_arguments)]
    pub fn replay_wire_via_browser_console(
        &self,
        ws_url: String,
        target_title: String,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        pre_script: Option<String>,
        source: BrowserConsoleSource,
        source_label: String,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let req = match build_cdp_fetch_request_from_wire(&target, &raw_wire) {
                Ok(r) => r,
                Err(err) => {
                    let jump_target = match source {
                        BrowserConsoleSource::Proxy => Some(BrowserConsoleJumpTarget::Proxy),
                        BrowserConsoleSource::Agent => Some(BrowserConsoleJumpTarget::AiChat),
                        _ => None,
                    };
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                            id: 0,
                            timestamp_ms: now_unix_ms(),
                            source,
                            source_label,
                            target_title,
                            code_or_summary: format!("{} {}", target.host, target.port),
                            result_text: err,
                            value_type: "error".to_owned(),
                            console_logs: Vec::new(),
                            dialogs: Vec::new(),
                            ok: false,
                            elapsed_ms: 0,
                            detail_text: None,
                            replay_js: None,
                            jump_target,
                        }),
                    ));
                    wake();
                    return;
                }
            };
            let summary = format!("fetch({} {})", req.method, req.url);
            let replay_js = Some(build_cdp_replay_js(&req));
            let jump_target = match source {
                BrowserConsoleSource::Proxy => Some(BrowserConsoleJumpTarget::Proxy),
                BrowserConsoleSource::Agent => Some(BrowserConsoleJumpTarget::AiChat),
                _ => None,
            };
            let res =
                cdp_fetch_in_page(&ws_url, &req, pre_script.as_deref(), Duration::from_secs(25))
                    .await;
            if res.ok {
                let preview: String = res.body.chars().take(600).collect();
                let result_text = format!(
                    "HTTP {} {} ({} B, {} ms)\n{}",
                    res.status,
                    res.status_text,
                    res.body.len(),
                    res.elapsed_ms,
                    preview
                );
                let detail_text = Some(format_cdp_http_detail(&req, &target_title, Some(&res), None));
                let _ = event_tx.send(RawBackendEvent::Other(
                    BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                        id: 0,
                        timestamp_ms: now_unix_ms(),
                        source,
                        source_label,
                        target_title,
                        code_or_summary: summary,
                        result_text,
                        value_type: "http".to_owned(),
                        console_logs: Vec::new(),
                        dialogs: Vec::new(),
                        ok: res.status > 0 && res.status < 500,
                        elapsed_ms: res.elapsed_ms,
                        detail_text,
                        replay_js,
                        jump_target,
                    }),
                ));
            } else {
                let err = res
                    .error
                    .unwrap_or_else(|| "浏览器 fetch 执行失败".to_owned());
                let detail_text = Some(format_cdp_http_detail(&req, &target_title, None, Some(&err)));
                let _ = event_tx.send(RawBackendEvent::Other(
                    BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                        id: 0,
                        timestamp_ms: now_unix_ms(),
                        source,
                        source_label,
                        target_title,
                        code_or_summary: summary,
                        result_text: err,
                        value_type: "error".to_owned(),
                        console_logs: Vec::new(),
                        dialogs: Vec::new(),
                        ok: false,
                        elapsed_ms: res.elapsed_ms,
                        detail_text,
                        replay_js,
                        jump_target,
                    }),
                ));
            }
            wake();
        });
    }

    /// Performs a lightweight `mtime` scan on the background pool and reloads plugins only if changed.
    pub fn check_plugin_mtime_and_reload(
        &self,
        active_workspace_dir: Option<PathBuf>,
        catalog_workspace_dir: Option<PathBuf>,
    ) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let seq_next = self
            .plugin_reload_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.runtime.spawn_blocking(move || {
            if mgr.check_mtime_changed(active_workspace_dir.as_deref()) {
                let report = mgr.reload_preserving_disabled_with_seq(
                    seq_next,
                    active_workspace_dir.as_deref(),
                );
                let plugins = mgr.list_plugins();
                let global_catalog = mgr.list_global_catalog(catalog_workspace_dir.as_deref());
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::PluginsReloaded {
                    reload_id: seq_next,
                    plugins,
                    global_catalog,
                    report,
                }));
                wake();
            }
        });
    }

    /// Reads a workspace file (capped at `HARD_MAX_BODY_BYTES`) on the background blocking pool
    /// and invokes `onAction` for `ActionTarget::File` without blocking `App::ui`.
    pub fn run_file_plugin_action(&self, req: FilePluginActionRequest) {
        let FilePluginActionRequest {
            path,
            relative_path,
            name,
            plugin_id,
            plugin_name,
            action_id,
            action_title,
        } = req;
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let workspace_gen = self.workspace_gen();
        self.runtime.spawn_blocking(move || {
            let result = match std::fs::metadata(&path) {
                Ok(meta) if meta.len() > HARD_MAX_BODY_BYTES as u64 => Err(format!(
                    "文件体积超过插件处理上限 ({} MiB)",
                    HARD_MAX_BODY_BYTES / (1024 * 1024)
                )),
                Ok(_) => match std::fs::read(&path) {
                    Ok(bytes) => {
                        let is_http = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
                        let is_resp = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("resp"));
                        let request = if is_http {
                            let text = String::from_utf8_lossy(&bytes);
                            crate::state::parse_raw_http_request_to_doc(&text, None)
                                .map(|doc| crate::state::http_doc_to_action_request(&doc))
                        } else if is_resp {
                            let sibling_http = path.with_extension("http");
                            std::fs::read_to_string(&sibling_http)
                                .ok()
                                .and_then(|text| {
                                    crate::state::parse_raw_http_request_to_doc(&text, None)
                                })
                                .map(|doc| crate::state::http_doc_to_action_request(&doc))
                        } else {
                            None
                        };
                        let response = if is_resp {
                            crate::state::parse_raw_http_response_to_action_data(&bytes)
                        } else if is_http {
                            let sibling_resp = path.with_extension("resp");
                            std::fs::read(&sibling_resp).ok().and_then(|rb| {
                                crate::state::parse_raw_http_response_to_action_data(&rb)
                            })
                        } else {
                            None
                        };
                        let target = if is_http && request.is_some() {
                            ActionTarget::HistoryRequest
                        } else if is_resp && response.is_some() {
                            ActionTarget::HistoryResponse
                        } else {
                            ActionTarget::File
                        };
                        let ctx = ActionContext {
                            target,
                            history: None,
                            request,
                            response,
                            file: Some(ActionFileData {
                                path,
                                relative_path,
                                name,
                                bytes: Arc::from(bytes.into_boxed_slice()),
                            }),
                            folder: None,
                            selection: None,
                        };
                        mgr.run_action(&plugin_id, &action_id, ctx).map(Box::new)
                    }
                    Err(err) => Err(format!("读取文件失败: {err}")),
                },
                Err(err) => Err(format!("读取文件失败: {err}")),
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginActionFinished {
                    workspace_gen,
                    plugin_name,
                    action_title,
                    repeater_tab_id: None,
                    proxy_req_id: None,
                    selection_target: None,
                    result,
                },
            ));
            wake();
        });
    }

    /// Persists a text file asynchronously on the background blocking pool (used by
    /// debounced Repeater auto-save so `App::ui` never blocks on disk IO).
    pub fn write_text_file_async(&self, path: PathBuf, content: String) {
        self.runtime.spawn_blocking(move || {
            let _ = std::fs::write(&path, content);
        });
    }

    /// Atomically persists `<workspace_root>/.floatsuite/session.json` on the background pool.
    pub fn save_workspace_session_async(
        &self,
        workspace_root: PathBuf,
        session: floatsuite_core::session::WorkspaceSession,
    ) {
        self.runtime.spawn_blocking(move || {
            let _ = floatsuite_core::session::save_workspace_session(&workspace_root, &session);
        });
    }

    /// Atomically persists a request's Fuzz results cache on the background blocking pool.
    pub fn save_fuzz_results_async(
        &self,
        workspace_root: PathBuf,
        req_path: PathBuf,
        cache: floatsuite_core::session::PersistedFuzzRunCache,
    ) {
        self.runtime.spawn_blocking(move || {
            let _ = floatsuite_core::session::save_fuzz_results_cache(
                &workspace_root,
                &req_path,
                &cache,
            );
        });
    }

    /// Removes a request's persisted Fuzz results cache on the background blocking pool.
    pub fn remove_fuzz_results_async(&self, workspace_root: PathBuf, req_path: PathBuf) {
        self.runtime.spawn_blocking(move || {
            floatsuite_core::session::remove_fuzz_results_cache(&workspace_root, &req_path);
        });
    }

    /// Loads a request's persisted Fuzz results cache asynchronously without blocking the UI thread.
    pub fn load_fuzz_results_async(
        &self,
        workspace_gen: u64,
        rep_id: u64,
        workspace_root: PathBuf,
        req_path: PathBuf,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            if let Ok(Some(cache)) =
                floatsuite_core::session::load_fuzz_results_cache(&workspace_root, &req_path)
                && !cache.items.is_empty()
            {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzResultsLoaded {
                    workspace_gen,
                    rep_id,
                    cache,
                }));
                wake();
            }
        });
    }

    /// Runs a plugin right-click `onAction` asynchronously on the background blocking pool.
    #[allow(clippy::too_many_arguments)]
    pub fn run_plugin_action(
        &self,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        repeater_tab_id: Option<u64>,
        proxy_req_id: Option<u64>,
        selection_target: Option<PluginSelectionTarget>,
        ctx: ActionContext,
    ) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let workspace_gen = self.workspace_gen();
        self.runtime.spawn_blocking(move || {
            let result = mgr.run_action(&plugin_id, &action_id, ctx).map(Box::new);
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginActionFinished {
                    workspace_gen,
                    plugin_name,
                    action_title,
                    repeater_tab_id,
                    proxy_req_id,
                    selection_target,
                    result,
                },
            ));
            wake();
        });
    }

    /// Executes `render(ctx)` for a plugin asynchronously on the blocking pool and delivers the
    /// resulting declarative UI snapshot via [`BackendEvent::PluginPageRendered`].
    pub fn render_plugin_page(&self, render_id: u64, plugin_id: String, ctx: PluginUiContext) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let workspace_gen = self.workspace_gen();
        self.runtime.spawn_blocking(move || {
            let state_rev = mgr.plugin_state_revision(&plugin_id);
            let result = mgr.render_plugin(&plugin_id, ctx);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::PluginPageRendered {
                workspace_gen,
                render_id,
                plugin_id,
                state_rev,
                result,
            }));
            wake();
        });
    }

    /// Executes `onEvent(eventId, payload, ctx)` + re-render asynchronously on the blocking pool.
    pub fn dispatch_plugin_ui_event(
        &self,
        render_id: u64,
        plugin_id: String,
        event_id: String,
        payload: serde_json::Value,
        ctx: PluginUiContext,
    ) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let workspace_gen = self.workspace_gen();
        self.runtime.spawn_blocking(move || {
            let result = mgr
                .dispatch_plugin_event(&plugin_id, &event_id, payload, ctx)
                .map(Box::new);
            let state_rev = mgr.plugin_state_revision(&plugin_id);
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginPageEventFinished {
                    workspace_gen,
                    render_id,
                    plugin_id,
                    state_rev,
                    result,
                },
            ));
            wake();
        });
    }

    /// Returns recent log entries recorded for `plugin_id`.
    pub fn plugin_logs(&self, plugin_id: &str) -> Vec<PluginLogEntry> {
        self.plugin_manager.logs_for_plugin(plugin_id)
    }

    /// Clears recorded logs for `plugin_id`.
    pub fn clear_plugin_logs(&self, plugin_id: &str) {
        self.plugin_manager.clear_logs(plugin_id);
    }

    /// Installs the `cpui::Waker` used by background workers to schedule UI wakeups.
    pub fn set_waker(&self, waker: Waker) {
        {
            let mut guard = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = Some(waker);
        }
        if !self.event_rx.is_empty() || !self.proxy_ctl_rx.is_empty() {
            (self.wake_cb)();
        }
    }

    /// Returns a shared, lock-free coalescing callback that wakes the `cpui` event loop
    /// at most once per UI drain cycle (zero heap allocation per call).
    pub fn wake_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.wake_cb)
    }

    fn wake_now(&self) {
        (self.wake_cb)();
    }

    /// Returns the global configuration directory managed by this bridge.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Returns the expected path to the global Root CA PEM certificate.
    pub fn ca_cert_path(&self) -> PathBuf {
        self.config_dir.join("ca").join(CA_CERT_FILENAME)
    }

    /// Returns the cached SHA-256 fingerprint of the global Root CA if already generated.
    pub fn ca_cert_sha256(&self) -> Option<&str> {
        self.ca_cert_sha256.as_deref()
    }

    /// Loads or generates the global Root CA lazily and caches it in memory.
    pub fn ensure_ca(&mut self) -> Result<Arc<CaAuthority>, String> {
        if let Some(ca) = &self.ca {
            if self.ca_cert_sha256.is_none() {
                self.ca_cert_sha256 = Some(ca.ca_cert_sha256());
            }
            return Ok(Arc::clone(ca));
        }
        let ca_dir = self.config_dir.join("ca");
        let ca = CaAuthority::load_or_generate(&ca_dir)
            .map(Arc::new)
            .map_err(|err| format!("加载/生成 CA 证书失败: {err}"))?;
        self.ca_cert_sha256 = Some(ca.ca_cert_sha256());
        self.ca = Some(Arc::clone(&ca));
        Ok(ca)
    }

    /// Exports the global Root CA certificate in PEM format.
    pub fn export_ca_pem(&mut self, dest: &Path) -> Result<(), String> {
        let ca = self.ensure_ca()?;
        ca.export_pem(dest)
            .map_err(|err| format!("导出 PEM 证书失败: {err}"))
    }

    /// Exports the global Root CA certificate in DER format.
    pub fn export_ca_der(&mut self, dest: &Path) -> Result<(), String> {
        let ca = self.ensure_ca()?;
        ca.export_der(dest)
            .map_err(|err| format!("导出 DER 证书失败: {err}"))
    }

    /// Opens the workspace's SQLite WAL `HistoryStore`.
    ///
    /// Opens the new database before tearing down the previous workspace so a failure
    /// preserves the currently active workspace store and proxy state.
    /// Sends an OpenAI-compatible Chat Completions request (SSE streaming with JSON fallback and
    /// optional multi-round workspace tool calling) on the Tokio runtime.
    pub fn send_ai_chat(
        &self,
        request_id: u64,
        cfg: AiChatConfig,
        messages: Vec<AiWireMessage>,
        workspace_ctx: Option<AiWorkspaceContext>,
    ) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (retry_now_tx, retry_now_rx) = watch::channel(0u64);
        {
            let mut guard = self
                .ai_cancel_txs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(prev) = guard.insert(request_id, cancel_tx) {
                let _ = prev.send(true);
            }
        }
        {
            let mut guard = self
                .ai_retry_now_txs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.insert(request_id, retry_now_tx);
        }
        let cancel_map = Arc::clone(&self.ai_cancel_txs);
        let retry_now_map = Arc::clone(&self.ai_retry_now_txs);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let workspace_gen = self.workspace_gen();
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        let mcp_manager = Arc::clone(&self.mcp_manager);
        let global_mcp_path = self.config_dir.join("agents").join("mcp.json");
        let mcp_ws_root = workspace_ctx
            .as_ref()
            .map(|c| c.workspace_root.clone());
        let mcp_ws_trusted = workspace_ctx
            .as_ref()
            .is_some_and(|c| c.allow_workspace_writes);
        let workspace_ctx = workspace_ctx.map(|mut ctx| {
            let approve_tx = event_tx.clone();
            let approve_wake = Arc::clone(&wake);
            let approve_cancel = cancel_rx.clone();
            ctx.global_write_approver = Some(Arc::new(move |request| {
                let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                if approve_tx
                    .send(RawBackendEvent::Other(
                        BackendEvent::AiWriteApprovalRequested {
                            request_id,
                            request,
                            reply_tx,
                        },
                    ))
                    .is_err()
                {
                    return ai_tools::AiWriteApprovalDecision::Deny;
                }
                approve_wake();
                loop {
                    if *approve_cancel.borrow() {
                        return ai_tools::AiWriteApprovalDecision::Deny;
                    }
                    match reply_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(decision) => return decision,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            return ai_tools::AiWriteApprovalDecision::Deny;
                        }
                    }
                }
            }));
            let notice_tx = event_tx.clone();
            let notice_wake = Arc::clone(&wake);
            ctx.notice_sink = Some(Arc::new(move |notice| {
                let _ = notice_tx.send(RawBackendEvent::Other(
                    BackendEvent::AiNoticeRequested {
                        request_id,
                        title: notice.title,
                        message: notice.message,
                        tone: notice.tone,
                    },
                ));
                notice_wake();
            }));
            let wb_tx = event_tx.clone();
            let wb_wake = Arc::clone(&wake);
            let wb_cancel = cancel_rx.clone();
            ctx.workbench_dispatcher = Some(Arc::new(move |cmd| {
                let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                if wb_tx
                    .send(RawBackendEvent::Other(BackendEvent::AiWorkbenchRequest {
                        cmd,
                        reply_tx,
                    }))
                    .is_err()
                {
                    return Err("工作台事件通道已关闭".to_owned());
                }
                wb_wake();
                let deadline = Instant::now() + Duration::from_secs(35);
                loop {
                    if *wb_cancel.borrow() {
                        return Err("AI 会话已取消".to_owned());
                    }
                    if Instant::now() >= deadline {
                        return Err("等待工作台响应超时".to_owned());
                    }
                    match reply_rx.recv_timeout(Duration::from_millis(40)) {
                        Ok(res) => return res,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            return Err("工作台未返回结果".to_owned());
                        }
                    }
                }
            }));
            ctx
        });
        self.runtime.spawn(async move {
            let mcp_statuses = mcp_manager
                .sync_from_disk(
                    &global_mcp_path,
                    mcp_ws_root.as_deref(),
                    mcp_ws_trusted,
                    upstream_rules.clone(),
                )
                .await;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::McpStatusUpdated {
                servers: mcp_statuses,
            }));
            wake();

            let delta_tx = event_tx.clone();
            let delta_wake = Arc::clone(&wake);
            let usage_tx = event_tx.clone();
            let usage_wake = Arc::clone(&wake);
            let tool_tx = event_tx.clone();
            let tool_wake = Arc::clone(&wake);
            let mut_tx = event_tx.clone();
            let mut_wake = Arc::clone(&wake);
            let compact_tx = event_tx.clone();
            let compact_wake = Arc::clone(&wake);
            let retry_tx = event_tx.clone();
            let retry_wake = Arc::clone(&wake);
            let outcome = send_ai_chat_agent_loop_async(
                &cfg,
                &messages,
                workspace_ctx,
                Some(mcp_manager),
                upstream_rules,
                cancel_rx,
                retry_now_rx,
                move |content, reasoning, tool_est_tokens| {
                    let _ = delta_tx.send(RawBackendEvent::Other(BackendEvent::AiChatDelta {
                        request_id,
                        content,
                        reasoning,
                        tool_est_tokens,
                    }));
                    delta_wake();
                },
                move |usage| {
                    let _ = usage_tx.send(RawBackendEvent::Other(BackendEvent::AiChatUsage {
                        request_id,
                        usage,
                    }));
                    usage_wake();
                },
                move |call_id, name, summary, output_preview, output_detail, ok, done| {
                    let _ = tool_tx.send(RawBackendEvent::Other(BackendEvent::AiToolCallEvent {
                        request_id,
                        call_id,
                        name,
                        summary,
                        output_preview,
                        output_detail,
                        ok,
                        done,
                    }));
                    tool_wake();
                },
                move |path| {
                    let _ = mut_tx.send(RawBackendEvent::Other(BackendEvent::AiWorkspaceMutated {
                        workspace_gen,
                        paths: vec![path],
                    }));
                    mut_wake();
                },
                move |stats| {
                    let _ = compact_tx.send(RawBackendEvent::Other(
                        BackendEvent::AiChatInLoopCompacted {
                            request_id,
                            tokens_before: stats.tokens_before,
                            tokens_after: stats.tokens_after,
                            freed_tokens: stats.freed_tokens,
                            compacted_messages: stats.compacted_messages,
                        },
                    ));
                    compact_wake();
                },
                move |attempt, delay_secs, error| {
                    let _ = retry_tx.send(RawBackendEvent::Other(BackendEvent::AiChatRetrying {
                        request_id,
                        attempt,
                        delay_secs,
                        error,
                    }));
                    retry_wake();
                },
            )
            .await;
            {
                let mut guard = cancel_map
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.remove(&request_id);
            }
            {
                let mut guard = retry_now_map
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.remove(&request_id);
            }
            let (cancelled, hit_tool_round_limit, truncated_by_length, rounds_used, result) =
                match outcome {
                    Ok(meta) => (
                        false,
                        meta.hit_tool_round_limit,
                        meta.truncated_by_length,
                        meta.rounds_used,
                        Ok(()),
                    ),
                    Err((true, _)) => (true, false, false, 0, Ok(())),
                    Err((false, err)) => (false, false, false, 0, Err(err)),
                };
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiChatFinished {
                request_id,
                cancelled,
                hit_tool_round_limit,
                truncated_by_length,
                rounds_used,
                result,
            }));
            wake();
        });
    }

    /// Streams a read-only ephemeral `/btw` side question using a snapshot of the current chat
    /// context (no tool calling, no `.chat` mutation, independent cancellation from main chat).
    pub fn ask_ai_btw(&self, request_id: u64, cfg: AiChatConfig, messages: Vec<AiWireMessage>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut guard = self
                .btw_cancel_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((_, prev_tx)) = guard.replace((request_id, cancel_tx)) {
                let _ = prev_tx.send(true);
            }
        }
        let event_tx = self.event_tx.clone();
        let delta_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let delta_wake = self.wake_callback();
        let cancel_slot = Arc::clone(&self.btw_cancel_tx);
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        self.runtime.spawn(async move {
            let wire_values: Vec<serde_json::Value> =
                messages.iter().map(AiWireMessage::to_json).collect();
            let opts = AiRoundPayloadOpts::for_agent_loop(false);
            let mut on_delta = move |text_delta: String, reasoning_delta: String, _tok_s: f32| {
                let _ = delta_tx.send(RawBackendEvent::Other(BackendEvent::AiBtwDelta {
                    request_id,
                    text_delta,
                    reasoning_delta,
                }));
                delta_wake();
            };
            let mut noop_usage = |_: AiUsageReport| {};
            let res = send_ai_chat_round_async(
                &cfg,
                &wire_values,
                &opts,
                &[],
                0,
                upstream_rules,
                cancel_rx,
                &mut on_delta,
                &mut noop_usage,
            )
            .await;
            {
                let mut guard = cancel_slot.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.as_ref().is_some_and(|(id, _)| *id == request_id) {
                    *guard = None;
                }
            }
            let (cancelled, result) = match res {
                Ok(_) => (false, Ok(())),
                Err((true, _, _)) => (true, Ok(())),
                Err((false, _, err)) => (false, Err(err)),
            };
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiBtwFinished {
                request_id,
                cancelled,
                result,
            }));
            wake();
        });
    }

    /// Cancels any active `/btw` ephemeral side-question stream.
    pub fn cancel_ai_btw(&self) {
        let mut guard = self
            .btw_cancel_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, tx)) = guard.take() {
            let _ = tx.send(true);
        }
    }

    /// Asynchronously summarizes earlier AI conversation turns via the configured OpenAI-compatible
    /// endpoint (with graceful deterministic fallback for auto-compaction).
    #[allow(clippy::too_many_arguments)]
    pub fn compact_ai_context(
        &self,
        request_id: u64,
        session_gen: u64,
        cfg: AiChatConfig,
        summarize_messages: Vec<AiWireMessage>,
        fallback_summary: String,
        auto: bool,
        compacted_count: usize,
        keep_tail: usize,
        tokens_before: u64,
    ) {
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        self.runtime.spawn(async move {
            let mut compact_cfg = cfg;
            compact_cfg.reasoning_effort.clear();
            if compact_cfg.max_tokens == 0 || compact_cfg.max_tokens > 3072 {
                compact_cfg.max_tokens = 3072;
            }
            let wire_values: Vec<serde_json::Value> = summarize_messages
                .iter()
                .map(AiWireMessage::to_json)
                .collect();
            let mut noop_delta = |_: String, _: String, _: f32| {};
            let mut noop_usage = |_: AiUsageReport| {};
            let compact_opts = AiRoundPayloadOpts::for_compaction();
            let res = send_ai_chat_round_async(
                &compact_cfg,
                &wire_values,
                &compact_opts,
                &[],
                0,
                upstream_rules,
                cancel_rx,
                &mut noop_delta,
                &mut noop_usage,
            )
            .await;
            let result = match res {
                Ok(out) if !out.content.trim().is_empty() => Ok(out.content.trim().to_owned()),
                Ok(_) if auto => Ok(fallback_summary),
                Ok(_) => Err("上下文压缩未返回有效摘要".to_owned()),
                Err((_, _, _)) if auto => Ok(fallback_summary),
                Err((_, _, err)) => Err(format!("压缩上下文失败: {err}")),
            };
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiContextCompacted {
                request_id,
                session_gen,
                auto,
                compacted_count,
                keep_tail,
                tokens_before,
                result,
            }));
            wake();
        });
    }

    /// Loads `.floatsuite/chat/*.chat` JSONL conversation summaries on the background pool,
    /// optionally hydrating the newest session's messages for automatic resume.
    pub fn load_ai_sessions(&self, auto_select_latest: bool) {
        let Some(chat_dir) = self.workspace_chat_dir.clone() else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let load_seq = self
            .ai_sessions_load_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let chat_files = list_chat_files(&chat_dir);
            let sessions = chat_summaries_to_ai_sessions(&chat_files);
            let mut auto_select = None;
            if auto_select_latest
                && let Some(first) = chat_files.first()
            {
                let sid = chat_path_session_id(&first.path);
                match read_chat_file_checked(&first.path) {
                    Ok(checked) => {
                        auto_select = Some((
                            sid,
                            first.path.clone(),
                            chat_messages_to_persisted(checked.doc.messages),
                            checked.corrupt_lines,
                        ));
                    }
                    Err(err) => {
                        let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::Error(
                            format!("读取最近对话文件失败: {err}"),
                        )));
                    }
                }
            }
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiSessionsLoaded {
                workspace_gen,
                load_seq,
                sessions,
                chat_files,
                auto_select,
            }));
            wake();
        });
    }

    /// Loads all persisted messages for a specific `.chat` JSONL file on the background pool.
    pub fn load_ai_session_messages(
        &self,
        session_gen: u64,
        session_id: i64,
        chat_path: PathBuf,
    ) {
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime
            .spawn_blocking(move || match read_chat_file_checked(&chat_path) {
                Ok(checked) => {
                    let messages = chat_messages_to_persisted(checked.doc.messages);
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::AiSessionMessagesLoaded {
                            workspace_gen,
                            session_gen,
                            session_id,
                            chat_path,
                            messages,
                            corrupt_lines: checked.corrupt_lines,
                        },
                    ));
                    wake();
                }
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::Error(format!(
                        "读取对话文件失败: {err}"
                    ))));
                    wake();
                }
            });
    }

    /// Persists an AI session synchronously to `<chat_dir>/<title>.chat`, renaming placeholder
    /// `新对话.chat` files once a real title is derived. Used by both [`Self::save_ai_session`]
    /// and shutdown/workspace-switch flushes so in-flight agent progress is never lost.
    pub fn save_ai_session_to_disk(
        chat_dir: &Path,
        existing_path: Option<&Path>,
        title: &str,
        messages: Vec<PersistedAiMessage>,
    ) -> Result<(PathBuf, Option<PathBuf>), String> {
        let now = now_unix_secs();
        let clean_title = if title.trim().is_empty() {
            "新对话".to_owned()
        } else {
            title.trim().to_owned()
        };

        let prev_meta = match existing_path {
            Some(old) if old.exists() => match read_chat_file_checked(old) {
                Ok(checked) if checked.corrupt_lines > 0 => {
                    return Err(format!(
                        "对话文件包含 {} 行损坏记录，已阻止自动覆写以防数据丢失: {}",
                        checked.corrupt_lines,
                        old.display()
                    ));
                }
                Ok(checked) => Some(checked.doc.meta),
                Err(err) => {
                    return Err(format!(
                        "读取对话文件失败，已阻止自动覆写以防数据丢失: {err}"
                    ));
                }
            },
            _ => None,
        };

        let (target_path, old_to_remove) = match existing_path {
            Some(old) => {
                let old_stem = old.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let is_placeholder = old_stem == "新对话"
                    || old_stem == "新会话"
                    || old_stem.starts_with("新对话 (")
                    || old_stem.starts_with("新会话 (");
                let has_real_title = clean_title != "新对话" && clean_title != "新会话";
                if is_placeholder && has_real_title {
                    let renamed = unique_chat_path(chat_dir, &clean_title, Some(old));
                    let remove = (renamed != old).then(|| old.to_path_buf());
                    (renamed, remove)
                } else {
                    (old.to_path_buf(), None)
                }
            }
            None => (unique_chat_path(chat_dir, &clean_title, None), None),
        };

        let effective_title = match &prev_meta {
            Some(m) if old_to_remove.is_none() && existing_path.is_some() => {
                let stem = target_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&m.title);
                if stem.is_empty() {
                    m.title.clone()
                } else {
                    stem.to_owned()
                }
            }
            _ => {
                let sanitized = sanitize_chat_filename(&clean_title);
                if sanitized.is_empty() {
                    clean_title
                } else {
                    sanitized
                }
            }
        };

        let meta = ChatFileMeta {
            id: prev_meta
                .as_ref()
                .map(|m| m.id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(new_chat_id),
            title: effective_title,
            created_at: prev_meta
                .as_ref()
                .map(|m| m.created_at)
                .filter(|&c| c > 0)
                .unwrap_or(now),
            updated_at: now,
            model: prev_meta.as_ref().and_then(|m| m.model.clone()),
            reasoning_effort: prev_meta.as_ref().and_then(|m| m.reasoning_effort.clone()),
        };
        let doc = ChatFileDocument {
            meta,
            messages: persisted_to_chat_messages(messages),
        };

        write_chat_file(&target_path, &doc).map_err(|err| format!("保存对话文件失败: {err}"))?;
        if let Some(old_rm) = &old_to_remove
            && old_rm.exists()
        {
            let _ = std::fs::remove_file(old_rm);
        }
        Ok((target_path, old_to_remove))
    }

    /// Persists an AI session as JSONL to `<workspace>/.floatsuite/chat/<title>.chat` on the
    /// background pool. Renames placeholder `新对话.chat` files once a real title is derived.
    pub fn save_ai_session(
        &self,
        existing_path: Option<PathBuf>,
        session_gen: u64,
        title: String,
        messages: Vec<PersistedAiMessage>,
    ) {
        let workspace_gen = self.workspace_gen();
        let Some(chat_dir) = self.workspace_chat_dir.clone() else {
            let _ = self
                .event_tx
                .send(RawBackendEvent::Other(BackendEvent::AiSessionSaved {
                    workspace_gen,
                    session_gen,
                    session_id: None,
                    saved_path: None,
                    old_path: existing_path,
                    sessions: None,
                    chat_files: None,
                }));
            self.wake_now();
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let (saved_id, saved_path, old_path_out, sessions, chat_files) =
                match Self::save_ai_session_to_disk(
                    &chat_dir,
                    existing_path.as_deref(),
                    &title,
                    messages,
                ) {
                    Ok((target_path, old_to_remove)) => {
                        let list = list_chat_files(&chat_dir);
                        let sess = chat_summaries_to_ai_sessions(&list);
                        let sid = chat_path_session_id(&target_path);
                        (
                            Some(sid),
                            Some(target_path),
                            old_to_remove.or(existing_path),
                            Some(sess),
                            Some(list),
                        )
                    }
                    Err(err) => {
                        let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::Error(err)));
                        (None, None, existing_path, None, None)
                    }
                };

            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiSessionSaved {
                workspace_gen,
                session_gen,
                session_id: saved_id,
                saved_path,
                old_path: old_path_out,
                sessions,
                chat_files,
            }));
            wake();
        });
    }

    /// Deletes a `.chat` JSONL session file on the background pool and refreshes the session list.
    pub fn delete_ai_session(&self, chat_path: PathBuf) {
        let Some(chat_dir) = self.workspace_chat_dir.clone() else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let load_seq = self
            .ai_sessions_load_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let _ = std::fs::remove_file(&chat_path);
            let chat_files = list_chat_files(&chat_dir);
            let sessions = chat_summaries_to_ai_sessions(&chat_files);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiSessionsLoaded {
                workspace_gen,
                load_seq,
                sessions,
                chat_files,
                auto_select: None,
            }));
            wake();
        });
    }

    /// Immediately wakes a sleeping retry backoff timer for `request_id` so the next attempt
    /// runs without waiting for the remaining countdown.
    pub fn trigger_ai_retry_now(&self, request_id: u64) {
        let guard = self
            .ai_retry_now_txs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = guard.get(&request_id) {
            let next = tx.borrow().wrapping_add(1);
            let _ = tx.send(next);
        }
    }

    /// Cancels a specific in-flight AI chat completion request by `request_id`.
    pub fn cancel_ai_chat_request(&self, request_id: u64) {
        let mut guard = self
            .ai_cancel_txs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = guard.remove(&request_id) {
            let _ = tx.send(true);
        }
        let mut retry_guard = self
            .ai_retry_now_txs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        retry_guard.remove(&request_id);
    }

    /// Cancels all currently active AI chat completion requests (used on workspace close/switch).
    pub fn cancel_ai_chat(&self) {
        let mut guard = self
            .ai_cancel_txs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (_, tx) in guard.drain() {
            let _ = tx.send(true);
        }
        let mut retry_guard = self
            .ai_retry_now_txs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        retry_guard.clear();
    }

    /// Tests connectivity to `{base_url}/models` with `cfg` and reports `(models, elapsed_ms)`.
    pub fn test_ai_connection(&self, request_id: u64, cfg: AiChatConfig) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        self.runtime.spawn(async move {
            let started = Instant::now();
            let outcome = fetch_ai_models_async(&cfg, upstream_rules)
                .await
                .map(|models| (models, u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)));
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiConnectionTested {
                request_id,
                result: outcome,
            }));
            wake();
        });
    }

    /// Fetches the available model ids from `GET {base_url}/models` asynchronously.
    pub fn fetch_ai_models(&self, request_id: u64, cfg: AiChatConfig) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        self.runtime.spawn(async move {
            let outcome = fetch_ai_models_async(&cfg, upstream_rules).await;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiModelsFetched {
                request_id,
                result: outcome,
            }));
            wake();
        });
    }

    /// Fetches (with process-wide per-URL caching) the models.dev catalog and matches the model.
    pub fn lookup_ai_model_info(
        &self,
        request_id: u64,
        models_dev_url: String,
        base_url: String,
        model: String,
        force_refresh: bool,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let cache = Arc::clone(&self.models_dev_cache);
        let upstream_rules = Some(self.desired_proxy_rules.clone());
        self.runtime.spawn(async move {
            let outcome = lookup_ai_model_info_async(
                cache,
                &models_dev_url,
                &base_url,
                &model,
                force_refresh,
                upstream_rules,
            )
            .await;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::AiModelInfoFetched {
                request_id,
                result: outcome,
            }));
            wake();
        });
    }

    /// Loads a SQLite database's read-only schema on the background blocking pool.
    pub fn load_sqlite_schema(&self, tab_id: u64, request_id: u64, path: PathBuf) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let result = load_sqlite_schema(&path);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SqliteSchemaLoaded {
                tab_id,
                request_id,
                result,
            }));
            wake();
        });
    }

    /// Queries one paginated slice of a SQLite table in strict read-only mode on the background pool.
    pub fn query_sqlite_page(
        &self,
        tab_id: u64,
        request_id: u64,
        path: PathBuf,
        query: SqlitePageQuery,
    ) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let result = query_sqlite_page(&path, &query);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SqlitePageLoaded {
                tab_id,
                request_id,
                result,
            }));
            wake();
        });
    }

    pub fn open_workspace_store(
        &mut self,
        workspace: &Workspace,
    ) -> Result<Arc<HistoryStore>, String> {
        let next_gen = self.workspace_gen().saturating_add(1);
        self.open_workspace_store_with_gen(workspace, next_gen)
    }

    /// Opens the workspace's SQLite WAL `HistoryStore`, attaches `<workspace>/.floatsuite/data`
    /// for per-plugin isolated storage, and stamps `workspace_gen` onto the workspace watcher
    /// and all subsequent workspace-scoped async events atomically.
    pub fn open_workspace_store_with_gen(
        &mut self,
        workspace: &Workspace,
        workspace_gen: u64,
    ) -> Result<Arc<HistoryStore>, String> {
        let store = HistoryStore::open(&workspace.history_db_path())
            .map(Arc::new)
            .map_err(|err| format!("打开历史数据库失败: {err}"))?;
        self.close_workspace();
        self.workspace_gen.store(workspace_gen, Ordering::Release);
        self.history_store = Some(Arc::clone(&store));
        self.workspace_chat_dir = Some(workspace.chat_dir());
        self.plugin_manager.set_history_store(Some(Arc::clone(&store)));
        self.plugin_manager
            .set_workspace_root(Some(workspace.root.clone()));
        self.plugin_manager
            .set_workspace_data_dir(Some(workspace.data_dir()));
        self.start_workspace_watch(&workspace.root);
        Ok(store)
    }

    /// Spawns a lightweight background poller for global `~/.floatsuite` changes so edits to
    /// global config files or plugins hot-reload in real time without blocking the UI thread.
    fn start_global_watch(&mut self, root: &Path) {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.global_watch_cancel.replace(Arc::clone(&cancel)) {
            prev.store(true, Ordering::Release);
        }
        let root_owned = root.to_path_buf();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let Ok(initial_state) =
                tokio::task::spawn_blocking(move || WorkspaceWatchState::new(root_owned)).await
            else {
                return;
            };
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let mut state = Some(initial_state);
            let mut idle_interval_ms = 1_000u64;
            loop {
                tokio::time::sleep(Duration::from_millis(idle_interval_ms)).await;
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let Some(mut cur_state) = state.take() else {
                    break;
                };
                let Ok((next_state, paths)) = tokio::task::spawn_blocking(move || {
                    let paths = cur_state.poll_changes();
                    (cur_state, paths)
                })
                .await
                else {
                    break;
                };
                state = Some(next_state);
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if !paths.is_empty() {
                    idle_interval_ms = 600;
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::GlobalFilesChanged { paths },
                    ));
                    wake();
                } else {
                    idle_interval_ms = (idle_interval_ms + 300).min(2_000);
                }
            }
        });
    }

    /// Spawns a lightweight background poller that detects filesystem changes inside the
    /// workspace and emits [`BackendEvent::WorkspaceFilesChanged`] without running synchronous
    /// directory scans on the UI thread.
    fn start_workspace_watch(&mut self, root: &Path) {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.workspace_watch_cancel.replace(Arc::clone(&cancel)) {
            prev.store(true, Ordering::Release);
        }
        let root_owned = root.to_path_buf();
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let Ok(initial_state) =
                tokio::task::spawn_blocking(move || WorkspaceWatchState::new(root_owned)).await
            else {
                return;
            };
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let mut state = Some(initial_state);
            let mut idle_interval_ms = 1_000u64;
            loop {
                tokio::time::sleep(Duration::from_millis(idle_interval_ms)).await;
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let Some(mut cur_state) = state.take() else {
                    break;
                };
                let Ok((next_state, paths)) = tokio::task::spawn_blocking(move || {
                    let paths = cur_state.poll_changes();
                    (cur_state, paths)
                })
                .await
                else {
                    break;
                };
                state = Some(next_state);
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if !paths.is_empty() {
                    idle_interval_ms = 600;
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceFilesChanged {
                            workspace_gen,
                            paths,
                        },
                    ));
                    wake();
                } else {
                    idle_interval_ms = (idle_interval_ms + 350).min(2_500);
                }
            }
        });
    }

    /// Returns the currently open `HistoryStore`, if any.
    pub fn history_store(&self) -> Option<Arc<HistoryStore>> {
        self.history_store.as_ref().map(Arc::clone)
    }

    /// Stops any active proxy, cancels in-flight jobs, and drops the current store.
    pub fn close_workspace(&mut self) {
        if let Some(cancel) = self.workspace_watch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.cancel_ai_chat();
        self.stop_proxy();
        self.stop_browser_tunnel();
        self.desired_intercept = false;
        self.history_cancel.store(true, Ordering::Release);
        self.ws_history_cancel.store(true, Ordering::Release);
        for (_, (_, cancel_tx)) in self.repeater_cancels.drain() {
            let _ = cancel_tx.send(true);
        }
        for (_, (_, cmd_tx)) in self.ws_sessions.drain() {
            let _ = cmd_tx.send(WsRepeaterCmd::Disconnect);
        }
        for (_, (_, ctrl_tx)) in self.fuzz_controls.drain() {
            let _ = ctrl_tx.send(FuzzControl::Stopped);
        }
        self.plugin_manager.cancel_all_tasks();
        self.plugin_manager.set_workspace_data_dir(None);
        self.plugin_manager.set_history_store(None);
        self.plugin_manager.set_workspace_root(None);
        self.plugin_manager.set_proxy_addr(None);
        self.plugin_manager.set_plugin_internal_token(None);
        self.workspace_chat_dir = None;
        self.history_store = None;
    }

    /// Returns `true` if a proxy instance is currently running or starting.
    pub fn is_proxy_active(&self) -> bool {
        self.proxy_running || self.proxy_starting
    }

    /// Injects an `InterceptController` for headless UI tests.
    pub fn set_intercept_controller_for_test(&mut self, controller: InterceptController) {
        self.proxy_intercept = Some(controller);
    }

    /// Starts the HTTP/HTTPS MITM proxy on the background Tokio runtime.
    ///
    /// Start/stop commands are serialized through a single async actor task so rapid toggles or
    /// config hot-reloads while `proxy_starting == true` never race with `EADDRINUSE`.
    pub fn start_proxy(&mut self, mut cfg: ProxyConfig) -> Result<(), String> {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return Err("请先打开项目文件夹".to_owned());
        };
        let ca = self.ensure_ca()?;
        self.proxy_running = false;
        self.proxy_intercept = None;
        self.plugin_manager.set_proxy_addr(None);
        self.plugin_manager.set_plugin_internal_token(None);
        if cfg.plugin_hook.is_none() {
            cfg.plugin_hook = Some(Arc::new(ProxyPluginAdapter(Arc::clone(
                &self.plugin_manager,
            ))));
        }
        if cfg.browser_relay.is_none() {
            cfg.browser_relay = Some(self.build_browser_relay());
            cfg.browser_relay_mode = BrowserRelayMode::HeaderTriggered;
        }

        self.desired_proxy_rules = cfg.rules.clone();
        self.plugin_manager.set_network_rules(cfg.rules.clone());
        self.proxy_gen = self.proxy_gen.saturating_add(1);
        let generation = self.proxy_gen;
        self.proxy_latest_gen.store(generation, Ordering::Release);
        self.proxy_starting = true;

        let (proxy_ev_tx, proxy_ev_rx) = unbounded::<ProxyEvent>();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let forward_wake = Arc::clone(&wake);
        self.runtime.spawn_blocking(move || {
            while let Ok(first) = proxy_ev_rx.recv() {
                let _ = event_tx.send(RawBackendEvent::Proxy {
                    generation,
                    event: first,
                });
                while let Ok(more) = proxy_ev_rx.try_recv() {
                    let _ = event_tx.send(RawBackendEvent::Proxy {
                        generation,
                        event: more,
                    });
                }
                forward_wake();
            }
        });

        let _ = self.proxy_actor_tx.send(ProxyActorCmd::Start {
            generation,
            cfg: Box::new(cfg),
            ca,
            store,
            proxy_ev_tx,
            wake,
            desired_intercept: self.desired_intercept,
            desired_rules: Box::new(self.desired_proxy_rules.clone()),
        });
        Ok(())
    }

    /// Stops the currently running proxy asynchronously without blocking the UI thread.
    pub fn stop_proxy(&mut self) {
        self.proxy_gen = self.proxy_gen.saturating_add(1);
        self.proxy_latest_gen
            .store(self.proxy_gen, Ordering::Release);
        self.proxy_starting = false;
        self.proxy_running = false;
        self.proxy_intercept = None;
        self.plugin_manager.set_proxy_addr(None);
        self.plugin_manager.set_plugin_internal_token(None);
        let _ = self
            .proxy_actor_tx
            .send(ProxyActorCmd::Stop { done: None });
    }

    /// Updates the proxy's Intercept enabled flag (and remembers it across start handoff).
    pub fn set_intercept_enabled(&mut self, enabled: bool) {
        self.desired_intercept = enabled;
        if let Some(ctrl) = &self.proxy_intercept {
            ctrl.set_enabled(enabled);
        }
        let _ = self.proxy_actor_tx.send(ProxyActorCmd::SetIntercept(enabled));
    }

    /// Pushes live Burp-style proxy rules (Intercept filters, Upstream Proxy, TLS Pass-Through,
    /// Hostname Resolution, Match & Replace) to the running proxy and all global outbound
    /// callers (Repeater, AI Assistant, and plugins) immediately without restart.
    pub fn update_proxy_rules(&mut self, rules: floatsuite_core::proxy_rules::ProxyRuntimeRules) {
        self.desired_proxy_rules = rules.clone();
        self.plugin_manager.set_network_rules(rules.clone());
        let _ = self
            .proxy_actor_tx
            .send(ProxyActorCmd::UpdateRules(Box::new(rules)));
    }

    /// Resolves a single queued intercepted request.
    pub fn intercept_decide(&self, id: u64, decision: InterceptDecision) -> bool {
        self.proxy_intercept
            .as_ref()
            .is_some_and(|ctrl| ctrl.decide(id, decision))
    }

    /// Forwards all queued intercepted requests in FIFO order.
    pub fn intercept_forward_all(&self) {
        if let Some(ctrl) = &self.proxy_intercept {
            ctrl.forward_all();
        }
    }

    /// Drops all queued intercepted requests in FIFO order.
    pub fn intercept_drop_all(&self) {
        if let Some(ctrl) = &self.proxy_intercept {
            ctrl.drop_all();
        }
    }

    /// Dispatches a cancellable History summary query on the background blocking pool.
    pub fn query_history(&mut self, filter: HistoryFilter) -> u64 {
        self.history_cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.history_cancel = Arc::clone(&cancel);
        self.history_req_id = self.history_req_id.saturating_add(1);
        let request_id = self.history_req_id;

        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return request_id;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();

        self.runtime.spawn_blocking(move || {
            match store.query_summaries(&filter, Some(&cancel)) {
                Ok(rows) => {
                    if !cancel.load(Ordering::Acquire) {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::HistorySummaries {
                                workspace_gen,
                                request_id,
                                rows,
                            },
                        ));
                        wake();
                    }
                }
                Err(floatsuite_core::storage::StorageError::Cancelled) => {}
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                        workspace_gen,
                        error: err.to_string(),
                    }));
                    wake();
                }
            }
        });
        request_id
    }

    /// Fetches the total number of stored HTTP and WebSocket History rows asynchronously.
    pub fn refresh_history_count(&self) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let mut sent = false;
            if let Ok(count) = store.count() {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount {
                    workspace_gen,
                    count,
                }));
                sent = true;
            }
            if let Ok(ws_count) = store.ws_message_count() {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::WsHistoryCount {
                    workspace_gen,
                    count: ws_count,
                }));
                sent = true;
            }
            if sent {
                wake();
            }
        });
    }

    /// Loads a `.floatsuite/site/**` directory snapshot (and matching history rows) off the UI thread.
    pub fn load_site_node(&self, tab_id: u64, req_id: u64, site_dir: PathBuf, node_dir: PathBuf) {
        let store = self.history_store.as_ref().map(Arc::clone);
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();

        self.runtime.spawn_blocking(move || {
            let kind = floatsuite_core::site::classify_site_node(&site_dir, &node_dir);
            let matching_history = match (&store, &kind) {
                (Some(s), floatsuite_core::site::SiteNodeKind::Host { host }) => s
                    .query_summaries(
                        &HistoryFilter {
                            host: Some(host.clone()),
                            limit: Some(100),
                            ..Default::default()
                        },
                        None,
                    )
                    .unwrap_or_default(),
                (Some(s), floatsuite_core::site::SiteNodeKind::Port { host, port }) => s
                    .query_summaries(
                        &HistoryFilter {
                            host: Some(host.clone()),
                            limit: Some(200),
                            ..Default::default()
                        },
                        None,
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| r.port == *port)
                    .take(100)
                    .collect(),
                (
                    Some(s),
                    floatsuite_core::site::SiteNodeKind::Path {
                        host,
                        port,
                        rel_path,
                    },
                ) => {
                    let prefix = rel_path.trim_end_matches('/');
                    s.query_summaries(
                        &HistoryFilter {
                            host: Some(host.clone()),
                            limit: Some(300),
                            ..Default::default()
                        },
                        None,
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| {
                        (*port == 0 || r.port == *port)
                            && (r.path == *rel_path
                                || r.path.starts_with(&format!("{prefix}/"))
                                || (rel_path.contains("{id}") && r.path.starts_with(prefix.split("/{id}").next().unwrap_or(""))))
                    })
                    .take(100)
                    .collect()
                }
                _ => Vec::new(),
            };

            let snapshot =
                floatsuite_core::site::load_site_node_snapshot(&site_dir, &node_dir, matching_history);
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SiteNodeLoaded {
                workspace_gen,
                tab_id,
                req_id,
                snapshot: Box::new(snapshot),
            }));
            wake();
        });
    }

    /// Materializes live captured `history.flow` candidates into `.floatsuite/site/` on the
    /// background pool, evaluating `scope.toml` (`should_auto_capture`) on lightweight summary
    /// metadata BEFORE fetching full request/response payloads from SQLite.
    pub fn sync_history_summaries_to_site(
        &self,
        site_dir: PathBuf,
        candidates: Vec<SiteSyncCandidate>,
    ) {
        if candidates.is_empty() {
            return;
        }
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let scope_cache = Arc::clone(&self.site_scope_cache);

        self.runtime.spawn_blocking(move || {
            let scope = load_site_scope_cached(&scope_cache, &site_dir);
            if scope.mode == floatsuite_core::site::SiteCaptureMode::Manual {
                return;
            }
            let mut imported = 0usize;
            let mut last_dir: Option<PathBuf> = None;
            let mut first_err: Option<String> = None;
            for cand in candidates {
                if !scope.should_auto_capture(&cand.host, cand.port, &cand.path) {
                    continue;
                }
                let Ok(Some(detail)) = store.get_detail(cand.id) else {
                    continue;
                };
                match floatsuite_core::site::materialize_record_to_site(
                    &site_dir, &detail, &scope, false,
                ) {
                    Ok(Some(dir)) => {
                        imported += 1;
                        last_dir = Some(dir);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err.to_string());
                        }
                    }
                }
            }
            if imported > 0 || first_err.is_some() {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SiteSyncCompleted {
                    workspace_gen,
                    imported,
                    manual: false,
                    target_dir: last_dir,
                    error: first_err,
                }));
                wake();
            }
        });
    }

    /// Materializes specific `history.flow` record IDs into `.floatsuite/site/` on the background pool.
    ///
    /// When `force == false`, applies `.floatsuite/site/scope.toml` auto-capture rules; when
    /// `force == true` (explicit user "收录到 Site"), writes unconditionally.
    pub fn sync_history_ids_to_site(&self, site_dir: PathBuf, ids: Vec<i64>, force: bool) {
        if ids.is_empty() {
            return;
        }
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let scope_cache = Arc::clone(&self.site_scope_cache);

        self.runtime.spawn_blocking(move || {
            let scope = load_site_scope_cached(&scope_cache, &site_dir);
            if !force && scope.mode == floatsuite_core::site::SiteCaptureMode::Manual {
                return;
            }
            let mut imported = 0usize;
            let mut last_dir: Option<PathBuf> = None;
            let mut first_err: Option<String> = None;
            for id in ids {
                let Ok(Some(detail)) = store.get_detail(id) else {
                    continue;
                };
                match floatsuite_core::site::materialize_record_to_site(
                    &site_dir, &detail, &scope, force,
                ) {
                    Ok(Some(dir)) => {
                        imported += 1;
                        last_dir = Some(dir);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err.to_string());
                        }
                    }
                }
            }
            if imported > 0 || force || first_err.is_some() {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SiteSyncCompleted {
                    workspace_gen,
                    imported,
                    manual: force,
                    target_dir: last_dir,
                    error: first_err,
                }));
                wake();
            }
        });
    }

    /// Bulk-imports recent captured traffic from `history.flow` into `.floatsuite/site/`.
    pub fn import_history_to_site(&self, site_dir: PathBuf, include_all_non_static: bool) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let scope_cache = Arc::clone(&self.site_scope_cache);

        self.runtime.spawn_blocking(move || {
            let mut scope = load_site_scope_cached(&scope_cache, &site_dir);
            if include_all_non_static {
                scope.mode = floatsuite_core::site::SiteCaptureMode::All;
                scope.ignore_static = true;
            }
            let rows = store
                .query_summaries(
                    &HistoryFilter {
                        hide_static: scope.ignore_static,
                        limit: Some(500),
                        ..Default::default()
                    },
                    None,
                )
                .unwrap_or_default();
            let mut imported = 0usize;
            let mut first_err: Option<String> = None;
            // Import oldest first so latest responses win when `overwrite_existing == true`.
            for row in rows.into_iter().rev() {
                if !scope.should_auto_capture(&row.host, row.port, &row.path) {
                    continue;
                }
                let Ok(Some(detail)) = store.get_detail(row.id) else {
                    continue;
                };
                match floatsuite_core::site::materialize_record_to_site(
                    &site_dir, &detail, &scope, false,
                ) {
                    Ok(Some(_)) => imported += 1,
                    Ok(None) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err.to_string());
                        }
                    }
                }
            }
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SiteSyncCompleted {
                workspace_gen,
                imported,
                manual: true,
                target_dir: Some(site_dir),
                error: first_err,
            }));
            wake();
        });
    }

    /// Silently backfills `.floatsuite/site/` from existing `history.flow` rows on workspace open
    /// if `.floatsuite/site/` has no host folders yet and `scope.toml` permits automatic capture.
    pub fn backfill_site_from_history_if_empty(&self, site_dir: PathBuf) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let scope_cache = Arc::clone(&self.site_scope_cache);

        self.runtime.spawn_blocking(move || {
            let has_hosts = std::fs::read_dir(&site_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.file_type().is_ok_and(|ft| ft.is_dir()));
            if has_hosts {
                return;
            }
            let scope = load_site_scope_cached(&scope_cache, &site_dir);
            if scope.mode == floatsuite_core::site::SiteCaptureMode::Manual {
                return;
            }
            let rows = store
                .query_summaries(
                    &HistoryFilter {
                        hide_static: scope.ignore_static,
                        limit: Some(500),
                        ..Default::default()
                    },
                    None,
                )
                .unwrap_or_default();
            let mut imported = 0usize;
            for row in rows.into_iter().rev() {
                if !scope.should_auto_capture(&row.host, row.port, &row.path) {
                    continue;
                }
                let Ok(Some(detail)) = store.get_detail(row.id) else {
                    continue;
                };
                if let Ok(Some(_)) = floatsuite_core::site::materialize_record_to_site(
                    &site_dir, &detail, &scope, false,
                ) {
                    imported += 1;
                }
            }
            if imported > 0 {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::SiteSyncCompleted {
                    workspace_gen,
                    imported,
                    manual: false,
                    target_dir: Some(site_dir),
                    error: None,
                }));
                wake();
            }
        });
    }

    /// Loads the full raw request/response payload for one History row asynchronously.
    pub fn load_history_detail(&self, id: i64) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.get_detail(id) {
            Ok(detail) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryDetailLoaded {
                    workspace_gen,
                    id,
                    detail,
                }));
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Updates the free-form note attached to History row `id` asynchronously on the background pool.
    pub fn update_history_note(&self, id: i64, note: String) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            if let Err(err) = store.update_note(id, &note) {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Synchronously flushes a pending History note edit (used on workspace switch / app drop).
    pub fn update_history_note_sync(&self, id: i64, note: &str) {
        if let Some(store) = self.history_store.as_ref() {
            let _ = store.update_note(id, note);
        }
    }

    /// Deletes one History row asynchronously and refreshes count.
    pub fn delete_history(&self, id: i64) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.delete(id) {
            Ok(()) => {
                if let Ok(count) = store.count() {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount {
                        workspace_gen,
                        count,
                    }));
                }
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Clears all History rows asynchronously.
    pub fn clear_history(&self) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.clear() {
            Ok(()) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCleared {
                    workspace_gen,
                }));
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount {
                    workspace_gen,
                    count: 0,
                }));
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Queries WebSocket History messages asynchronously in `history.flow` with cancellation.
    pub fn query_ws_history(&mut self, filter: WsMessageFilter) -> u64 {
        self.ws_history_cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.ws_history_cancel = Arc::clone(&cancel);
        self.ws_history_req_id = self.ws_history_req_id.saturating_add(1);
        let request_id = self.ws_history_req_id;
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return request_id;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let total_count = store.ws_message_count().unwrap_or(0);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match store.query_ws_messages_cancellable(&filter, Some(&cancel)) {
                Ok(rows) => {
                    if !cancel.load(Ordering::Acquire) {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::WsHistoryLoaded {
                                workspace_gen,
                                request_id,
                                rows,
                                total_count,
                            },
                        ));
                        wake();
                    }
                }
                Err(floatsuite_core::storage::StorageError::Cancelled) => {}
                Err(err) => {
                    if !cancel.load(Ordering::Acquire) {
                        let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                            workspace_gen,
                            error: err.to_string(),
                        }));
                        wake();
                    }
                }
            }
        });
        request_id
    }

    /// Loads full payload and handshake details for a single WebSocket History message.
    pub fn load_ws_message_detail(&self, id: i64) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let detail = store.load_ws_message_detail(id).ok().flatten();
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::WsHistoryDetailLoaded {
                    workspace_gen,
                    id,
                    detail,
                },
            ));
            wake();
        });
    }

    /// Deletes WebSocket History messages asynchronously.
    pub fn delete_ws_messages(&self, ids: Vec<i64>) {
        if ids.is_empty() {
            return;
        }
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.delete_ws_messages(&ids) {
            Ok(_) => {
                if let Ok(ws_count) = store.ws_message_count() {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::WsHistoryCount {
                        workspace_gen,
                        count: ws_count,
                    }));
                    wake();
                }
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Clears all recorded WebSocket History messages and connections.
    pub fn clear_ws_history(&self) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.clear_ws_messages() {
            Ok(()) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::WsHistoryCleared {
                    workspace_gen,
                }));
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError {
                    workspace_gen,
                    error: err.to_string(),
                }));
                wake();
            }
        });
    }

    /// Opens a live RFC 6455 WebSocket Repeater session for `.ws` tab `tab_id`.
    pub fn connect_ws_repeater(
        &mut self,
        tab_id: u64,
        target: TargetEndpoint,
        raw_upgrade_head: String,
        mut opts: SendOptions,
    ) -> u64 {
        if opts.upstream_rules.is_none() {
            opts.upstream_rules = Some(self.desired_proxy_rules.clone());
        }
        self.disconnect_ws_repeater(tab_id);
        let session_id = self.next_ws_session_id;
        self.next_ws_session_id = self.next_ws_session_id.saturating_add(1);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WsRepeaterCmd>();
        self.ws_sessions.insert(tab_id, (session_id, cmd_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let connect_res = {
                let connect_fut = connect_ws_raw(&target, &raw_upgrade_head, opts);
                tokio::pin!(connect_fut);
                loop {
                    tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => {
                            match cmd {
                                Some(WsRepeaterCmd::Disconnect) | None => {
                                    let _ = event_tx.send(RawBackendEvent::Other(
                                        BackendEvent::WsSessionClosed {
                                            tab_id,
                                            session_id,
                                            reason: Some("已取消连接".to_owned()),
                                            error: None,
                                        },
                                    ));
                                    wake();
                                    return;
                                }
                                Some(WsRepeaterCmd::Send { .. }) => {
                                    // Ignore send commands while handshake is still in progress.
                                }
                            }
                        }
                        res = &mut connect_fut => break res,
                    }
                }
            };

            let (ws_stream, handshake_resp) = match connect_res {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WsSessionClosed {
                            tab_id,
                            session_id,
                            reason: None,
                            error: Some(err.to_string()),
                        },
                    ));
                    wake();
                    return;
                }
            };

            let handshake_head = String::from_utf8_lossy(&handshake_resp.raw_head).into_owned();
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::WsSessionConnected {
                tab_id,
                session_id,
                handshake_status: handshake_resp.status_code,
                handshake_head,
            }));
            wake();

            let buf_reader = ws_stream.into_inner();
            let pre_bytes = buf_reader.buffer().to_vec();
            let inner = buf_reader.into_inner();
            let (r_half, mut w_half) = tokio::io::split(inner);
            let mut reader = tokio::io::BufReader::with_capacity(
                32 * 1024,
                tokio::io::AsyncReadExt::chain(std::io::Cursor::new(pre_bytes), r_half),
            );

            let mut close_reason: Option<String> = None;
            let mut close_error: Option<String> = None;
            let mut frag_opcode: Option<WsOpcode> = None;
            let mut frag_rsv1 = false;
            let mut frag_buf: Vec<u8> = Vec::new();
            let mut last_msg_wake = Instant::now() - Duration::from_secs(1);
            let mut pending_msg_wake = false;

            loop {
                let wake_deadline =
                    tokio::time::Instant::from_std(last_msg_wake + Duration::from_millis(16));
                tokio::select! {
                    biased;
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(WsRepeaterCmd::Send { opcode, payload }) => {
                                if let Err(err) = write_ws_frame(&mut w_half, opcode, &payload, true, true, false).await {
                                    close_error = Some(format!("发送帧失败：{err}"));
                                    break;
                                }
                                let ts = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                let _ = event_tx.send(RawBackendEvent::Other(
                                    BackendEvent::WsSessionMessage {
                                        tab_id,
                                        session_id,
                                        direction: WsDirection::ClientToServer,
                                        opcode,
                                        payload,
                                        timestamp_ms: ts,
                                    },
                                ));
                                if last_msg_wake.elapsed() >= Duration::from_millis(16) {
                                    last_msg_wake = Instant::now();
                                    pending_msg_wake = false;
                                    wake();
                                } else {
                                    pending_msg_wake = true;
                                }
                            }
                            Some(WsRepeaterCmd::Disconnect) | None => {
                                let _ = write_ws_frame(&mut w_half, WsOpcode::Close, &[], true, true, false).await;
                                close_reason = Some("已手动断开连接".to_owned());
                                break;
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(wake_deadline), if pending_msg_wake => {
                        pending_msg_wake = false;
                        last_msg_wake = Instant::now();
                        wake();
                    }
                    frame_res = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES) => {
                        match frame_res {
                            Ok(Some(frame)) => {
                                if frame.opcode == WsOpcode::Ping {
                                    let _ = write_ws_frame(&mut w_half, WsOpcode::Pong, &frame.payload, true, true, false).await;
                                    continue;
                                }
                                if frame.opcode == WsOpcode::Pong {
                                    let ts = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as i64)
                                        .unwrap_or(0);
                                    let _ = event_tx.send(RawBackendEvent::Other(
                                        BackendEvent::WsSessionMessage {
                                            tab_id,
                                            session_id,
                                            direction: WsDirection::ServerToClient,
                                            opcode: WsOpcode::Pong,
                                            payload: frame.payload,
                                            timestamp_ms: ts,
                                        },
                                    ));
                                    if last_msg_wake.elapsed() >= Duration::from_millis(16) {
                                        last_msg_wake = Instant::now();
                                        pending_msg_wake = false;
                                        wake();
                                    } else {
                                        pending_msg_wake = true;
                                    }
                                    continue;
                                }
                                if frame.opcode == WsOpcode::Close {
                                    let (code, reason) = parse_close_payload(&frame.payload);
                                    let _ = write_ws_frame(&mut w_half, WsOpcode::Close, &[], true, true, false).await;
                                    let ts = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_millis() as i64)
                                        .unwrap_or(0);
                                    let _ = event_tx.send(RawBackendEvent::Other(
                                        BackendEvent::WsSessionMessage {
                                            tab_id,
                                            session_id,
                                            direction: WsDirection::ServerToClient,
                                            opcode: WsOpcode::Close,
                                            payload: frame.payload,
                                            timestamp_ms: ts,
                                        },
                                    ));
                                    close_reason = Some(match (code, reason.is_empty()) {
                                        (Some(c), false) => format!("服务端关闭连接 ({c}: {reason})"),
                                        (Some(c), true) => format!("服务端关闭连接 ({c})"),
                                        (None, _) => "服务端已关闭连接".to_owned(),
                                    });
                                    break;
                                }

                                let (op, raw_payload, msg_rsv1) = if frame.opcode == WsOpcode::Continuation {
                                    let Some(op) = frag_opcode else {
                                        continue;
                                    };
                                    let room = MAX_WS_CAPTURE_BYTES.saturating_sub(frag_buf.len());
                                    if room > 0 {
                                        frag_buf.extend_from_slice(&frame.payload[..frame.payload.len().min(room)]);
                                    }
                                    if !frame.fin {
                                        continue;
                                    }
                                    frag_opcode = None;
                                    let rsv1 = std::mem::take(&mut frag_rsv1);
                                    (op, std::mem::take(&mut frag_buf), rsv1)
                                } else if !frame.fin {
                                    frag_opcode = Some(frame.opcode);
                                    frag_rsv1 = frame.rsv1;
                                    frag_buf.clear();
                                    frag_buf.extend_from_slice(&frame.payload[..frame.payload.len().min(MAX_WS_CAPTURE_BYTES)]);
                                    continue;
                                } else {
                                    (frame.opcode, frame.payload, frame.rsv1)
                                };

                                let payload = if msg_rsv1 {
                                    inflate_permessage_deflate(&raw_payload, MAX_WS_CAPTURE_BYTES)
                                        .unwrap_or(raw_payload)
                                } else {
                                    raw_payload
                                };

                                let ts = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                let _ = event_tx.send(RawBackendEvent::Other(
                                    BackendEvent::WsSessionMessage {
                                        tab_id,
                                        session_id,
                                        direction: WsDirection::ServerToClient,
                                        opcode: op,
                                        payload,
                                        timestamp_ms: ts,
                                    },
                                ));
                                if last_msg_wake.elapsed() >= Duration::from_millis(16) {
                                    last_msg_wake = Instant::now();
                                    pending_msg_wake = false;
                                    wake();
                                } else {
                                    pending_msg_wake = true;
                                }
                            }
                            Ok(None) => {
                                close_reason = Some("连接已关闭 (EOF)".to_owned());
                                break;
                            }
                            Err(err) => {
                                close_error = Some(err.to_string());
                                break;
                            }
                        }
                    }
                }
            }

            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::WsSessionClosed {
                tab_id,
                session_id,
                reason: close_reason,
                error: close_error,
            }));
            wake();
        });
        session_id
    }

    /// Sends a single frame on an active `.ws` Repeater session.
    pub fn send_ws_repeater_message(
        &self,
        tab_id: u64,
        opcode: WsOpcode,
        payload: Vec<u8>,
    ) -> bool {
        self.ws_sessions
            .get(&tab_id)
            .is_some_and(|(_, tx)| tx.send(WsRepeaterCmd::Send { opcode, payload }).is_ok())
    }

    /// Gracefully disconnects an active `.ws` Repeater session for `tab_id`.
    pub fn disconnect_ws_repeater(&mut self, tab_id: u64) {
        if let Some((_, tx)) = self.ws_sessions.remove(&tab_id) {
            let _ = tx.send(WsRepeaterCmd::Disconnect);
        }
    }

    /// Sends a raw Repeater HTTP/HTTPS request on the background Tokio runtime.
    pub fn send_repeater(
        &mut self,
        tab_id: u64,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        method: String,
        mut opts: SendOptions,
    ) -> u64 {
        if opts.upstream_rules.is_none() {
            opts.upstream_rules = Some(self.desired_proxy_rules.clone());
        }
        self.cancel_repeater(tab_id);
        let send_id = self.next_repeater_send_id;
        self.next_repeater_send_id = self.next_repeater_send_id.saturating_add(1);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.repeater_cancels.insert(tab_id, (send_id, cancel_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let _ = method;
        self.runtime.spawn(async move {
            let started = Instant::now();
            let mut captured_head: Option<StreamingResponseHeader> = None;
            let mut captured_body = Vec::new();
            let mut truncated = false;
            let mut sse_parser = SseParser::new();
            let mut sse_decompressed_offset = 0usize;

            let stream_res = send_raw_request_streaming_with_head(
                &target,
                &raw_wire,
                opts,
                cancel_rx,
                |hdr| {
                    captured_head = Some(hdr.clone());
                    if hdr.is_sse {
                        let elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::RepeaterStreamHead {
                                tab_id,
                                send_id,
                                header: hdr.clone(),
                                elapsed_ms,
                            },
                        ));
                        wake();
                    }
                },
                |hdr, chunk| {
                    let room = MAX_CAPTURE_BODY_BYTES.saturating_sub(captured_body.len());
                    if room > 0 {
                        let keep = chunk.len().min(room);
                        captured_body.extend_from_slice(&chunk[..keep]);
                    }
                    if chunk.len() > room {
                        truncated = true;
                    }
                    if hdr.is_sse {
                        let elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let events = if has_compressed_content_encoding(
                            hdr.content_encoding.as_deref(),
                        ) {
                            if let Some(decoded) = try_decompress_sse_stream_prefix(
                                &captured_body,
                                hdr.content_encoding.as_deref(),
                            ) && decoded.len() > sse_decompressed_offset
                            {
                                let delta = &decoded[sse_decompressed_offset..];
                                sse_decompressed_offset = decoded.len();
                                sse_parser.push_bytes(delta, elapsed_ms)
                            } else {
                                Vec::new()
                            }
                        } else {
                            sse_parser.push_bytes(chunk, elapsed_ms)
                        };
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::RepeaterStreamChunk {
                                tab_id,
                                send_id,
                                chunk: chunk.to_vec(),
                                events,
                                elapsed_ms,
                            },
                        ));
                        wake();
                    }
                },
            )
            .await;

            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let build_raw_resp = |hdr: &StreamingResponseHeader, body: Vec<u8>, trunc: bool| {
                let reason = std::str::from_utf8(&hdr.raw_head)
                    .ok()
                    .and_then(|s| s.lines().next())
                    .and_then(|line| {
                        let rest = line.split_once(' ')?.1;
                        rest.split_once(' ').map(|(_, r)| r.trim().to_owned())
                    })
                    .unwrap_or_default();
                RawHttpResponse {
                    raw_head: hdr.raw_head.clone(),
                    body,
                    status_code: hdr.status_code,
                    reason,
                    content_type: hdr.content_type.clone(),
                    content_encoding: hdr.content_encoding.clone(),
                    is_chunked: hdr.is_chunked,
                    keep_alive: false,
                    is_upgrade_101: hdr.is_upgrade_101,
                    truncated: trunc,
                }
            };

            let flush_compressed_sse_tail = |hdr: &StreamingResponseHeader,
                                             captured: &[u8],
                                             decompressed_offset: &mut usize,
                                             parser: &mut SseParser|
             -> Vec<SseEvent> {
                let mut out = Vec::new();
                if has_compressed_content_encoding(hdr.content_encoding.as_deref()) {
                    let decoded = decompress_body(captured, hdr.content_encoding.as_deref())
                        .or_else(|| {
                            try_decompress_sse_stream_prefix(
                                captured,
                                hdr.content_encoding.as_deref(),
                            )
                        });
                    if let Some(decoded) = decoded
                        && decoded.len() > *decompressed_offset
                    {
                        out.extend(parser.push_bytes(&decoded[*decompressed_offset..], duration_ms));
                        *decompressed_offset = decoded.len();
                    }
                }
                out.extend(parser.finish(duration_ms));
                out
            };

            let result = match stream_res {
                Ok(hdr) => {
                    if hdr.is_sse {
                        let tail_events = flush_compressed_sse_tail(
                            &hdr,
                            &captured_body,
                            &mut sse_decompressed_offset,
                            &mut sse_parser,
                        );
                        if !tail_events.is_empty() {
                            let _ = event_tx.send(RawBackendEvent::Other(
                                BackendEvent::RepeaterStreamChunk {
                                    tab_id,
                                    send_id,
                                    chunk: Vec::new(),
                                    events: tail_events,
                                    elapsed_ms: duration_ms,
                                },
                            ));
                        }
                    }
                    Ok(RepeaterOutcome {
                        response: build_raw_resp(&hdr, captured_body, truncated),
                        duration_ms,
                    })
                }
                Err(err) => {
                    if let Some(hdr) = captured_head.as_ref().filter(|h| h.is_sse) {
                        // Preserve received SSE events on user stop / idle timeout / server EOF.
                        let tail_events = flush_compressed_sse_tail(
                            hdr,
                            &captured_body,
                            &mut sse_decompressed_offset,
                            &mut sse_parser,
                        );
                        if !tail_events.is_empty() {
                            let _ = event_tx.send(RawBackendEvent::Other(
                                BackendEvent::RepeaterStreamChunk {
                                    tab_id,
                                    send_id,
                                    chunk: Vec::new(),
                                    events: tail_events,
                                    elapsed_ms: duration_ms,
                                },
                            ));
                        }
                        let stream_truncated =
                            truncated || !matches!(err, RepeaterError::Cancelled);
                        Ok(RepeaterOutcome {
                            response: build_raw_resp(hdr, captured_body, stream_truncated),
                            duration_ms,
                        })
                    } else {
                        Err(err.to_string())
                    }
                }
            };

            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::RepeaterFinished {
                tab_id,
                send_id,
                result,
            }));
            wake();
        });
        send_id
    }

    /// Sends a Repeater request through the connected Browser Console tab via in-page
    /// `fetch(..., { credentials: "include" })` + optional `pre_request_js`, returning a standard
    /// [`BackendEvent::RepeaterFinished`] and mirroring a log entry to `console.browser`.
    #[allow(clippy::too_many_arguments)]
    pub fn send_repeater_via_browser_console(
        &mut self,
        tab_id: u64,
        tab_title: String,
        ws_url: String,
        target_title: String,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        transport: CdpHttpTransport,
        pre_script: Option<String>,
        timeout: Duration,
    ) -> u64 {
        self.cancel_repeater(tab_id);
        let send_id = self.next_repeater_send_id;
        self.next_repeater_send_id = self.next_repeater_send_id.saturating_add(1);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.repeater_cancels.insert(tab_id, (send_id, cancel_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let mut fetch_req = match build_cdp_fetch_request_from_wire(&target, &raw_wire) {
                Ok(r) => r,
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::RepeaterFinished {
                        tab_id,
                        send_id,
                        result: Err(err),
                    }));
                    wake();
                    return;
                }
            };
            fetch_req.transport = transport;
            let fn_name = match transport {
                CdpHttpTransport::Fetch => "fetch",
                CdpHttpTransport::Xhr => "xhr",
            };
            let summary = format!("{fn_name}({} {})", fetch_req.method, fetch_req.url);
            let res: Result<CdpHttpFetchResult, String> = tokio::select! {
                _ = cancel_rx.changed() => Err("请求已取消".to_owned()),
                r = cdp_fetch_in_page(&ws_url, &fetch_req, pre_script.as_deref(), timeout) => {
                    if r.ok {
                        Ok(r)
                    } else {
                        Err(r.error.unwrap_or_else(|| "Browser Console 请求失败".to_owned()))
                    }
                }
            };
            match res {
                Ok(cdp_res) => {
                    let elapsed = cdp_res.elapsed_ms;
                    let status = cdp_res.status;
                    let status_text = cdp_res.status_text.clone();
                    let body_len = cdp_res.body.len();
                    let detail_text =
                        Some(format_cdp_http_detail(&fetch_req, &target_title, Some(&cdp_res), None));
                    let replay_js = Some(build_cdp_replay_js(&fetch_req));
                    let outcome = cdp_fetch_result_to_repeater_outcome(cdp_res, transport);
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                            id: 0,
                            timestamp_ms: now_unix_ms(),
                            source: BrowserConsoleSource::Repeater,
                            source_label: format!("Repeater · {tab_title}"),
                            target_title,
                            code_or_summary: summary,
                            result_text: format!(
                                "HTTP {status} {status_text} ({body_len} B, {elapsed} ms)"
                            ),
                            value_type: "http".to_owned(),
                            console_logs: Vec::new(),
                            dialogs: Vec::new(),
                            ok: status > 0 && status < 500,
                            elapsed_ms: elapsed,
                            detail_text,
                            replay_js,
                            jump_target: Some(BrowserConsoleJumpTarget::RepeaterTab {
                                tab_id,
                                switch_to_fuzzer: false,
                            }),
                        }),
                    ));
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::RepeaterFinished {
                        tab_id,
                        send_id,
                        result: Ok(outcome),
                    }));
                }
                Err(err) => {
                    let detail_text =
                        Some(format_cdp_http_detail(&fetch_req, &target_title, None, Some(&err)));
                    let replay_js = Some(build_cdp_replay_js(&fetch_req));
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                            id: 0,
                            timestamp_ms: now_unix_ms(),
                            source: BrowserConsoleSource::Repeater,
                            source_label: format!("Repeater · {tab_title}"),
                            target_title,
                            code_or_summary: summary,
                            result_text: err.clone(),
                            value_type: "error".to_owned(),
                            console_logs: Vec::new(),
                            dialogs: Vec::new(),
                            ok: false,
                            elapsed_ms: 0,
                            detail_text,
                            replay_js,
                            jump_target: Some(BrowserConsoleJumpTarget::RepeaterTab {
                                tab_id,
                                switch_to_fuzzer: false,
                            }),
                        }),
                    ));
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::RepeaterFinished {
                        tab_id,
                        send_id,
                        result: Err(err),
                    }));
                }
            }
            wake();
        });
        send_id
    }

    /// Starts an asynchronous Fuzzer run executed through the active Browser Console CDP session
    /// (`BrowserFetch`: in-page `fetch()`; `BrowserDomXss`: temporary tab navigation capturing
    /// `alert`/`confirm`/`prompt` dialogs and uncaught page JavaScript exceptions).
    #[allow(clippy::too_many_arguments)]
    pub fn start_fuzz_via_browser_console(
        &mut self,
        rep_id: u64,
        tab_title: String,
        send_mode: FuzzerSendMode,
        cdp_http_url: String,
        ws_url: String,
        target_title: String,
        pre_script: Option<String>,
        template_text: String,
        mode: AttackMode,
        payload_sets: Vec<PayloadSetConfig>,
        workspace_root: Option<PathBuf>,
        config: FuzzRunConfig,
    ) -> u64 {
        self.set_fuzz_control(rep_id, FuzzControl::Stopped);
        let run_id = self.next_fuzz_run_id;
        self.next_fuzz_run_id = self.next_fuzz_run_id.saturating_add(1);
        let (ctrl_tx, ctrl_rx) = watch::channel(FuzzControl::Running);
        self.fuzz_controls.insert(rep_id, (run_id, ctrl_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let resolve_res = tokio::task::spawn_blocking(move || {
                let mut resolved = Vec::with_capacity(payload_sets.len());
                for set in payload_sets {
                    resolved.push(set.resolve(workspace_root.as_deref())?);
                }
                FuzzPlan::build(&template_text, mode, resolved)
            })
            .await;

            let plan = match resolve_res {
                Ok(Ok(plan)) => Arc::new(plan),
                Ok(Err(err)) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: Vec::new(),
                        total: 0,
                        completed: 0,
                        finished: true,
                        error: Some(err.to_string()),
                    }));
                    wake();
                    return;
                }
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: Vec::new(),
                        total: 0,
                        completed: 0,
                        finished: true,
                        error: Some(format!("Browser Fuzzer 初始化失败: {err}")),
                    }));
                    wake();
                    return;
                }
            };

            let total = plan.total_requests;
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                rep_id,
                run_id,
                items: Vec::new(),
                total,
                completed: 0,
                finished: false,
                error: None,
            }));
            let mode_name = match send_mode {
                FuzzerSendMode::BrowserDomXss => "Browser DOM-XSS",
                FuzzerSendMode::BrowserXhr => "Browser XHR",
                _ => "Browser Fetch",
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Fuzzer,
                    source_label: format!("Fuzzer · {tab_title}"),
                    target_title: target_title.clone(),
                    code_or_summary: format!("启动 {mode_name}（共 {total} 条请求）"),
                    result_text: "正在执行...".to_owned(),
                    value_type: "info".to_owned(),
                    console_logs: Vec::new(),
                    dialogs: Vec::new(),
                    ok: true,
                    elapsed_ms: 0,
                    detail_text: Some(format!(
                        "模式: {mode_name}\n标签页: {tab_title}\n目标页面: {target_title}\n总请求数: {total}\n提示: 点击「跳转」可直接回到 Fuzzer 结果表查看每条 Payload 响应。"
                    )),
                    replay_js: None,
                    jump_target: Some(BrowserConsoleJumpTarget::RepeaterTab {
                        tab_id: rep_id,
                        switch_to_fuzzer: true,
                    }),
                }),
            ));
            wake();

            let max_conc = match send_mode {
                FuzzerSendMode::BrowserDomXss => config.concurrency.clamp(1, 4),
                _ => config.concurrency.clamp(1, 8),
            };
            let sem = Arc::new(tokio::sync::Semaphore::new(max_conc));
            let pending: Arc<Mutex<Vec<FuzzResultItem>>> = Arc::new(Mutex::new(Vec::new()));
            let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let flusher_done = Arc::new(AtomicBool::new(false));
            let dom_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));

            // Periodic 50ms coalesced batch flusher matching native `start_fuzz`.
            let flush_pending = Arc::clone(&pending);
            let flush_completed = Arc::clone(&completed);
            let flush_done = Arc::clone(&flusher_done);
            let flush_tx = event_tx.clone();
            let flush_wake = Arc::clone(&wake);
            let flusher = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(50));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if flush_done.load(Ordering::Acquire) {
                        break;
                    }
                    let batch = {
                        let mut guard = flush_pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if guard.is_empty() {
                            continue;
                        }
                        std::mem::take(&mut *guard)
                    };
                    let comp = flush_completed.load(Ordering::Relaxed);
                    let _ = flush_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: batch,
                        total,
                        completed: comp,
                        finished: false,
                        error: None,
                    }));
                    flush_wake();
                }
            });

            let mut join_set = tokio::task::JoinSet::new();

            for index in 0..total {
                // Respect pause / stop controls cleanly.
                let mut rx = ctrl_rx.clone();
                loop {
                    let cur = *rx.borrow();
                    match cur {
                        FuzzControl::Running => break,
                        FuzzControl::Stopped => break,
                        FuzzControl::Paused => {
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                    }
                }
                if *ctrl_rx.borrow() == FuzzControl::Stopped {
                    break;
                }
                let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                    break;
                };
                if *ctrl_rx.borrow() == FuzzControl::Stopped {
                    drop(permit);
                    break;
                }
                if config.delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(config.delay_ms)).await;
                }

                let concrete = plan.build_request(index, config.auto_content_length);
                let target_ep = config.target.clone();
                let ws_c = ws_url.clone();
                let cdp_c = cdp_http_url.clone();
                let pre_c = pre_script.clone();
                let grep_pat = config.grep_pattern.clone();
                let timeout = Duration::from_millis(config.timeout_ms.max(1000));
                let tx_item = event_tx.clone();
                let wake_item = Arc::clone(&wake);
                let pending_c = Arc::clone(&pending);
                let comp_c = Arc::clone(&completed);
                let hits_c = Arc::clone(&dom_hits);

                join_set.spawn(async move {
                    let _permit = permit;
                    let started = Instant::now();
                    let item = match send_mode {
                        FuzzerSendMode::BrowserDomXss => {
                            match build_cdp_fetch_request_from_wire(&target_ep, &concrete.wire_bytes)
                            {
                                Ok(req) => {
                                    let probe = cdp_dom_xss_probe(
                                        &cdp_c,
                                        &req.url,
                                        450,
                                        timeout.min(Duration::from_secs(12)),
                                    )
                                    .await;
                                    if probe.ok {
                                        let mut notes = Vec::new();
                                        let dialog_strs: Vec<String> = probe
                                            .dialogs
                                            .iter()
                                            .map(|d| format!("[{}] {}", d.dialog_type, d.message))
                                            .collect();
                                        if !dialog_strs.is_empty() {
                                            hits_c.fetch_add(1, Ordering::Relaxed);
                                            notes.push(format!(
                                                "DOM-XSS Dialog: {}",
                                                dialog_strs.join("; ")
                                            ));
                                        }
                                        if !probe.exceptions.is_empty() {
                                            notes.push(format!(
                                                "JS 异常: {}",
                                                probe.exceptions.join("; ")
                                            ));
                                        }
                                        let note = notes.join(" | ");
                                        let summary_body = format!(
                                            "URL: {}\nTitle: {}\nDialogs: {:?}\nExceptions: {:?}\n",
                                            probe.final_url,
                                            probe.title,
                                            dialog_strs,
                                            probe.exceptions
                                        );
                                        let grep_matched = (!grep_pat.is_empty()
                                            && summary_body.contains(grep_pat.as_str()))
                                            || !dialog_strs.is_empty();
                                        let body_bytes = summary_body.as_bytes().to_vec();
                                        let words = summary_body.split_whitespace().count();
                                        let lines = summary_body.lines().count();
                                        let raw_head = format!(
                                            "HTTP/1.1 200 DOM-PROBE\r\nX-Browser-Title: {}\r\n\r\n",
                                            probe.title
                                        )
                                        .into_bytes();
                                        let resp_len = raw_head.len() + body_bytes.len();
                                        let status_code =
                                            if !dialog_strs.is_empty() { 200 } else { 204 };
                                        FuzzResultItem {
                                            index: concrete.index,
                                            position_index: concrete.position_index,
                                            payloads: concrete.payloads,
                                            status_code,
                                            response_len: resp_len,
                                            word_count: words,
                                            line_count: lines,
                                            duration_ms: probe.elapsed_ms,
                                            grep_matched,
                                            error: None,
                                            note,
                                            request_raw: concrete.wire_bytes,
                                            response: Some(
                                                floatsuite_core::http_wire::RawHttpResponse {
                                                    raw_head,
                                                    body: body_bytes,
                                                    status_code,
                                                    reason: "DOM-PROBE".to_owned(),
                                                    content_type: Some(
                                                        "text/plain; charset=utf-8".to_owned(),
                                                    ),
                                                    content_encoding: None,
                                                    is_chunked: false,
                                                    keep_alive: true,
                                                    is_upgrade_101: false,
                                                    truncated: false,
                                                },
                                            ),
                                        }
                                    } else {
                                        FuzzResultItem {
                                            index: concrete.index,
                                            position_index: concrete.position_index,
                                            payloads: concrete.payloads,
                                            status_code: 0,
                                            response_len: 0,
                                            word_count: 0,
                                            line_count: 0,
                                            duration_ms: probe.elapsed_ms,
                                            grep_matched: false,
                                            error: Some(
                                                probe
                                                    .error
                                                    .unwrap_or_else(|| "DOM 探测失败".to_owned()),
                                            ),
                                            note: String::new(),
                                            request_raw: concrete.wire_bytes,
                                            response: None,
                                        }
                                    }
                                }
                                Err(err) => FuzzResultItem {
                                    index: concrete.index,
                                    position_index: concrete.position_index,
                                    payloads: concrete.payloads,
                                    status_code: 0,
                                    response_len: 0,
                                    word_count: 0,
                                    line_count: 0,
                                    duration_ms: started.elapsed().as_millis() as u64,
                                    grep_matched: false,
                                    error: Some(err),
                                    note: String::new(),
                                    request_raw: concrete.wire_bytes,
                                    response: None,
                                },
                            }
                        }
                        _ => match build_cdp_fetch_request_from_wire(
                            &target_ep,
                            &concrete.wire_bytes,
                        ) {
                            Ok(mut req) => {
                                let transport = match send_mode {
                                    FuzzerSendMode::BrowserXhr => CdpHttpTransport::Xhr,
                                    _ => CdpHttpTransport::Fetch,
                                };
                                req.transport = transport;
                                let res = cdp_fetch_in_page(
                                    &ws_c,
                                    &req,
                                    pre_c.as_deref(),
                                    timeout,
                                )
                                .await;
                                if res.ok {
                                    let outcome =
                                        cdp_fetch_result_to_repeater_outcome(res, transport);
                                    let resp = outcome.response;
                                    let decoded = String::from_utf8_lossy(&resp.body);
                                    let head_str = String::from_utf8_lossy(&resp.raw_head);
                                    let grep_matched = !grep_pat.is_empty()
                                        && (head_str.contains(grep_pat.as_str())
                                            || decoded.contains(grep_pat.as_str()));
                                    let words = decoded.split_whitespace().count();
                                    let lines = decoded.lines().count();
                                    let resp_len = resp.raw_head.len() + resp.body.len();
                                    FuzzResultItem {
                                        index: concrete.index,
                                        position_index: concrete.position_index,
                                        payloads: concrete.payloads,
                                        status_code: resp.status_code,
                                        response_len: resp_len,
                                        word_count: words,
                                        line_count: lines,
                                        duration_ms: outcome.duration_ms,
                                        grep_matched,
                                        error: None,
                                        note: "Browser Fetch".to_owned(),
                                        request_raw: concrete.wire_bytes,
                                        response: Some(resp),
                                    }
                                } else {
                                    FuzzResultItem {
                                        index: concrete.index,
                                        position_index: concrete.position_index,
                                        payloads: concrete.payloads,
                                        status_code: 0,
                                        response_len: 0,
                                        word_count: 0,
                                        line_count: 0,
                                        duration_ms: res.elapsed_ms,
                                        grep_matched: false,
                                        error: Some(
                                            res.error
                                                .unwrap_or_else(|| "Browser Fetch 失败".to_owned()),
                                        ),
                                        note: String::new(),
                                        request_raw: concrete.wire_bytes,
                                        response: None,
                                    }
                                }
                            }
                            Err(err) => FuzzResultItem {
                                index: concrete.index,
                                position_index: concrete.position_index,
                                payloads: concrete.payloads,
                                status_code: 0,
                                response_len: 0,
                                word_count: 0,
                                line_count: 0,
                                duration_ms: started.elapsed().as_millis() as u64,
                                grep_matched: false,
                                error: Some(err),
                                note: String::new(),
                                request_raw: concrete.wire_bytes,
                                response: None,
                            },
                        },
                    };
                    let comp = comp_c.fetch_add(1, Ordering::Relaxed) + 1;
                    let immediate_batch = {
                        let mut guard = pending_c
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        guard.push(item);
                        if guard.len() >= 32 {
                            Some(std::mem::take(&mut *guard))
                        } else {
                            None
                        }
                    };
                    if let Some(batch) = immediate_batch {
                        let _ = tx_item.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                            rep_id,
                            run_id,
                            items: batch,
                            total,
                            completed: comp,
                            finished: false,
                            error: None,
                        }));
                        wake_item();
                    }
                });
            }

            while join_set.join_next().await.is_some() {}

            flusher_done.store(true, Ordering::Release);
            flusher.abort();

            let remaining = {
                let mut guard = pending.lock().unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            let final_comp = completed.load(Ordering::Relaxed);
            let hits = dom_hits.load(Ordering::Relaxed);
            let summary_res = if send_mode == FuzzerSendMode::BrowserDomXss {
                format!("完成 {final_comp}/{total} 条，捕获 {hits} 个 DOM-XSS 弹窗")
            } else {
                format!("完成 {final_comp}/{total} 条 {mode_name} 请求")
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserConsoleEntryAppended(BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: now_unix_ms(),
                    source: BrowserConsoleSource::Fuzzer,
                    source_label: format!("Fuzzer · {tab_title}"),
                    target_title: target_title.clone(),
                    code_or_summary: format!("结束 {mode_name}"),
                    result_text: summary_res.clone(),
                    value_type: "http".to_owned(),
                    console_logs: Vec::new(),
                    dialogs: Vec::new(),
                    ok: true,
                    elapsed_ms: 0,
                    detail_text: Some(format!(
                        "模式: {mode_name}\n标签页: {tab_title}\n目标页面: {target_title}\n完成进度: {final_comp}/{total}\n结果摘要: {summary_res}\n提示: 点击「跳转」可直接查看 Fuzzer 明细与差异对比。"
                    )),
                    replay_js: None,
                    jump_target: Some(BrowserConsoleJumpTarget::RepeaterTab {
                        tab_id: rep_id,
                        switch_to_fuzzer: true,
                    }),
                }),
            ));
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                rep_id,
                run_id,
                items: remaining,
                total,
                completed: final_comp,
                finished: true,
                error: None,
            }));
            wake();
        });
        run_id
    }

    /// Cancels an in-flight Repeater request for `tab_id`, if any.
    pub fn cancel_repeater(&mut self, tab_id: u64) {
        if let Some((_, cancel_tx)) = self.repeater_cancels.remove(&tab_id) {
            let _ = cancel_tx.send(true);
        }
    }

    /// Forwards a single HTTP/HTTPS request on-demand through the specified downstream proxy
    /// on the background Tokio runtime (never affects or mirrors main proxy traffic).
    pub fn forward_to_downstream(
        &self,
        downstream: DownstreamProxyRule,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        method: String,
        target_summary: String,
    ) {
        let downstream_name = downstream.name.clone();
        let opts = SendOptions {
            timeout: Duration::from_secs(20),
            strict_tls: false,
            upstream_rules: Some(downstream.to_single_target_rules()),
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            let result = send_raw_request(&target, &raw_wire, &method, opts, cancel_rx)
                .await
                .map(|outcome| (outcome.response.status_code, outcome.duration_ms))
                .map_err(|err| err.to_string());
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::DownstreamForwardFinished {
                    downstream_name,
                    target_summary,
                    result,
                },
            ));
            wake();
        });
    }

    /// Starts an asynchronous concurrent Fuzzer run for Repeater tab `rep_id`.
    ///
    /// Resolves payload sets (including wordlist disk files) on a blocking worker, builds a lazy
    /// [`FuzzPlan`], and streams coalesced [`BackendEvent::FuzzBatch`] updates every 50ms or 32 items.
    #[allow(clippy::too_many_arguments)]
    pub fn start_fuzz(
        &mut self,
        rep_id: u64,
        template_text: String,
        mode: AttackMode,
        payload_sets: Vec<PayloadSetConfig>,
        workspace_root: Option<PathBuf>,
        mut config: FuzzRunConfig,
    ) -> u64 {
        if config.upstream_rules.is_none() {
            config.upstream_rules = Some(self.desired_proxy_rules.clone());
        }
        self.set_fuzz_control(rep_id, FuzzControl::Stopped);
        let run_id = self.next_fuzz_run_id;
        self.next_fuzz_run_id = self.next_fuzz_run_id.saturating_add(1);
        let (ctrl_tx, ctrl_rx) = watch::channel(FuzzControl::Running);
        self.fuzz_controls.insert(rep_id, (run_id, ctrl_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let resolve_res = tokio::task::spawn_blocking(move || {
                let mut resolved = Vec::with_capacity(payload_sets.len());
                for set in payload_sets {
                    resolved.push(set.resolve(workspace_root.as_deref())?);
                }
                FuzzPlan::build(&template_text, mode, resolved)
            })
            .await;

            let plan = match resolve_res {
                Ok(Ok(plan)) => Arc::new(plan),
                Ok(Err(err)) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: Vec::new(),
                        total: 0,
                        completed: 0,
                        finished: true,
                        error: Some(err.to_string()),
                    }));
                    wake();
                    return;
                }
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: Vec::new(),
                        total: 0,
                        completed: 0,
                        finished: true,
                        error: Some(format!("Fuzzer 初始化失败: {err}")),
                    }));
                    wake();
                    return;
                }
            };

            let total = plan.total_requests;
            // Announce total immediately so UI displays `0 / total`.
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                rep_id,
                run_id,
                items: Vec::new(),
                total,
                completed: 0,
                finished: false,
                error: None,
            }));
            wake();

            let pending: Arc<Mutex<Vec<FuzzResultItem>>> = Arc::new(Mutex::new(Vec::new()));
            let completed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let flusher_done = Arc::new(AtomicBool::new(false));

            // Periodic 50ms coalesced batch flusher keeps UI smooth under high req/s.
            let flush_pending = Arc::clone(&pending);
            let flush_completed = Arc::clone(&completed_count);
            let flush_done = Arc::clone(&flusher_done);
            let flush_tx = event_tx.clone();
            let flush_wake = Arc::clone(&wake);
            let flusher = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(50));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if flush_done.load(Ordering::Acquire) {
                        break;
                    }
                    let batch = {
                        let mut guard = flush_pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if guard.is_empty() {
                            continue;
                        }
                        std::mem::take(&mut *guard)
                    };
                    let comp = flush_completed.load(Ordering::Relaxed);
                    let _ = flush_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: batch,
                        total,
                        completed: comp,
                        finished: false,
                        error: None,
                    }));
                    flush_wake();
                }
            });

            let cb_pending = Arc::clone(&pending);
            let cb_completed = Arc::clone(&completed_count);
            let cb_tx = event_tx.clone();
            let cb_wake = Arc::clone(&wake);
            let run_res = run_fuzz_plan(plan, config, ctrl_rx, move |item| {
                let comp = cb_completed.fetch_add(1, Ordering::Relaxed) + 1;
                let immediate_batch = {
                    let mut guard = cb_pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.push(item);
                    if guard.len() >= 32 {
                        Some(std::mem::take(&mut *guard))
                    } else {
                        None
                    }
                };
                if let Some(batch) = immediate_batch {
                    let _ = cb_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        items: batch,
                        total,
                        completed: comp,
                        finished: false,
                        error: None,
                    }));
                    cb_wake();
                }
            })
            .await;

            flusher_done.store(true, Ordering::Release);
            flusher.abort();

            let remaining = {
                let mut guard = pending.lock().unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            let final_comp = completed_count.load(Ordering::Relaxed);
            let error = run_res.err().map(|e| e.to_string());
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::FuzzBatch {
                rep_id,
                run_id,
                items: remaining,
                total,
                completed: final_comp,
                finished: true,
                error,
            }));
            wake();
        });
        run_id
    }

    /// Updates live Pause / Resume / Stop control for an active Fuzzer run on `rep_id`.
    pub fn set_fuzz_control(&mut self, rep_id: u64, control: FuzzControl) {
        if control == FuzzControl::Stopped {
            if let Some((_, ctrl_tx)) = self.fuzz_controls.remove(&rep_id) {
                let _ = ctrl_tx.send(FuzzControl::Stopped);
            }
        } else if let Some((_, ctrl_tx)) = self.fuzz_controls.get(&rep_id) {
            let _ = ctrl_tx.send(control);
        }
    }

    /// Spawns a new interactive PTY shell in `cwd`, waking the UI on output/exit.
    pub fn spawn_terminal(
        &self,
        cwd: PathBuf,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSession, String> {
        let tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let mut env = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            env.push((
                "FLOATSUITE_BIN".to_owned(),
                exe.to_string_lossy().into_owned(),
            ));
        }
        let cfg = TerminalConfig {
            cwd,
            rows: rows.max(1),
            cols: cols.max(1),
            env,
            ..TerminalConfig::default()
        };
        TerminalSession::spawn(
            cfg,
            Arc::new(move || {
                let _ = tx.send(RawBackendEvent::Other(BackendEvent::TerminalOutput));
                wake();
            }),
        )
        .map_err(|err| format!("启动终端失败: {err}"))
    }

    /// Drains all pending proxy control messages and backend events without blocking,
    /// coalescing consecutive high-frequency stream/progress events to avoid UI-thread storms.
    pub fn drain_events(&mut self) -> Vec<BackendEvent> {
        // Clear coalesced wake flag BEFORE draining channels (`SeqCst` pairs with `swap(true, SeqCst)`
        // in `wake_cb` so any event pushed concurrently either appears in this drain or triggers a
        // fresh OS wakeup).
        self.wake_pending.store(false, Ordering::SeqCst);
        let mut events = Vec::new();
        while let Ok(ctl) = self.proxy_ctl_rx.try_recv() {
            match ctl {
                ProxyControlMsg::Started {
                    generation,
                    listen_addr,
                    intercept,
                    plugin_internal_token,
                } => {
                    if generation == self.proxy_gen {
                        self.proxy_starting = false;
                        self.proxy_running = true;
                        intercept.set_enabled(self.desired_intercept);
                        self.proxy_intercept = Some(intercept);
                        self.plugin_manager
                            .set_plugin_internal_token(Some(plugin_internal_token));
                        self.plugin_manager
                            .set_proxy_addr(Some(format!("http://{listen_addr}")));
                        // `floatsuite-proxy` is the single source of truth for `ProxyEvent::Started`.
                    }
                }
                ProxyControlMsg::StartFailed { generation, error } => {
                    if generation == self.proxy_gen {
                        self.proxy_starting = false;
                        self.proxy_running = false;
                        self.plugin_manager.set_proxy_addr(None);
                        self.plugin_manager.set_plugin_internal_token(None);
                        events.push(BackendEvent::Proxy(ProxyEvent::Error(error)));
                    }
                }
            }
        }
        while let Ok(raw) = self.event_rx.try_recv() {
            match raw {
                RawBackendEvent::Proxy { generation, event } => {
                    if generation == self.proxy_gen {
                        if matches!(event, ProxyEvent::Stopped) {
                            self.proxy_starting = false;
                            self.proxy_running = false;
                            self.proxy_intercept = None;
                            self.plugin_manager.set_proxy_addr(None);
                            self.plugin_manager.set_plugin_internal_token(None);
                        }
                        events.push(BackendEvent::Proxy(event));
                    }
                }
                RawBackendEvent::Other(ev) => {
                    if let BackendEvent::RepeaterFinished {
                        tab_id, send_id, ..
                    } = &ev
                        && self
                            .repeater_cancels
                            .get(tab_id)
                            .is_some_and(|(active, _)| active == send_id)
                    {
                        self.repeater_cancels.remove(tab_id);
                    }
                    if let BackendEvent::WsSessionClosed {
                        tab_id, session_id, ..
                    } = &ev
                        && self
                            .ws_sessions
                            .get(tab_id)
                            .is_some_and(|(active, _)| active == session_id)
                    {
                        self.ws_sessions.remove(tab_id);
                    }
                    if let BackendEvent::FuzzBatch {
                        rep_id,
                        run_id,
                        finished: true,
                        ..
                    } = &ev
                        && self
                            .fuzz_controls
                            .get(rep_id)
                            .is_some_and(|(active, _)| active == run_id)
                    {
                        self.fuzz_controls.remove(rep_id);
                    }
                    Self::push_coalesced_backend_event(&mut events, ev);
                }
            }
        }
        events
    }

    /// Merges adjacent high-frequency events of the same stream into the tail of `events` to
    /// eliminate redundant per-chunk allocations and UI-thread updates under bursts.
    fn push_coalesced_backend_event(events: &mut Vec<BackendEvent>, ev: BackendEvent) {
        match ev {
            BackendEvent::TerminalOutput => {
                if !matches!(events.last(), Some(BackendEvent::TerminalOutput)) {
                    events.push(BackendEvent::TerminalOutput);
                }
            }
            BackendEvent::AiChatDelta {
                request_id,
                content,
                reasoning,
                tool_est_tokens,
            } => {
                if let Some(BackendEvent::AiChatDelta {
                    request_id: prev_id,
                    content: prev_content,
                    reasoning: prev_reasoning,
                    tool_est_tokens: prev_est,
                }) = events.last_mut()
                    && *prev_id == request_id
                {
                    prev_content.push_str(&content);
                    prev_reasoning.push_str(&reasoning);
                    *prev_est += tool_est_tokens;
                    return;
                }
                events.push(BackendEvent::AiChatDelta {
                    request_id,
                    content,
                    reasoning,
                    tool_est_tokens,
                });
            }
            BackendEvent::RepeaterStreamChunk {
                tab_id,
                send_id,
                chunk,
                events: sse_evs,
                elapsed_ms,
            } => {
                if let Some(BackendEvent::RepeaterStreamChunk {
                    tab_id: prev_tab,
                    send_id: prev_send,
                    chunk: prev_chunk,
                    events: prev_evs,
                    elapsed_ms: prev_elapsed,
                }) = events.last_mut()
                    && *prev_tab == tab_id
                    && *prev_send == send_id
                {
                    // Cap buffered raw chunk bytes at `MAX_CAPTURE_BODY_BYTES + 1` so truncation
                    // detection stays exact without unbounded memory growth during a burst.
                    let cap = MAX_CAPTURE_BODY_BYTES.saturating_add(1);
                    let room = cap.saturating_sub(prev_chunk.len());
                    if room > 0 && !chunk.is_empty() {
                        let take = chunk.len().min(room);
                        prev_chunk.extend_from_slice(&chunk[..take]);
                    }
                    let ev_room = floatsuite_core::sse::MAX_SSE_EVENTS.saturating_sub(prev_evs.len());
                    if ev_room > 0 && !sse_evs.is_empty() {
                        prev_evs.extend(sse_evs.into_iter().take(ev_room));
                    }
                    *prev_elapsed = elapsed_ms;
                    return;
                }
                events.push(BackendEvent::RepeaterStreamChunk {
                    tab_id,
                    send_id,
                    chunk,
                    events: sse_evs,
                    elapsed_ms,
                });
            }
            BackendEvent::PluginStateChanged {
                workspace_gen,
                plugin_id,
                revision,
            } => {
                if let Some(BackendEvent::PluginStateChanged {
                    workspace_gen: prev_gen,
                    plugin_id: prev_pid,
                    revision: prev_rev,
                }) = events.last_mut()
                    && *prev_gen == workspace_gen
                    && *prev_pid == plugin_id
                {
                    *prev_rev = (*prev_rev).max(revision);
                    return;
                }
                events.push(BackendEvent::PluginStateChanged {
                    workspace_gen,
                    plugin_id,
                    revision,
                });
            }
            BackendEvent::FuzzBatch {
                rep_id,
                run_id,
                items,
                total,
                completed,
                finished,
                error,
            } => {
                if let Some(BackendEvent::FuzzBatch {
                    rep_id: prev_rep,
                    run_id: prev_run,
                    items: prev_items,
                    total: prev_total,
                    completed: prev_comp,
                    finished: prev_fin,
                    error: prev_err,
                }) = events.last_mut()
                    && *prev_rep == rep_id
                    && *prev_run == run_id
                    && !*prev_fin
                {
                    prev_items.extend(items);
                    *prev_total = (*prev_total).max(total);
                    *prev_comp = (*prev_comp).max(completed);
                    *prev_fin |= finished;
                    if prev_err.is_none() {
                        *prev_err = error;
                    }
                    return;
                }
                events.push(BackendEvent::FuzzBatch {
                    rep_id,
                    run_id,
                    items,
                    total,
                    completed,
                    finished,
                    error,
                });
            }
            other => events.push(other),
        }
    }

    /// Starts a non-blocking cancelable multi-source workspace search on the background pool.
    ///
    /// Concurrently executes:
    /// 1. Fast structured module search (History FTS5 trigram, SQLite `.db` files inside
    ///    `.floatsuite/data/`, and loaded Plugin metadata/logs/`onSearch` hooks).
    /// 2. Multi-threaded parallel file search across `root` (+ optional `~/.floatsuite`) —
    ///    flushing batched [`BackendEvent::WorkspaceSearchBatch`] events every 50ms.
    #[allow(clippy::too_many_arguments)]
    pub fn start_workspace_search(
        &self,
        search_id: u64,
        root: PathBuf,
        global_root: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        query: SearchQuery,
        dirty_buffers: HashMap<PathBuf, String>,
        search_files: bool,
        search_history: bool,
        search_data: bool,
        search_plugins: bool,
    ) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        let matcher = match CompiledMatcher::compile(&query) {
            Ok(m) => Arc::new(m),
            Err(err) => {
                let _ = self.event_tx.send(RawBackendEvent::Other(
                    BackendEvent::WorkspaceSearchDone {
                        search_id,
                        scanned: 0,
                        truncated: false,
                        error: Some(err),
                    },
                ));
                (self.wake_callback())();
                return cancel;
            }
        };

        let need_modules = search_history || search_data || search_plugins;
        let total_tasks = usize::from(search_files) + usize::from(need_modules);
        if total_tasks == 0 {
            let _ = self.event_tx.send(RawBackendEvent::Other(
                BackendEvent::WorkspaceSearchDone {
                    search_id,
                    scanned: 0,
                    truncated: false,
                    error: None,
                },
            ));
            (self.wake_callback())();
            return cancel;
        }

        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(total_tasks));
        let file_stats = Arc::new(Mutex::new((0usize, false, Option::<String>::None)));

        // Task 1: Structured modules (History FTS5 + `data.db` SQLite + Plugins/`onSearch`).
        if need_modules {
            let cancel_mod = Arc::clone(&cancel);
            let event_tx = self.event_tx.clone();
            let wake = self.wake_callback();
            let history_store = self.history_store.clone();
            let plugin_manager = Arc::clone(&self.plugin_manager);
            let query_mod = query.clone();
            let matcher_mod = Arc::clone(&matcher);
            let pending_mod = Arc::clone(&pending);
            let file_stats_mod = Arc::clone(&file_stats);

            self.runtime.spawn_blocking(move || {
                let history_hits = if search_history && !cancel_mod.load(Ordering::Relaxed) {
                    history_store
                        .as_ref()
                        .and_then(|s| s.search_global(&query_mod, &matcher_mod, 120, &cancel_mod).ok())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let sqlite_hits = if search_data && !cancel_mod.load(Ordering::Relaxed) {
                    let mut hits = Vec::new();
                    if let Some(dir) = data_dir.as_deref()
                        && dir.is_dir()
                    {
                        let mut db_files = Vec::new();
                        collect_sqlite_files(dir, 0, &mut db_files);
                        for db_path in db_files {
                            if cancel_mod.load(Ordering::Relaxed) || hits.len() >= 120 {
                                break;
                            }
                            let remaining = 120 - hits.len();
                            if let Ok(found) = search_sqlite_database(
                                &db_path,
                                &query_mod,
                                &matcher_mod,
                                remaining,
                                &cancel_mod,
                            ) {
                                hits.extend(found);
                            }
                        }
                    }
                    hits
                } else {
                    Vec::new()
                };
                let plugin_hits = if search_plugins && !cancel_mod.load(Ordering::Relaxed) {
                    plugin_manager.search_plugins(&query_mod, &matcher_mod, 80, &cancel_mod)
                } else {
                    Vec::new()
                };

                if !cancel_mod.load(Ordering::Relaxed)
                    && (!history_hits.is_empty() || !sqlite_hits.is_empty() || !plugin_hits.is_empty())
                {
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceSearchModuleHits {
                            search_id,
                            history: history_hits,
                            sqlite: sqlite_hits,
                            plugins: plugin_hits,
                        },
                    ));
                    wake();
                }

                if pending_mod.fetch_sub(1, Ordering::AcqRel) == 1
                    && !cancel_mod.load(Ordering::Relaxed)
                {
                    let (scanned, truncated, error) = file_stats_mod
                        .lock()
                        .map(|mut g| (g.0, g.1, g.2.take()))
                        .unwrap_or((0, false, None));
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceSearchDone {
                            search_id,
                            scanned,
                            truncated,
                            error,
                        },
                    ));
                    wake();
                }
            });
        }

        // Task 2: Parallel workspace (+ optional `~/.floatsuite`) file scanner.
        if search_files {
            let cancel_bg = Arc::clone(&cancel);
            let event_tx = self.event_tx.clone();
            let wake = self.wake_callback();
            let pending_files = Arc::clone(&pending);
            let file_stats_files = Arc::clone(&file_stats);

            self.runtime.spawn_blocking(move || {
                let batch_state = Mutex::new((Vec::<FileSearchResult>::with_capacity(24), Instant::now(), 0usize));
                let extra_vec: Vec<(&str, &Path)> = global_root
                    .as_deref()
                    .map(|p| vec![("~/.floatsuite", p)])
                    .unwrap_or_default();

                let outcome = search_workspace_multi(
                    &root,
                    &extra_vec,
                    &query,
                    &dirty_buffers,
                    &cancel_bg,
                    |file_res| {
                        if let Ok(mut st) = batch_state.lock() {
                            st.2 += 1;
                            st.0.push(file_res);
                            if st.0.len() >= 24 || st.1.elapsed() >= Duration::from_millis(50) {
                                let files = std::mem::take(&mut st.0);
                                let scanned = st.2;
                                st.1 = Instant::now();
                                drop(st);
                                let _ = event_tx.send(RawBackendEvent::Other(
                                    BackendEvent::WorkspaceSearchBatch {
                                        search_id,
                                        files,
                                        scanned,
                                    },
                                ));
                                wake();
                            }
                        }
                    },
                );

                if !cancel_bg.load(Ordering::Relaxed) {
                    if let Ok(mut st) = batch_state.lock()
                        && !st.0.is_empty()
                    {
                        let files = std::mem::take(&mut st.0);
                        let scanned = st.2;
                        drop(st);
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::WorkspaceSearchBatch {
                                search_id,
                                files,
                                scanned,
                            },
                        ));
                        wake();
                    }
                    if let Ok(mut guard) = file_stats_files.lock() {
                        match outcome {
                            Ok(summary) if !summary.cancelled => {
                                guard.0 = summary.scanned_files;
                                guard.1 = summary.truncated;
                            }
                            Err(err) => {
                                guard.2 = Some(err);
                            }
                            _ => {}
                        }
                    }
                }

                if pending_files.fetch_sub(1, Ordering::AcqRel) == 1
                    && !cancel_bg.load(Ordering::Relaxed)
                {
                    let (scanned, truncated, error) = file_stats_files
                        .lock()
                        .map(|mut g| (g.0, g.1, g.2.take()))
                        .unwrap_or((0, false, None));
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceSearchDone {
                            search_id,
                            scanned,
                            truncated,
                            error,
                        },
                    ));
                    wake();
                }
            });
        }

        cancel
    }

    /// Applies a global replace across non-open workspace disk files on the background pool.
    pub fn replace_workspace_files(
        &self,
        paths: Vec<PathBuf>,
        query: SearchQuery,
        replacement: String,
    ) {
        let workspace_gen = self.workspace_gen();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let matcher = match CompiledMatcher::compile(&query) {
                Ok(m) => m,
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceReplaceDone {
                            workspace_gen,
                            files_changed: 0,
                            replacements: 0,
                            succeeded_paths: Vec::new(),
                            errors: vec![err],
                        },
                    ));
                    wake();
                    return;
                }
            };
            let mut files_changed = 0usize;
            let mut replacements = 0usize;
            let mut succeeded_paths = Vec::new();
            let mut errors = Vec::new();
            for path in paths {
                match replace_in_disk_file(&path, &matcher, &replacement) {
                    Ok(n) if n > 0 => {
                        files_changed += 1;
                        replacements += n;
                        succeeded_paths.push(path);
                    }
                    Ok(_) => {
                        succeeded_paths.push(path);
                    }
                    Err(err) => errors.push(err),
                }
            }
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::WorkspaceReplaceDone {
                    workspace_gen,
                    files_changed,
                    replacements,
                    succeeded_paths,
                    errors,
                },
            ));
            wake();
        });
    }

    /// Opens an HTTP/HTTPS `url` in the OS default browser on the background pool
    /// (skipped when `launch_os_browser` is `false` during headless tests).
    pub fn open_url_in_browser(&self, url: String, launch_os_browser: bool) {
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let outcome = (|| -> Result<String, String> {
                let trimmed = url.trim();
                let valid_scheme =
                    trimmed.starts_with("http://") || trimmed.starts_with("https://");
                if !valid_scheme || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
                    return Err(format!("无效的目标 URL: {trimmed}"));
                }
                if launch_os_browser {
                    #[cfg(target_os = "macos")]
                    let open_res: Result<(), String> = std::process::Command::new("open")
                        .arg(trimmed)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map_err(|e| format!("调用系统浏览器失败: {e}"))
                        .and_then(|s| {
                            if s.success() {
                                Ok(())
                            } else {
                                Err(format!("系统浏览器打开失败 (exit={s})"))
                            }
                        });
                    #[cfg(target_os = "windows")]
                    let open_res: Result<(), String> = {
                        use std::ptr::{null, null_mut};
                        use windows_sys::Win32::UI::Shell::ShellExecuteW;
                        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

                        let verb: Vec<u16> = "open\0".encode_utf16().collect();
                        let target: Vec<u16> = trimmed.encode_utf16().chain([0]).collect();
                        // SAFETY: `verb` and `target` are NUL-terminated UTF-16 buffers valid for the call.
                        let rc = unsafe {
                            ShellExecuteW(
                                null_mut(),
                                verb.as_ptr(),
                                target.as_ptr(),
                                null(),
                                null(),
                                SW_SHOWNORMAL,
                            )
                        } as usize;
                        if rc > 32 {
                            Ok(())
                        } else {
                            Err(format!("系统浏览器打开失败 (ShellExecuteW={rc})"))
                        }
                    };
                    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
                    let open_res: Result<(), String> = std::process::Command::new("xdg-open")
                        .arg(trimmed)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map_err(|e| format!("调用系统浏览器失败: {e}"))
                        .and_then(|s| {
                            if s.success() {
                                Ok(())
                            } else {
                                Err(format!("系统浏览器打开失败 (exit={s})"))
                            }
                        });
                    open_res?;
                }
                Ok(trimmed.to_owned())
            })();
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::BrowserPreviewOpened(outcome),
            ));
            wake();
        });
    }

    #[cfg(test)]
    pub(crate) fn inject_event_for_test(&self, ev: BackendEvent) {
        let _ = self.event_tx.send(RawBackendEvent::Other(ev));
    }

    /// Triggers an immediate unconditional wake notification if a waker is installed.
    pub fn notify_wake(&self) {
        self.wake_pending.store(true, Ordering::SeqCst);
        let guard = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waker) = guard.as_ref() {
            waker.wake();
        } else {
            self.wake_pending.store(false, Ordering::SeqCst);
        }
    }

    /// Schedules a single lightweight UI wakeup after `delay` (used for throttle flushes and
    /// auto-hiding transient notices without busy-polling), snapping delays >= 50ms up to 16ms
    /// boundaries and deduplicating overlapping timers so bursts spawn at most one task per bucket.
    pub fn schedule_wake_after(&self, delay: Duration) {
        let now = Instant::now();
        const COALESCE_WINDOW: Duration = Duration::from_millis(16);
        let deadline = if delay >= Duration::from_millis(50) {
            let now_ms = now.saturating_duration_since(self.wake_epoch).as_millis() as u64;
            let raw_ms = now_ms.saturating_add(delay.as_millis() as u64);
            let bucket_ms = raw_ms.div_ceil(16).saturating_mul(16);
            self.wake_epoch + Duration::from_millis(bucket_ms)
        } else {
            now + delay
        };
        {
            let mut list = self
                .scheduled_wakes
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            list.retain(|&t| t > now);
            if list
                .iter()
                .any(|&existing| existing >= deadline && existing <= deadline + COALESCE_WINDOW)
            {
                return;
            }
            list.push(deadline);
        }
        let sleep_dur = deadline.saturating_duration_since(now);
        let scheduled_wakes = Arc::clone(&self.scheduled_wakes);
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            tokio::time::sleep(sleep_dur).await;
            {
                let now = Instant::now();
                let mut list = scheduled_wakes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                list.retain(|&t| t > now && t != deadline);
            }
            wake();
        });
    }
}

impl Drop for BackendBridge {
    fn drop(&mut self) {
        if let Some(cancel) = self.workspace_watch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(cancel) = self.global_watch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.cancel_ai_chat();
        self.history_cancel.store(true, Ordering::Release);
        self.ws_history_cancel.store(true, Ordering::Release);
        for (_, (_, cancel_tx)) in self.repeater_cancels.drain() {
            let _ = cancel_tx.send(true);
        }
        for (_, (_, cmd_tx)) in self.ws_sessions.drain() {
            let _ = cmd_tx.send(WsRepeaterCmd::Disconnect);
        }
        for (_, (_, ctrl_tx)) in self.fuzz_controls.drain() {
            let _ = ctrl_tx.send(FuzzControl::Stopped);
        }
        let (done_tx, done_rx) = oneshot::channel();
        let _ = self
            .proxy_actor_tx
            .send(ProxyActorCmd::Stop { done: Some(done_tx) });
        let (tunnel_done_tx, tunnel_done_rx) = oneshot::channel();
        let _ = self.browser_tunnel_actor_tx.send(BrowserTunnelActorCmd::Stop {
            done: Some(tunnel_done_tx),
        });
        self.runtime.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_millis(300), done_rx).await;
            let _ = tokio::time::timeout(Duration::from_millis(300), tunnel_done_rx).await;
        });
        // Replace runtime? We can't move out of &mut self in Drop, so Tokio shuts down on field drop.
        // All child PTYs live in `FloatSuiteApp::terminals` / `bottom_terminal` and terminate on Drop.
    }
}

fn collect_sqlite_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 32 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_sqlite_files(&p, depth + 1, out);
        } else if ft.is_file()
            && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                e.eq_ignore_ascii_case("db")
                    || e.eq_ignore_ascii_case("sqlite")
                    || e.eq_ignore_ascii_case("sqlite3")
            })
        {
            out.push(p);
        }
    }
}

/// Deterministic positive `i64` session ID derived from a `.chat` file path so UI popover
/// selection IDs stay stable across reloads.
pub fn chat_path_session_id(path: &Path) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let positive = (hash & 0x7fff_ffff_ffff_ffff) as i64;
    if positive == 0 { 1 } else { positive }
}

fn chat_summaries_to_ai_sessions(files: &[ChatFileSummary]) -> Vec<AiSessionSummary> {
    files
        .iter()
        .map(|f| AiSessionSummary {
            id: chat_path_session_id(&f.path),
            title: f.title.clone(),
            created_at: f.created_at,
            updated_at: f.updated_at,
            message_count: f.message_count as u64,
        })
        .collect()
}

fn chat_messages_to_persisted(msgs: Vec<ChatFileMessage>) -> Vec<PersistedAiMessage> {
    msgs.into_iter()
        .map(|m| {
            let images: Vec<PersistedAiImage> =
                serde_json::from_str(&m.images_json).unwrap_or_default();
            let tool_calls: Vec<PersistedAiToolCall> =
                serde_json::from_str(&m.tools_json).unwrap_or_default();
            PersistedAiMessage {
                role: m.role,
                content: m.content,
                reasoning: m.reasoning,
                thinking_secs: m.thinking_secs,
                context_label: m.context_label,
                wire_content: m.wire_content,
                images,
                tool_calls,
                interrupted: m.interrupted,
                compacted_count: m.compacted_count,
                compact_tokens_before: m.compact_tokens_before,
                compact_tokens_after: m.compact_tokens_after,
                compact_auto: m.compact_auto,
                created_at: m.created_at,
            }
        })
        .collect()
}

fn persisted_to_chat_messages(msgs: Vec<PersistedAiMessage>) -> Vec<ChatFileMessage> {
    msgs.into_iter()
        .map(|m| ChatFileMessage {
            role: m.role,
            content: m.content,
            reasoning: m.reasoning,
            thinking_secs: m.thinking_secs,
            context_label: m.context_label,
            wire_content: m.wire_content,
            images_json: serde_json::to_string(&m.images).unwrap_or_else(|_| "[]".to_owned()),
            tools_json: serde_json::to_string(&m.tool_calls).unwrap_or_else(|_| "[]".to_owned()),
            interrupted: m.interrupted,
            compacted_count: m.compacted_count,
            compact_tokens_before: m.compact_tokens_before,
            compact_tokens_after: m.compact_tokens_after,
            compact_auto: m.compact_auto,
            created_at: m.created_at,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::Instant;

    #[test]
    fn parse_ai_endpoint_handles_paths_ports_and_rejects_invalid_urls() {
        let (target, endpoint, host) =
            parse_ai_endpoint("https://api.openai.com/v1").expect("default endpoint");
        assert_eq!(target.scheme, "https");
        assert_eq!(target.host, "api.openai.com");
        assert_eq!(target.port, 443);
        assert_eq!(endpoint, "/v1/chat/completions");
        assert_eq!(host, "api.openai.com");

        let (target, endpoint, host) =
            parse_ai_endpoint("http://127.0.0.1:9000/").expect("local endpoint");
        assert_eq!(target.scheme, "http");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 9000);
        assert_eq!(endpoint, "/chat/completions");
        assert_eq!(host, "127.0.0.1:9000");

        let (_, endpoint, _) =
            parse_ai_endpoint("https://proxy.local/openai/v1/chat/completions")
                .expect("full chat path kept as-is");
        assert_eq!(endpoint, "/openai/v1/chat/completions");

        let (target, endpoint, host) =
            parse_ai_endpoint("http://[::1]:8080/v1").expect("ipv6 endpoint");
        assert_eq!(target.host, "[::1]");
        assert_eq!(target.port, 8080);
        assert_eq!(endpoint, "/v1/chat/completions");
        assert_eq!(host, "[::1]:8080");

        assert!(parse_ai_endpoint("").is_err());
        assert!(parse_ai_endpoint("api.openai.com/v1").is_err());
        assert!(parse_ai_endpoint("ftp://api.openai.com/v1").is_err());
        assert!(parse_ai_endpoint("http://127.0.0.1:notaport/v1").is_err());

        // /models path derivation works for both base URLs and full chat completion URLs.
        let (_, base, _) = parse_http_endpoint("https://api.openai.com/v1", "AI").expect("base");
        assert_eq!(ai_models_path(&base), "/v1/models");
        let (_, full, _) =
            parse_http_endpoint("https://api.openai.com/v1/chat/completions", "AI").expect("full");
        assert_eq!(ai_models_path(&full), "/v1/models");
    }

    #[test]
    fn match_models_dev_model_prefers_same_host_and_extracts_reasoning_levels() {
        let catalog = serde_json::json!({
            "gateway": {
                "id": "gateway",
                "name": "Gateway",
                "api": "https://gateway.example.com/v1",
                "models": {
                    "shared-model": {
                        "id": "shared-model",
                        "name": "Shared (Gateway)",
                        "reasoning": false,
                        "limit": {"context": 8000, "output": 1000}
                    }
                }
            },
            "direct": {
                "id": "direct",
                "name": "Direct Provider",
                "api": "https://api.example.com/v1",
                "models": {
                    "shared-model": {
                        "id": "shared-model",
                        "name": "Shared (Direct)",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high"]}],
                        "temperature": true,
                        "tool_call": true,
                        "limit": {"context": 128000, "output": 16384},
                        "cost": {"input": 0.1, "output": 0.4},
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    },
                    "alias-model": {
                        "id": "canonical-model",
                        "name": "Canonical",
                        "canonical_model_id": "alias-model",
                        "reasoning": false,
                        "limit": {"context": 32000, "output": 4096}
                    }
                }
            }
        });
        let info = match_models_dev_model(&catalog, "https://api.example.com/v1", "shared-model")
            .expect("host-matched model");
        assert_eq!(info.provider, "Direct Provider");
        assert_eq!(info.name, "Shared (Direct)");
        assert_eq!(info.reasoning_options, vec!["low", "medium", "high"]);
        assert_eq!(info.limit_context, Some(128000));
        assert_eq!(info.limit_output, Some(16384));
        assert_eq!(info.cost_input, Some(0.1));
        assert_eq!(info.modalities_input, vec!["text", "image"]);

        let fallback = match_models_dev_model(&catalog, "https://other.example/v1", "alias-model")
            .expect("canonical fallback");
        assert_eq!(fallback.id, "alias-model");
        assert_eq!(fallback.name, "Canonical");
        assert_eq!(fallback.limit_output, Some(4096));
        assert!(
            match_models_dev_model(&catalog, "https://api.example.com/v1", "missing").is_none()
        );

        // Providers such as OpenAI omit `api` in models.dev; id/name host-label matching covers them.
        let api_less = serde_json::json!({
            "openai": {
                "id": "openai",
                "name": "OpenAI",
                "models": {
                    "gpt-4.1-mini": {
                        "id": "gpt-4.1-mini",
                        "name": "GPT-4.1 mini",
                        "reasoning": false,
                        "temperature": true,
                        "limit": {"context": 1047576, "output": 32768}
                    }
                }
            }
        });
        let matched = match_models_dev_model(&api_less, "https://api.openai.com/v1", "gpt-4.1-mini")
            .expect("api-less provider host-label match");
        assert_eq!(matched.provider, "OpenAI");
        assert_eq!(matched.limit_output, Some(32768));
    }

    #[test]
    fn stale_proxy_generation_events_are_dropped_and_started_is_single() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let ws_dir = tempfile::tempdir().expect("temp ws dir");
        let ws = Workspace::open(ws_dir.path().to_path_buf()).expect("open workspace");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.open_workspace_store(&ws).expect("open store");

        // Stale event from an earlier generation must be dropped.
        let stale_gen = bridge.proxy_gen;
        bridge.proxy_gen = stale_gen + 1;
        let current_gen = bridge.proxy_gen;
        let stale_addr: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let current_addr: SocketAddr = "127.0.0.1:8888".parse().unwrap();
        let _ = bridge.event_tx.send(RawBackendEvent::Proxy {
            generation: stale_gen,
            event: ProxyEvent::Started(stale_addr),
        });
        let _ = bridge.event_tx.send(RawBackendEvent::Proxy {
            generation: stale_gen,
            event: ProxyEvent::Stopped,
        });
        let _ = bridge.event_tx.send(RawBackendEvent::Proxy {
            generation: current_gen,
            event: ProxyEvent::Started(current_addr),
        });

        let drained = bridge.drain_events();
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            drained[0],
            BackendEvent::Proxy(ProxyEvent::Started(addr)) if addr == current_addr
        ));

        // Real proxy start emits exactly one `ProxyEvent::Started`, and `stop_proxy` bumps
        // generation so trailing stale events do not leak into subsequent drains.
        bridge
            .start_proxy(ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                ..Default::default()
            })
            .expect("start proxy");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut started_count = 0usize;
        while !bridge.proxy_running || started_count == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for proxy start");
            for ev in bridge.drain_events() {
                if matches!(ev, BackendEvent::Proxy(ProxyEvent::Started(_))) {
                    started_count += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Drain one extra time to confirm no duplicate `Started` arrives.
        std::thread::sleep(Duration::from_millis(30));
        for ev in bridge.drain_events() {
            if matches!(ev, BackendEvent::Proxy(ProxyEvent::Started(_))) {
                started_count += 1;
            }
        }
        assert_eq!(started_count, 1);

        let old_gen = bridge.proxy_gen;
        bridge.stop_proxy();
        let _ = bridge.event_tx.send(RawBackendEvent::Proxy {
            generation: old_gen,
            event: ProxyEvent::Stopped,
        });
        assert!(bridge.drain_events().is_empty());
    }

    #[test]
    fn close_workspace_resets_desired_intercept() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let ws1_dir = tempfile::tempdir().expect("temp ws1 dir");
        let ws2_dir = tempfile::tempdir().expect("temp ws2 dir");
        let ws1 = Workspace::open(ws1_dir.path().to_path_buf()).expect("open ws1");
        let ws2 = Workspace::open(ws2_dir.path().to_path_buf()).expect("open ws2");

        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.open_workspace_store(&ws1).expect("open store 1");
        bridge.set_intercept_enabled(true);
        assert!(bridge.desired_intercept);

        bridge.close_workspace();
        assert!(!bridge.desired_intercept);

        bridge.set_intercept_enabled(true);
        assert!(bridge.desired_intercept);
        bridge.open_workspace_store(&ws2).expect("open store 2");
        assert!(!bridge.desired_intercept);

        bridge
            .start_proxy(ProxyConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                strict_upstream_tls: false,
                plugin_hook: None,
                rules: Default::default(),
                ..Default::default()
            })
            .expect("start proxy");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !bridge.proxy_running {
            assert!(Instant::now() < deadline, "timed out waiting for proxy start");
            let _ = bridge.drain_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        let handle_intercept = bridge
            .proxy_intercept
            .as_ref()
            .expect("proxy intercept")
            .clone();
        assert!(!handle_intercept.is_enabled());
        bridge.close_workspace();
    }

    #[test]
    fn sse_line_decoder_reassembles_split_utf8_and_parses_deltas() {
        let full_chunk = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考中\",\"content\":\"你好世界\"}}]}\r\n\r\ndata: [DONE]\n";
        let bytes = full_chunk.as_bytes();
        // Split right inside a 3-byte UTF-8 Chinese character to verify boundary safety.
        let mut decoder = SseLineDecoder::default();
        let mut lines = Vec::new();
        for piece in bytes.chunks(5) {
            lines.extend(decoder.push_bytes(piece));
        }
        if let Some(tail) = decoder.finish() {
            lines.push(tail);
        }
        let mut content = String::new();
        let mut reasoning = String::new();
        for line in &lines {
            if let Some((c, r, _)) = parse_sse_data_line(line).expect("valid sse line") {
                content.push_str(&c);
                reasoning.push_str(&r);
            }
        }
        assert_eq!(reasoning, "思考中");
        assert_eq!(content, "你好世界");
    }

    #[test]
    fn non_streaming_json_fallback_extracts_content_and_reasoning() {
        let body = r#"{"choices":[{"message":{"content":"最终回答","reasoning_content":"先分析请求头"}}],"usage":{"prompt_tokens":120,"completion_tokens":45,"total_tokens":165}}"#;
        let (content, reasoning, usage) =
            parse_non_streaming_chat_json(body).expect("json fallback");
        assert_eq!(content, "最终回答");
        assert_eq!(reasoning, "先分析请求头");
        assert_eq!(usage, Some(165));
    }

    #[test]
    fn match_models_dev_model_strips_gateway_prefixes_and_explicit_context_suffixes() {
        let catalog = serde_json::json!({
            "deepseek": {
                "id": "deepseek",
                "name": "DeepSeek",
                "api": "https://api.deepseek.com/v1",
                "models": {
                    "deepseek-v4.1-flash": {
                        "id": "deepseek-v4.1-flash",
                        "name": "DeepSeek V4.1 Flash",
                        "reasoning": true,
                        "limit": {"context": 128000, "output": 16384}
                    }
                }
            },
            "xai": {
                "id": "xai",
                "name": "xAI",
                "models": {
                    "grok-4.5": {
                        "id": "grok-4.5",
                        "name": "Grok 4.5",
                        "reasoning": true,
                        "limit": {"context": 256000, "output": 32768}
                    }
                }
            }
        });

        let routed = match_models_dev_model(
            &catalog,
            "http://10.66.66.6:3425/v1",
            "auto/deepseek-v4.1-flash",
        )
        .expect("gateway prefix stripped");
        assert_eq!(routed.provider, "DeepSeek");
        assert_eq!(routed.limit_context, Some(128000));

        let multi_prefix = match_models_dev_model(
            &catalog,
            "http://10.66.66.6:3425/v1",
            "commandcode/deepseek/deepseek-v4.1-flash",
        )
        .expect("multi-segment prefix stripped");
        assert_eq!(multi_prefix.provider, "DeepSeek");
        assert_eq!(multi_prefix.limit_context, Some(128000));

        let grok_override = match_models_dev_model(
            &catalog,
            "http://10.66.66.6:3425/v1",
            "grok/grok-4.5@500k",
        )
        .expect("grok matched with @500k context override");
        assert_eq!(grok_override.provider, "xAI");
        assert_eq!(grok_override.limit_context, Some(500_000));
        assert_eq!(grok_override.limit_output, Some(32768));

        let unknown_with_suffix = match_models_dev_model(
            &catalog,
            "http://10.66.66.6:3425/v1",
            "grok/grok-9.9@1m",
        )
        .expect("synthesized explicit context limit");
        assert_eq!(unknown_with_suffix.limit_context, Some(1_000_000));
    }

    #[test]
    fn ai_wire_message_serializes_plain_text_and_multimodal_images() {
        let plain = AiWireMessage {
            role: "user".to_owned(),
            text: "hello".to_owned(),
            images: Vec::new(),
        };
        assert_eq!(
            plain.to_json(),
            serde_json::json!({ "role": "user", "content": "hello" })
        );

        let multi = AiWireMessage {
            role: "user".to_owned(),
            text: "看这张图".to_owned(),
            images: vec![AiWireImage {
                data_url: "data:image/png;base64,AAAA".to_owned(),
            }],
        };
        assert_eq!(
            multi.to_json(),
            serde_json::json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "看这张图" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
                ]
            })
        );

        let image_only = AiWireMessage {
            role: "user".to_owned(),
            text: String::new(),
            images: vec![AiWireImage {
                data_url: "data:image/png;base64,BBBB".to_owned(),
            }],
        };
        assert_eq!(
            image_only.to_json(),
            serde_json::json!({
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,BBBB" } }
                ]
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_watch_handles_non_ascii_symlinks_without_utf8_panic() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let target_dir = tempfile::tempdir().expect("target dir");
        // "中文链接" is 12 UTF-8 bytes; slicing `len - 7` (= 5) previously panicked mid-codepoint!
        symlink(target_dir.path(), dir.path().join("中文链接")).expect("symlink non-ascii");
        symlink(target_dir.path(), dir.path().join("测试插件.plugin")).expect("symlink plugin");

        let mut state = WorkspaceWatchState::new(dir.path().to_path_buf());
        let changes = state.poll_changes();
        assert!(changes.is_empty());
    }

    #[test]
    fn workspace_watch_detects_empty_directory_creation_and_removal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = WorkspaceWatchState::new(dir.path().to_path_buf());
        assert!(state.poll_changes().is_empty());

        let empty_sub = dir.path().join("codec-extension");
        std::fs::create_dir(&empty_sub).expect("mkdir empty_sub");
        let added = state.poll_changes();
        assert!(
            added.contains(&empty_sub),
            "creating an empty directory must trigger WorkspaceFilesChanged, got {added:?}"
        );
        assert!(state.poll_changes().is_empty());

        std::fs::remove_dir(&empty_sub).expect("rmdir empty_sub");
        let removed = state.poll_changes();
        assert!(
            removed.contains(&empty_sub),
            "removing an empty directory must trigger WorkspaceFilesChanged, got {removed:?}"
        );
    }

    #[test]
    fn rapid_proxy_restarts_are_serialized_without_eaddrinuse() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let ws_dir = tempfile::tempdir().expect("temp ws dir");
        let ws = Workspace::open(ws_dir.path().to_path_buf()).expect("open workspace");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.open_workspace_store(&ws).expect("open store");

        // Reserve a free local port then drop the probe listener.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let fixed_addr = probe.local_addr().expect("probe addr").to_string();
        drop(probe);

        let make_cfg = || ProxyConfig {
            listen_addr: fixed_addr.clone(),
            strict_upstream_tls: false,
            plugin_hook: None,
            rules: Default::default(),
            ..Default::default()
        };

        // Trigger rapid start -> stop -> start -> start on the exact same port while starting.
        bridge.start_proxy(make_cfg()).expect("start 1");
        bridge.stop_proxy();
        bridge.start_proxy(make_cfg()).expect("start 2");
        bridge.start_proxy(make_cfg()).expect("start 3");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut started_addr: Option<SocketAddr> = None;
        let mut errors: Vec<String> = Vec::new();
        while started_addr.is_none() || !bridge.proxy_running {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for serialized proxy start; errors={errors:?}"
            );
            for ev in bridge.drain_events() {
                match ev {
                    BackendEvent::Proxy(ProxyEvent::Started(addr)) => started_addr = Some(addr),
                    BackendEvent::Proxy(ProxyEvent::Error(e)) => errors.push(e),
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            errors.is_empty(),
            "rapid proxy restart must not produce EADDRINUSE errors: {errors:?}"
        );
        assert_eq!(started_addr.unwrap().to_string(), fixed_addr);
        assert!(
            bridge
                .plugin_manager()
                .plugin_internal_token()
                .as_deref()
                .is_some_and(|t| t.len() >= 16),
            "starting proxy must wire CSPRNG plugin_internal_token into PluginManager"
        );
        bridge.stop_proxy();
        assert!(
            bridge.plugin_manager().plugin_internal_token().is_none(),
            "stopping proxy must clear plugin_internal_token from PluginManager"
        );
    }

    #[test]
    fn corrupt_chat_file_reports_corrupt_lines_and_blocks_silent_overwrite() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let ws_dir = tempfile::tempdir().expect("temp ws dir");
        let ws = Workspace::open(ws_dir.path().to_path_buf()).expect("open workspace");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.open_workspace_store(&ws).expect("open store");

        let chat_dir = ws.root.join(".floatsuite/chat");
        std::fs::create_dir_all(&chat_dir).expect("mkdir chat");
        let chat_path = chat_dir.join("broken.chat");
        let original = concat!(
            r#"{"type":"meta","v":1,"id":"c1","title":"broken","created_at":1,"updated_at":1}"#,
            "\n",
            r#"{"type":"message","role":"user","content":"hello"}"#,
            "\n",
            "{this-is-corrupt-json\n",
        );
        std::fs::write(&chat_path, original).expect("write corrupt chat");

        bridge.load_ai_session_messages(7, 42, chat_path.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut loaded_corrupt = None;
        while loaded_corrupt.is_none() {
            assert!(Instant::now() < deadline, "timed out loading corrupt chat");
            for ev in bridge.drain_events() {
                if let BackendEvent::AiSessionMessagesLoaded {
                    corrupt_lines,
                    messages,
                    ..
                } = ev
                {
                    assert_eq!(messages.len(), 1);
                    loaded_corrupt = Some(corrupt_lines);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(loaded_corrupt, Some(1));

        // Attempting to save over the corrupt file must emit an error and leave disk untouched.
        bridge.save_ai_session(
            Some(chat_path.clone()),
            7,
            "broken".to_owned(),
            vec![PersistedAiMessage {
                role: "user".to_owned(),
                content: "replacement".to_owned(),
                reasoning: String::new(),
                thinking_secs: None,
                context_label: None,
                wire_content: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                interrupted: false,
                compacted_count: 0,
                compact_tokens_before: 0,
                compact_tokens_after: 0,
                compact_auto: false,
                created_at: None,
            }],
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_error = false;
        let mut saw_saved = false;
        while !saw_saved {
            assert!(Instant::now() < deadline, "timed out saving corrupt chat");
            for ev in bridge.drain_events() {
                match ev {
                    BackendEvent::Error(msg) if msg.contains("损坏记录") => saw_error = true,
                    BackendEvent::AiSessionSaved { saved_path, .. } => {
                        assert!(saved_path.is_none(), "corrupt file must not be overwritten");
                        saw_saved = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_error, "saving over corrupt .chat must emit warning error");
        assert_eq!(
            std::fs::read_to_string(&chat_path).expect("read back"),
            original,
            "original corrupt .chat file must remain intact on disk"
        );
    }

    #[test]
    fn estimate_json_values_tokens_counts_multimodal_images_without_base64_inflation() {
        let huge_base64 = "A".repeat(750_000);
        let msg = AiWireMessage {
            role: "user".to_owned(),
            text: "请看看这张截图".to_owned(),
            images: vec![AiWireImage {
                data_url: format!("data:image/png;base64,{huge_base64}"),
            }],
        };
        let wire = vec![msg.to_json()];
        let est = estimate_json_values_tokens(&wire);
        assert!(
            (ESTIMATED_WIRE_IMAGE_TOKENS..1_500).contains(&est),
            "single screenshot must estimate ~1K tokens, not base64 bytes/3 (got {est})"
        );
        let summary = build_local_wire_summary(&wire);
        assert!(summary.contains("请看看这张截图"));
        assert!(summary.contains("[附 1 张图片]"));
    }

    #[test]
    fn pi_aligned_max_tokens_and_reasoning_step_down_and_400_detectors() {
        let mut cfg = AiChatConfig {
            base_url: "http://127.0.0.1:8000/v1".to_owned(),
            api_key: String::new(),
            model: "deepseek-v4.1-flash".to_owned(),
            max_tokens: 0,
            temperature: None,
            reasoning_effort: "high".to_owned(),
            max_tool_rounds: 40,
            auto_compact_percent: 80,
            context_limit_tokens: None,
        };
        // Auto mode (0) defaults to 32,768 instead of omitting and hitting a gateway 4096 cap.
        assert_eq!(
            compute_effective_max_tokens(&cfg, 2_000, None),
            DEFAULT_AI_AUTO_MAX_TOKENS
        );
        // Clamps safely to remaining context window when prompt approaches limit.
        cfg.context_limit_tokens = Some(128_000);
        assert_eq!(compute_effective_max_tokens(&cfg, 120_000, None), 6_976);
        // Preserves explicit user/models.dev max_tokens when it fits.
        cfg.max_tokens = 16_384;
        assert_eq!(compute_effective_max_tokens(&cfg, 10_000, None), 16_384);

        assert_eq!(step_down_reasoning_effort("xhigh"), Some("high"));
        assert_eq!(step_down_reasoning_effort("high"), Some("medium"));
        assert_eq!(step_down_reasoning_effort("medium"), Some("low"));
        assert_eq!(step_down_reasoning_effort("low"), Some("minimal"));
        assert_eq!(step_down_reasoning_effort("minimal"), None);

        assert!(looks_like_max_completion_tokens_required_400(
            400,
            "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead."
        ));
        assert!(looks_like_stream_options_unsupported_400(
            400,
            "Unknown field: stream_options.include_usage"
        ));
        assert!(looks_like_reasoning_effort_unsupported_400(
            400,
            "Invalid parameter: reasoning_effort"
        ));
        assert!(looks_like_empty_reasoning_exhaustion(
            "Command Code: an empty reply (the model answered nothing; try again) — cut at its length, the whole output spent on reasoning"
        ));
        assert!(looks_like_transient_retryable_error(Some(429), "rate limit"));
        assert!(looks_like_transient_retryable_error(Some(503), "unavailable"));
    }

    #[test]
    fn pi_aligned_agent_loop_negotiates_max_completion_tokens_recovers_empty_reasoning_and_preserves_reasoning_content() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai");
        let port = listener.local_addr().expect("addr").port();
        let captured_bodies: Arc<Mutex<Vec<serde_json::Value>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cap_ref = Arc::clone(&captured_bodies);

        let srv = std::thread::spawn(move || {
            for step in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && buf.len() >= he + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end
                    .map(|he| &buf[he..(he + content_len).min(buf.len())])
                    .unwrap_or(&[]);
                let parsed: serde_json::Value =
                    serde_json::from_slice(body_bytes).expect("valid request json");
                cap_ref.lock().expect("lock").push(parsed);

                let resp = match step {
                    // 1) Require `max_completion_tokens`
                    0 => concat!(
                        "HTTP/1.1 400 Bad Request\r\n",
                        "Content-Type: application/json\r\n",
                        "Connection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead.\"}}"
                    ),
                    // 2) Simulate gateway empty-reply spent on reasoning -> triggers step-down + retry
                    1 => concat!(
                        "HTTP/1.1 502 Bad Gateway\r\n",
                        "Content-Type: application/json\r\n",
                        "Connection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"Command Code: an empty reply — cut at its length, the whole output spent on reasoning\"}}"
                    ),
                    // 3) Return reasoning + tool call `list_files`
                    2 => concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: text/event-stream\r\n",
                        "Connection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think step 1\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"list_files\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    // 4) Final assistant answer
                    _ => concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: text/event-stream\r\n",
                        "Connection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ALL_GOOD\"},\"finish_reason\":\"stop\"}],\"usage\":{\"total_tokens\":1234}}\n\n",
                        "data: [DONE]\n\n"
                    ),
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let ws_dir = tempfile::tempdir().expect("ws");
        std::fs::write(ws_dir.path().join("demo.txt"), "hi").expect("demo");
        let cfg = AiChatConfig {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "sk-test".to_owned(),
            model: "deepseek-v4.1-flash".to_owned(),
            max_tokens: 0,
            temperature: None,
            reasoning_effort: "high".to_owned(),
            max_tool_rounds: 8,
            auto_compact_percent: 80,
            context_limit_tokens: Some(128_000),
        };
        let ws_ctx = ai_tools::AiWorkspaceContext {
            workspace_root: ws_dir.path().to_path_buf(),
            global_root: None,
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: crate::ai_tools::AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            cancel_flag: None,
            notice_sink: None,
            workbench_dispatcher: None,
        };
        let messages = vec![AiWireMessage {
            role: "user".to_owned(),
            text: "列出文件".to_owned(),
            images: Vec::new(),
        }];
        let (_tx, cancel_rx) = watch::channel(false);
        let (_retry_tx, retry_now_rx) = watch::channel(0u64);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let mut final_content = String::new();
        let mut last_usage = 0u64;
        let out = rt
            .block_on(send_ai_chat_agent_loop_async(
                &cfg,
                &messages,
                Some(ws_ctx),
                None,
                None,
                cancel_rx,
                retry_now_rx,
                |c, _, _| final_content.push_str(&c),
                |u| last_usage = u.total_tokens,
                |_, _, _, _, _, _, _| {},
                |_| {},
                |_| {},
                |_, _, _| {},
            ))
            .expect("agent loop must recover and succeed");
        let _ = srv.join();

        assert_eq!(final_content.trim(), "ALL_GOOD");
        assert_eq!(last_usage, 1234);
        assert_eq!(out.rounds_used, 2);

        let bodies = captured_bodies.lock().expect("lock");
        assert_eq!(bodies.len(), 4);
        // Attempt 0: sent default auto max_tokens (32768), stream_options.include_usage, high effort
        assert_eq!(bodies[0]["max_tokens"], 32_768);
        assert_eq!(bodies[0]["stream_options"]["include_usage"], true);
        assert_eq!(bodies[0]["reasoning_effort"], "high");
        // Attempt 1: switched to max_completion_tokens after 400
        assert!(bodies[1].get("max_tokens").is_none());
        assert_eq!(bodies[1]["max_completion_tokens"], 32_768);
        // Attempt 2: after "spent on reasoning", stepped reasoning_effort down to "medium" & boosted budget!
        assert_eq!(bodies[2]["reasoning_effort"], "medium");
        assert_eq!(bodies[2]["max_completion_tokens"], 65_536);
        // Round 2 (Attempt 3): preserved `reasoning_content: "think step 1"` on intermediate assistant tool-call turn!
        let msgs = bodies[3]["messages"].as_array().expect("messages array");
        let assistant_tool_msg = msgs
            .iter()
            .find(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
            .expect("assistant tool call message");
        assert_eq!(assistant_tool_msg["reasoning_content"], "think step 1");
    }

    #[test]
    fn pi_agent_loop_runs_parallel_reads_guards_truncated_tool_calls_and_recovers_context_overflow() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 1) Token-budget compaction keeps recent messages verbatim and never splits tool pairs.
        let mut sample_wire = vec![serde_json::json!({"role": "system", "content": "sys"})];
        for i in 0..8 {
            sample_wire.push(serde_json::json!({"role": "user", "content": format!("u{i}: {}", "x".repeat(3000))}));
            sample_wire.push(serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{"id": format!("c{i}"), "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
            }));
            sample_wire.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": format!("c{i}"),
                "content": format!("t{i}: {}", "y".repeat(3000))
            }));
        }
        let cut = compute_pi_compaction_cut_index(&sample_wire, 6_000, false).expect("cut index");
        assert!(cut > 2 && cut < sample_wire.len());
        assert_ne!(
            sample_wire[cut]["role"], "tool",
            "compaction cut must never orphan a role:tool message"
        );

        // 2) Live agent loop:
        //    - Step 0: returns 3 parallel read_file tool calls -> all 3 execute & return in exact order
        //    - Step 1: returns write_file with finish_reason="length" -> MUST NOT write file; feeds synthetic error back
        //    - Step 2: returns HTTP 400 context_length_exceeded -> triggers overflow compaction & retry
        //    - Step 3: compaction summary call -> returns short summary
        //    - Step 4: retried main call -> returns final answer "RECOVERED"
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock loop");
        let port = listener.local_addr().expect("addr").port();
        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_ref = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            for step in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && buf.len() >= he + content_len
                    {
                        break;
                    }
                }
                let body_bytes = header_end
                    .map(|he| &buf[he..(he + content_len).min(buf.len())])
                    .unwrap_or(&[]);
                let parsed: serde_json::Value =
                    serde_json::from_slice(body_bytes).expect("valid json");
                cap_ref.lock().expect("lock").push(parsed);

                let resp = match step {
                    0 => concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"r1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}},",
                        "{\"index\":1,\"id\":\"r2\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}},",
                        "{\"index\":2,\"id\":\"r3\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"c.txt\\\"}\"}}",
                        "]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    1 => concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[",
                        "{\"index\":0,\"id\":\"w1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"should_not_exist.txt\\\",\\\"content\\\":\\\"partial\\\"}\"}}",
                        "]},\"finish_reason\":\"length\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    2 => concat!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"This model's maximum context length is 128000 tokens (context_length_exceeded)\"}}"
                    ),
                    3 => concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"精简摘要\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                    _ => concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"RECOVERED\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let ws_dir = tempfile::tempdir().expect("ws");
        std::fs::write(ws_dir.path().join("a.txt"), "ALPHA").expect("a");
        std::fs::write(ws_dir.path().join("b.txt"), "BETA").expect("b");
        std::fs::write(ws_dir.path().join("c.txt"), "GAMMA").expect("c");

        let cfg = AiChatConfig {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: String::new(),
            model: "test-model".to_owned(),
            max_tokens: 0,
            temperature: None,
            reasoning_effort: String::new(),
            max_tool_rounds: 0,
            auto_compact_percent: 80,
            context_limit_tokens: Some(128_000),
        };
        let ws_ctx = ai_tools::AiWorkspaceContext {
            workspace_root: ws_dir.path().to_path_buf(),
            global_root: None,
            active_tab_summary: String::new(),
            plugin_manager: None,
            plugin_render_errors: HashMap::new(),
            global_write_approver: None,
            allow_workspace_writes: true,
            permission_mode: crate::ai_tools::AiPermissionMode::WorkspaceWrite,
            live_permission_mode: None,
            cancel_flag: None,
            notice_sink: None,
            workbench_dispatcher: None,
        };
        let messages = vec![
            AiWireMessage {
                role: "system".to_owned(),
                text: "sys".to_owned(),
                images: Vec::new(),
            },
            AiWireMessage {
                role: "user".to_owned(),
                text: "先读文件".to_owned(),
                images: Vec::new(),
            },
            AiWireMessage {
                role: "assistant".to_owned(),
                text: "好的".to_owned(),
                images: Vec::new(),
            },
            AiWireMessage {
                role: "user".to_owned(),
                text: "请读取 a/b/c".to_owned(),
                images: Vec::new(),
            },
        ];
        let (_tx, cancel_rx) = watch::channel(false);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let mut final_text = String::new();
        let mut compact_events = 0usize;
        let (_retry_tx, retry_now_rx) = watch::channel(0u64);
        let out = rt
            .block_on(send_ai_chat_agent_loop_async(
                &cfg,
                &messages,
                Some(ws_ctx),
                None,
                None,
                cancel_rx,
                retry_now_rx,
                |c, _, _| final_text.push_str(&c),
                |_| {},
                |_, _, _, _, _, _, _| {},
                |_| {},
                |_| compact_events += 1,
                |_, _, _| {},
            ))
            .expect("loop must recover from truncated tool call and context overflow");
        let _ = srv.join();

        assert_eq!(final_text.trim(), "RECOVERED");
        assert_eq!(out.rounds_used, 3);
        assert!(compact_events >= 1, "context overflow must trigger in-loop compaction");
        assert!(
            !ws_dir.path().join("should_not_exist.txt").exists(),
            "truncated write_file (finish_reason=length) MUST NOT execute on disk"
        );

        let reqs = captured.lock().expect("lock");
        // Request 1 must contain all 3 parallel read_file tool results in exact order (r1, r2, r3).
        let r1_tools: Vec<&serde_json::Value> = reqs[1]["messages"]
            .as_array()
            .expect("msgs")
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(r1_tools.len(), 3);
        assert_eq!(r1_tools[0]["tool_call_id"], "r1");
        assert!(r1_tools[0]["content"].as_str().unwrap().contains("ALPHA"));
        assert_eq!(r1_tools[1]["tool_call_id"], "r2");
        assert!(r1_tools[1]["content"].as_str().unwrap().contains("BETA"));
        assert_eq!(r1_tools[2]["tool_call_id"], "r3");
        assert!(r1_tools[2]["content"].as_str().unwrap().contains("GAMMA"));

        // Request 2 must carry the synthetic truncation error for `w1`
        let w1_tool = reqs[2]["messages"]
            .as_array()
            .expect("msgs")
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == "w1")
            .expect("synthetic w1 error");
        assert!(
            w1_tool["content"]
                .as_str()
                .unwrap()
                .contains("NOT executed")
        );
    }

    #[test]
    fn extract_usage_report_parses_openai_deepseek_and_anthropic_prompt_cache_fields() {
        // 1) OpenAI / OpenRouter / Gemini compat (`prompt_tokens_details.cached_tokens`)
        let openai = serde_json::json!({
            "usage": {
                "prompt_tokens": 50_000,
                "completion_tokens": 420,
                "total_tokens": 50_420,
                "prompt_tokens_details": { "cached_tokens": 42_100 }
            }
        });
        let r1 = extract_usage_report(&openai).expect("openai usage");
        assert_eq!(r1.total_tokens, 50_420);
        assert_eq!(r1.prompt_tokens, Some(50_000));
        assert_eq!(r1.completion_tokens, Some(420));
        assert_eq!(r1.cached_prompt_tokens, Some(42_100));

        // 2) DeepSeek native (`prompt_cache_hit_tokens` + `prompt_cache_miss_tokens`)
        let deepseek = serde_json::json!({
            "usage": {
                "prompt_tokens": 47_000,
                "completion_tokens": 310,
                "total_tokens": 47_310,
                "prompt_cache_hit_tokens": 39_600,
                "prompt_cache_miss_tokens": 7_400
            }
        });
        let r2 = extract_usage_report(&deepseek).expect("deepseek usage");
        assert_eq!(r2.prompt_tokens, Some(47_000));
        assert_eq!(r2.cached_prompt_tokens, Some(39_600));
        assert_eq!(r2.completion_tokens, Some(310));

        // 3) Anthropic (`input_tokens` excludes `cache_read_input_tokens` + `cache_creation_input_tokens`)
        let anthropic = serde_json::json!({
            "usage": {
                "input_tokens": 2_000,
                "cache_read_input_tokens": 16_000,
                "cache_creation_input_tokens": 2_000,
                "output_tokens": 250
            }
        });
        let r3 = extract_usage_report(&anthropic).expect("anthropic usage");
        assert_eq!(r3.prompt_tokens, Some(20_000));
        assert_eq!(r3.cached_prompt_tokens, Some(16_000));
        assert_eq!(r3.cache_write_tokens, Some(2_000));
        assert_eq!(r3.completion_tokens, Some(250));
        assert_eq!(r3.total_tokens, 20_250);
    }

    #[test]
    fn send_ai_chat_round_emits_usage_once_on_per_chunk_sse_usage() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai");
        let port = listener.local_addr().expect("addr").port();
        let srv = std::thread::spawn(move || {
            for round in 0..2usize {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = if round == 0 {
                    // Cumulative usage emitted on EVERY SSE chunk (Gemini / vLLM style).
                    concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":10,\"total_tokens\":1010,\"prompt_tokens_details\":{\"cached_tokens\":800}}}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":25,\"total_tokens\":1025,\"prompt_tokens_details\":{\"cached_tokens\":800}}}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":42,\"total_tokens\":1042,\"prompt_tokens_details\":{\"cached_tokens\":800}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    // Split usage chunks (prompt/cache in first chunk, completion in last chunk).
                    concat!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Part 1\"}}],\"usage\":{\"prompt_tokens\":2000,\"prompt_tokens_details\":{\"cached_tokens\":1500}}}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\" Part 2\"},\"finish_reason\":\"stop\"}],\"usage\":{\"completion_tokens\":60}}\n\n",
                        "data: [DONE]\n\n"
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let cfg = AiChatConfig {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: String::new(),
            model: "test-model".to_owned(),
            max_tokens: 0,
            temperature: None,
            reasoning_effort: String::new(),
            max_tool_rounds: 0,
            auto_compact_percent: 80,
            context_limit_tokens: Some(128_000),
        };
        let msgs = vec![serde_json::json!({"role": "user", "content": "hi"})];
        let opts = AiRoundPayloadOpts::for_agent_loop(false);
        let (_tx, cancel_rx) = watch::channel(false);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");

        // Round 0: 3 cumulative usage chunks -> emitted ONCE with final totals.
        let mut usages_0 = Vec::new();
        let mut delta_0 = |_: String, _: String, _: f32| {};
        let mut on_usage_0 = |u: AiUsageReport| usages_0.push(u);
        let out_0 = rt
            .block_on(send_ai_chat_round_async(
                &cfg,
                &msgs,
                &opts,
                &[],
                0,
                None,
                cancel_rx.clone(),
                &mut delta_0,
                &mut on_usage_0,
            ))
            .expect("round 0 ok");
        assert_eq!(out_0.content, "Hello world!");
        assert_eq!(usages_0.len(), 1, "on_usage must fire exactly once per round");
        assert_eq!(usages_0[0].prompt_tokens, Some(1000));
        assert_eq!(usages_0[0].cached_prompt_tokens, Some(800));
        assert_eq!(usages_0[0].completion_tokens, Some(42));
        assert_eq!(usages_0[0].total_tokens, 1042);

        // Round 1: split usage chunks -> merged and emitted ONCE.
        let mut usages_1 = Vec::new();
        let mut delta_1 = |_: String, _: String, _: f32| {};
        let mut on_usage_1 = |u: AiUsageReport| usages_1.push(u);
        let out_1 = rt
            .block_on(send_ai_chat_round_async(
                &cfg,
                &msgs,
                &opts,
                &[],
                0,
                None,
                cancel_rx,
                &mut delta_1,
                &mut on_usage_1,
            ))
            .expect("round 1 ok");
        assert_eq!(out_1.content, "Part 1 Part 2");
        assert_eq!(usages_1.len(), 1, "split SSE usage must merge into one emit");
        assert_eq!(usages_1[0].prompt_tokens, Some(2000));
        assert_eq!(usages_1[0].cached_prompt_tokens, Some(1500));
        assert_eq!(usages_1[0].completion_tokens, Some(60));
        assert_eq!(usages_1[0].total_tokens, 2060);

        let _ = srv.join();
    }

    #[test]
    fn close_workspace_stops_running_browser_tunnel() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let ws_dir = tempfile::tempdir().expect("temp ws dir");
        let ws = Workspace::open(ws_dir.path().to_path_buf()).expect("open ws");

        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.open_workspace_store(&ws).expect("open store");
        let tunnel_gen = bridge
            .start_browser_tunnel("127.0.0.1:0".to_owned())
            .expect("start browser tunnel");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut bound_addr = None;
        while bound_addr.is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for tunnel start");
            for ev in bridge.drain_events() {
                if let BackendEvent::BrowserTunnelStarted {
                    tunnel_gen: g,
                    listen_addr,
                } = ev
                    && g == tunnel_gen
                {
                    bound_addr = Some(listen_addr);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let addr = bound_addr.expect("bound tunnel addr");
        assert!(
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok(),
            "tunnel listener must accept connections while running"
        );

        bridge.close_workspace();
        assert_ne!(
            bridge.browser_tunnel_gen(),
            tunnel_gen,
            "close_workspace must stop browser tunnel and bump tunnel_gen"
        );

        let stop_deadline = Instant::now() + Duration::from_secs(3);
        let mut stopped = false;
        while Instant::now() < stop_deadline {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err() {
                stopped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            stopped,
            "Browser Tunnel listener on {addr} must be closed by BackendBridge::close_workspace()"
        );
    }

    #[test]
    fn format_cdp_http_detail_truncates_past_8192_chars() {
        let spec = CdpHttpFetchSpec {
            method: "GET".to_owned(),
            url: "https://example.com/api".to_owned(),
            headers: Vec::new(),
            body: None,
            body_base64: None,
            transport: CdpHttpTransport::Fetch,
        };
        let exact_body = "中".repeat(8192);
        let res_exact = CdpHttpFetchResult {
            ok: true,
            status: 200,
            status_text: "OK".to_owned(),
            url: spec.url.clone(),
            headers: Vec::new(),
            body: exact_body,
            body_base64: None,
            skipped_headers: Vec::new(),
            console_logs: Vec::new(),
            elapsed_ms: 5,
            error: None,
        };
        let detail_exact = format_cdp_http_detail(&spec, "Tab", Some(&res_exact), None);
        assert!(
            !detail_exact.contains("响应体超过 8 KB"),
            "exactly 8192 chars must not show truncation notice"
        );

        let over_body = "中".repeat(8193);
        let res_over = CdpHttpFetchResult {
            body: over_body,
            ..res_exact
        };
        let detail_over = format_cdp_http_detail(&spec, "Tab", Some(&res_over), None);
        assert!(
            detail_over.contains("响应体超过 8 KB"),
            "8193 chars must show truncation notice"
        );
    }

    fn sha1_digest_for_test(input: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xEFCD_AB89,
            0x98BA_DCFE,
            0x1032_5476,
            0xC3D2_E1F0,
        ];
        let mut msg = input.to_vec();
        let bit_len = (msg.len() as u64) * 8;
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                    _ => (b ^ c ^ d, 0xCA62_C1D6),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn ws_read_client_text_frame(stream: &mut std::net::TcpStream) -> Option<String> {
        use std::io::Read as _;
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).ok()?;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7F) as usize;
        let payload_len = if len7 < 126 {
            len7
        } else if len7 == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).ok()?;
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).ok()?;
            u64::from_be_bytes(ext) as usize
        };
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).ok()?;
        }
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).ok()?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        String::from_utf8(payload).ok()
    }

    fn ws_write_server_text_frame(stream: &mut std::net::TcpStream, text: &str) {
        use std::io::Write as _;
        let bytes = text.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 10);
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else if bytes.len() <= 65_535 {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        let _ = stream.write_all(&frame);
        let _ = stream.flush();
    }

    #[test]
    fn app_browser_relay_updates_cache_throttles_unmatched_and_retries_dead_ws() {
        use base64::Engine as _;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cdp");
        let port = listener.local_addr().expect("addr").port();
        let list_hits = Arc::new(AtomicUsize::new(0));
        let ws_hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let list_hits_srv = Arc::clone(&list_hits);
        let ws_hits_srv = Arc::clone(&ws_hits);
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).is_err() {
                            continue;
                        }
                        let path = req_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_owned();
                        let mut ws_key = String::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("sec-websocket-key")
                            {
                                ws_key = v.trim().to_owned();
                            }
                        }
                        let mut stream = reader.into_inner();
                        if path == "/json/list" {
                            list_hits_srv.fetch_add(1, Ordering::Relaxed);
                            let body = format!(
                                r#"[{{"id":"T2","type":"page","title":"Live C","url":"https://c.example/","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/T2"}}]"#
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else if path == "/devtools/page/T1" {
                            ws_hits_srv.lock().expect("ws_hits").push(path);
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                            let _ = stream.flush();
                        } else if path == "/devtools/page/T2" {
                            ws_hits_srv.lock().expect("ws_hits").push(path);
                            let digest = sha1_digest_for_test(
                                format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
                            );
                            let accept = base64::engine::general_purpose::STANDARD.encode(digest);
                            let hs = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            let _ = stream.write_all(hs.as_bytes());
                            let _ = stream.flush();
                            while let Some(msg) = ws_read_client_text_frame(&mut stream) {
                                let Ok(doc) = serde_json::from_str::<serde_json::Value>(&msg)
                                else {
                                    break;
                                };
                                let id = doc.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                                let method = doc
                                    .get("method")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if method == "Runtime.evaluate" {
                                    let reply = serde_json::json!({
                                        "id": id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "status": 200,
                                                    "statusText": "OK",
                                                    "url": "https://b.example/api",
                                                    "headers": [["content-type", "text/plain"]],
                                                    "body": "relay-ok"
                                                }
                                            }
                                        }
                                    });
                                    ws_write_server_text_frame(&mut stream, &reply.to_string());
                                    break;
                                } else {
                                    let reply = serde_json::json!({"id": id, "result": {}});
                                    ws_write_server_text_frame(&mut stream, &reply.to_string());
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let cdp_http_url = format!("http://127.0.0.1:{port}");
        let stale_t1 = CdpTarget {
            id: "T1".to_owned(),
            target_type: "page".to_owned(),
            title: "Stale A".to_owned(),
            url: "https://a.example/".to_owned(),
            ws_debugger_url: format!("ws://127.0.0.1:{port}/devtools/page/T1"),
        };
        let active_cdp = Arc::new(RwLock::new(ActiveCdpSession {
            cdp_http_url: Some(cdp_http_url.clone()),
            selected_target_id: Some("T1".to_owned()),
            selected_target_ws_url: Some(stale_t1.ws_debugger_url.clone()),
            selected_target_title: "Stale A".to_owned(),
            engine_label: "Mock".to_owned(),
            targets: vec![stale_t1.clone()],
            pre_request_enabled: false,
            pre_request_js: String::new(),
        }));
        let relay = AppBrowserRelay {
            active_cdp: Arc::clone(&active_cdp),
            tunnel_cfg: Arc::new(RwLock::new(BrowserTunnelRuntimeConfig::default())),
            log_sink: Arc::new(|_| {}),
            last_targets_refresh: Arc::new(Mutex::new(None)),
        };

        let make_req = |host: &str| BrowserRelayRequest {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: host.to_owned(),
                port: 443,
            },
            method: "GET".to_owned(),
            origin_target: "/api".to_owned(),
            raw_head: format!("GET /api HTTP/1.1\r\nHost: {host}").into_bytes(),
            body: Vec::new(),
            transport_override: None,
            via_dedicated_tunnel: true,
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");

        // 1) Unmatched origin (`b.example`) while cache has dead `T1`:
        //    must refresh `/json/list`, unconditionally pick live `T2` over stale `T1`,
        //    write `[T2]` back into `active_cdp.targets`, and succeed!
        let r1 = rt
            .block_on(relay.relay(make_req("b.example")))
            .expect("unmatched origin must prefer live T2 over stale T1");
        assert_eq!(r1.status, 200);
        assert_eq!(r1.body, b"relay-ok");
        assert_eq!(list_hits.load(Ordering::Relaxed), 1);
        {
            let guard = active_cdp.read().expect("read active_cdp");
            assert_eq!(guard.targets.len(), 1);
            assert_eq!(guard.targets[0].id, "T2");
        }

        // 2) Second unmatched origin (`d.example`) immediately after:
        //    must hit the 2s throttle and skip `/json/list`!
        let r2 = rt
            .block_on(relay.relay(make_req("d.example")))
            .expect("second unmatched origin uses cached T2");
        assert_eq!(r2.status, 200);
        assert_eq!(
            list_hits.load(Ordering::Relaxed),
            1,
            "unmatched-origin live refresh must be throttled within 2s TTL"
        );

        // 3) Stale cached origin match (`a.example` -> dead `T1` WS 404):
        //    initial attempt tries cached `T1`, fails WS handshake, refreshes `/json/list`,
        //    updates `active_cdp.targets` to `[T2]`, and retries once on `T2`!
        {
            let mut guard = active_cdp.write().expect("write active_cdp");
            guard.targets = vec![stale_t1];
            guard.selected_target_id = Some("T1".to_owned());
        }
        let r3 = rt
            .block_on(relay.relay(make_req("a.example")))
            .expect("dead cached WS URL must refresh targets once and retry on live T2");
        assert_eq!(r3.status, 200);
        assert_eq!(r3.body, b"relay-ok");
        assert_eq!(list_hits.load(Ordering::Relaxed), 2);
        {
            let guard = active_cdp.read().expect("read active_cdp");
            assert_eq!(guard.targets.len(), 1);
            assert_eq!(guard.targets[0].id, "T2");
        }
        let hits = ws_hits.lock().expect("ws_hits").clone();
        assert!(
            hits.iter().any(|p| p == "/devtools/page/T1"),
            "retry scenario must have attempted cached T1 first"
        );
        assert_eq!(
            hits.iter().filter(|p| p.as_str() == "/devtools/page/T2").count(),
            3
        );

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[test]
    fn start_fuzz_via_browser_console_coalesces_batches() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        let payloads: Vec<String> = (0..12).map(|i| format!("p{i}")).collect();
        let set = PayloadSetConfig {
            kind: floatsuite_core::fuzzer::PayloadSourceKind::List,
            list_text: payloads.join("\n"),
            ..PayloadSetConfig::default()
        };
        let cfg = FuzzRunConfig {
            target: TargetEndpoint {
                scheme: "http".to_owned(),
                host: "127.0.0.1".to_owned(),
                port: 80,
            },
            concurrency: 8,
            delay_ms: 0,
            timeout_ms: 1000,
            auto_content_length: true,
            grep_pattern: String::new(),
            grep_regex: false,
            strict_tls: false,
            upstream_rules: None,
            max_capture_bytes: floatsuite_core::fuzzer::DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
        };
        let run_id = bridge.start_fuzz_via_browser_console(
            77,
            "fuzz.http".to_owned(),
            FuzzerSendMode::BrowserFetch,
            "http://127.0.0.1:1".to_owned(),
            "not-a-valid-ws-url".to_owned(),
            "Test Tab".to_owned(),
            None,
            "GET /item?id=§1§ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_owned(),
            AttackMode::Sniper,
            vec![set],
            None,
            cfg,
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut total_items = 0usize;
        let mut non_empty_batches = 0usize;
        let mut finished = false;
        while !finished {
            assert!(Instant::now() < deadline, "timed out waiting for browser fuzz");
            for ev in bridge.drain_events() {
                if let BackendEvent::FuzzBatch {
                    rep_id: 77,
                    run_id: rid,
                    items,
                    total,
                    completed,
                    finished: done,
                    ..
                } = ev
                    && rid == run_id
                {
                    if !items.is_empty() {
                        non_empty_batches += 1;
                        total_items += items.len();
                    }
                    if done {
                        assert_eq!(total, 12);
                        assert_eq!(completed, 12);
                        finished = true;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(total_items, 12, "all 12 fuzz results must be delivered");
        assert!(
            non_empty_batches < 12,
            "browser console fuzzer must coalesce batches instead of emitting 12 single-item events (got {non_empty_batches})"
        );
    }

    #[test]
    fn scoped_file_tree_scan_avoids_workspace_open_and_respects_scope_flags() {
        let global_dir = tempfile::tempdir().expect("global tempdir");
        let ws_dir = tempfile::tempdir().expect("ws tempdir");
        let mut bridge = BackendBridge::new_with_global_dir(
            global_dir.path().to_path_buf(),
            global_dir.path().to_path_buf(),
        );

        // 1) GLOBAL_ONLY scans only global_tree and never touches workspace (nor runs Workspace::open).
        bridge.scan_file_trees_async_scoped(
            global_dir.path().to_path_buf(),
            Some(ws_dir.path().to_path_buf()),
            FileTreeScanScope::GLOBAL_ONLY,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_global_only = false;
        while !got_global_only {
            assert!(Instant::now() < deadline, "timed out waiting for GLOBAL_ONLY scan");
            for ev in bridge.drain_events() {
                if let BackendEvent::FileTreeScanned {
                    global_tree,
                    floatsuite_tree,
                    file_tree,
                    stream_proxy_template,
                    ..
                } = ev
                {
                    assert!(global_tree.is_some());
                    assert!(floatsuite_tree.is_none());
                    assert!(file_tree.is_none());
                    assert!(stream_proxy_template.is_none());
                    got_global_only = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !ws_dir.path().join(".floatsuite").exists(),
            "scoped scan must never call Workspace::open or auto-create .floatsuite/"
        );

        // 2) FLOATSUITE_ONLY scans only floatsuite_tree without scanning workspace project root.
        bridge.scan_file_trees_async_scoped(
            global_dir.path().to_path_buf(),
            Some(ws_dir.path().to_path_buf()),
            FileTreeScanScope::FLOATSUITE_ONLY,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_fs_only = false;
        while !got_fs_only {
            assert!(Instant::now() < deadline, "timed out waiting for FLOATSUITE_ONLY scan");
            for ev in bridge.drain_events() {
                if let BackendEvent::FileTreeScanned {
                    global_tree,
                    floatsuite_tree,
                    file_tree,
                    ..
                } = ev
                {
                    assert!(global_tree.is_none());
                    assert!(floatsuite_tree.is_some());
                    assert!(file_tree.is_none());
                    got_fs_only = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !ws_dir.path().join(".floatsuite").exists(),
            "FLOATSUITE_ONLY scan must not call Workspace::open"
        );
    }

    #[test]
    fn site_scope_cache_reloads_on_mtime_or_len_change() {
        let dir = tempfile::tempdir().expect("site tempdir");
        let cache: Mutex<Option<SiteScopeCacheEntry>> = Mutex::new(None);
        let s1 = load_site_scope_cached(&cache, dir.path());
        assert_eq!(s1.mode, floatsuite_core::site::SiteCaptureMode::All);

        // Write a scope.toml restricting mode to `manual`.
        std::fs::write(
            dir.path().join(floatsuite_core::site::SITE_SCOPE_FILENAME),
            "mode = \"manual\"\n",
        )
        .expect("write scope.toml");
        let s2 = load_site_scope_cached(&cache, dir.path());
        assert_eq!(s2.mode, floatsuite_core::site::SiteCaptureMode::Manual);

        // Update scope.toml to `in_scope` with different length -> invalidates cache immediately.
        std::fs::write(
            dir.path().join(floatsuite_core::site::SITE_SCOPE_FILENAME),
            "mode = \"in_scope\"\ninclude = [\"api.example.com\"]\n",
        )
        .expect("update scope.toml");
        let s3 = load_site_scope_cached(&cache, dir.path());
        assert_eq!(s3.mode, floatsuite_core::site::SiteCaptureMode::InScope);
        assert!(s3.should_auto_capture("api.example.com", 443, "/v1/users"));
        assert!(!s3.should_auto_capture("other.example.com", 443, "/v1/users"));
    }

    #[test]
    fn wake_callback_coalesces_bursts_and_resets_on_drain() {
        struct WakerGrabber(Option<Waker>);
        impl cpui::App for WakerGrabber {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                self.0 = Some(ui.waker());
            }
        }
        let h = cpui_test::Harness::new(WakerGrabber(None));
        let waker = h.app.0.clone().expect("grabbed waker");

        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        bridge.set_waker(waker);

        // `wake_callback()` must share a single Arc without per-call heap allocations.
        let cb1 = bridge.wake_callback();
        let cb2 = bridge.wake_callback();
        assert!(Arc::ptr_eq(&cb1, &cb2));

        // Reset baseline counter after any startup events.
        let _ = bridge.drain_events();
        let base = bridge.wake_dispatch_count.load(Ordering::Relaxed);

        // 500 rapid wake calls before a UI drain must coalesce into exactly 1 OS wakeup.
        for _ in 0..500 {
            cb1();
        }
        assert_eq!(
            bridge.wake_dispatch_count.load(Ordering::Relaxed) - base,
            1,
            "burst wakes must coalesce into a single wakeup until drain_events()"
        );

        // After drain_events() clears `wake_pending`, the next burst triggers exactly 1 more wake.
        let _ = bridge.drain_events();
        for _ in 0..500 {
            cb2();
        }
        assert_eq!(
            bridge.wake_dispatch_count.load(Ordering::Relaxed) - base,
            2,
            "drain_events() must re-arm coalesced wakeup"
        );
    }

    #[test]
    fn drain_events_coalesces_ai_deltas_sse_chunks_plugin_state_fuzz_and_terminal_output() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let mut bridge = BackendBridge::new(cfg_dir.path().to_path_buf());

        for i in 0..40 {
            bridge.inject_event_for_test(BackendEvent::AiChatDelta {
                request_id: 9,
                content: format!("c{i}-"),
                reasoning: if i % 2 == 0 { "r".to_owned() } else { String::new() },
                tool_est_tokens: 0.5,
            });
        }
        for _ in 0..25 {
            bridge.inject_event_for_test(BackendEvent::TerminalOutput);
        }
        for i in 1..=15u64 {
            bridge.inject_event_for_test(BackendEvent::PluginStateChanged {
                workspace_gen: 1,
                plugin_id: "demo".to_owned(),
                revision: i,
            });
        }
        for i in 0..10u64 {
            bridge.inject_event_for_test(BackendEvent::RepeaterStreamChunk {
                tab_id: 3,
                send_id: 4,
                chunk: vec![b'a' + (i as u8)],
                events: vec![floatsuite_core::sse::SseEvent {
                    seq: (i + 1) as usize,
                    elapsed_ms: i * 10,
                    event_type: "message".to_owned(),
                    id: None,
                    retry_ms: None,
                    data: format!("d{i}"),
                    raw_frame: format!("data: d{i}\n\n"),
                }],
                elapsed_ms: i * 10,
            });
        }
        for i in 0..4 {
            bridge.inject_event_for_test(BackendEvent::FuzzBatch {
                rep_id: 7,
                run_id: 8,
                items: Vec::new(),
                total: 4,
                completed: i + 1,
                finished: i == 3,
                error: None,
            });
        }

        let drained = bridge.drain_events();
        assert_eq!(
            drained.len(),
            5,
            "all 5 consecutive bursts must coalesce to 1 event each, got {}",
            drained.len()
        );
        match &drained[0] {
            BackendEvent::AiChatDelta {
                request_id: 9,
                content,
                reasoning,
                tool_est_tokens,
            } => {
                assert!(content.starts_with("c0-c1-"));
                assert!(content.ends_with("c39-"));
                assert_eq!(reasoning.len(), 20);
                assert!((*tool_est_tokens - 20.0).abs() < 0.01);
            }
            other => panic!("expected coalesced AiChatDelta, got {other:?}"),
        }
        assert!(matches!(drained[1], BackendEvent::TerminalOutput));
        assert!(matches!(
            &drained[2],
            BackendEvent::PluginStateChanged {
                workspace_gen: 1,
                plugin_id,
                revision: 15,
            } if plugin_id == "demo"
        ));
        match &drained[3] {
            BackendEvent::RepeaterStreamChunk {
                tab_id: 3,
                send_id: 4,
                chunk,
                events,
                elapsed_ms: 90,
            } => {
                assert_eq!(chunk, b"abcdefghij");
                assert_eq!(events.len(), 10);
            }
            other => panic!("expected coalesced RepeaterStreamChunk, got {other:?}"),
        }
        assert!(matches!(
            &drained[4],
            BackendEvent::FuzzBatch {
                rep_id: 7,
                run_id: 8,
                total: 4,
                completed: 4,
                finished: true,
                ..
            }
        ));
    }

    #[test]
    fn schedule_wake_after_coalesces_overlapping_deadlines() {
        let cfg_dir = tempfile::tempdir().expect("temp config dir");
        let bridge = BackendBridge::new(cfg_dir.path().to_path_buf());
        for _ in 0..25 {
            bridge.schedule_wake_after(Duration::from_millis(250));
        }
        let scheduled = bridge
            .scheduled_wakes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert!(
            scheduled <= 2,
            "overlapping schedule_wake_after calls should coalesce (got {scheduled} timers)"
        );
    }

    #[test]
    fn byte_level_token_estimators_match_char_iteration() {
        let samples = [
            "",
            "hello world 12345",
            "你好世界，FloatSuite 抓包调试工具！",
            "mixed ASCII + 中文 + emoji 🚀🔥✨ + JSON {\"k\": \"值\"}",
        ];
        for s in samples {
            let mut ascii = 0u64;
            let mut non_ascii = 0u64;
            for ch in s.chars() {
                if ch.is_ascii() {
                    ascii += 1;
                } else {
                    non_ascii += 1;
                }
            }
            let expected_wire = if s.is_empty() {
                0
            } else {
                (ascii.div_ceil(4) + (non_ascii * 2).div_ceil(3)).max(1)
            };
            let expected_frac = ((ascii as f64) * 0.25 + (non_ascii as f64) * 0.67) as f32;
            assert_eq!(estimate_wire_text_tokens(s), expected_wire);
            assert!((estimate_fractional_tokens_str(s) - expected_frac).abs() < 1e-5);
        }
    }
}
