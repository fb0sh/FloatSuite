//! Isolated sandbox verifier for FloatSuite `.plugin` / `.js` files.
//!
//! Compiles and dry-runs a plugin inside an ephemeral QuickJS `WorkerVm` backed by an isolated
//! temporary `.floatsuite/data/` directory so the AI assistant can verify syntax, `manifest`,
//! `render(ctx)` JSON schema (both empty and populated states), `onRequest`, `onResponse`,
//! `onEvent`, and `onTask` without touching the live workspace data directory or proxy state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::host_api::{
    DryRunAiMock, DryRunAiToolCall, DryRunBrowserMock, DryRunDialogMock, DryRunExecMock,
    DryRunHttpMock, DryRunWsMock, MemoryClipboardProvider, PluginHostMode, PluginStateStore,
};
use crate::quickjs::{WorkerVm, inspect_esm_plugin};
use crate::runtime::{LogSink, PluginError};
use crate::scope::ScopeMatcher;
use crate::tasks::PluginTaskManager;
use crate::types::{
    ActionContext, ActionRequestData, ActionResponseData, ActionTarget, HeaderEdit, PluginInfo,
    PluginLogEntry, PluginLogLevel, PluginOrigin, PluginStatus, PluginTaskStatus, PluginUiContext,
    PluginUiNode, PluginUiPage, PluginUiPageMeta, RequestHookInput, RequestHookMeta, RequestPatch,
    ResponseHookInput, ResponseHookMeta,
};

/// Optional synthetic HTTP request used to dry-run `onRequest(req)` (and as request context for
/// `onResponse(req, res)`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckHttpRequest {
    #[serde(default)]
    pub scheme: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Optional synthetic HTTP response used to dry-run `onResponse(req, res)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckHttpResponse {
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Optional synthetic UI event used to dry-run `onEvent(eventId, payload, ctx)` + re-render.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckEvent {
    #[serde(alias = "id")]
    pub event_id: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub values: HashMap<String, serde_json::Value>,
}

/// Optional synthetic background task used to dry-run `onTask(name, payload, task)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckTask {
    pub name: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "ref")]
    pub task_ref: Option<String>,
}

/// Optional synthetic context-menu action invocation used to dry-run `onAction(actionId, ctx)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckAction {
    pub action_id: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub selection: Option<String>,
    #[serde(default)]
    pub request: Option<PluginCheckHttpRequest>,
    #[serde(default)]
    pub response: Option<PluginCheckHttpResponse>,
}

/// Optional synthetic HTTP response stub matched by `floatsuite.http.*` / `fetch()` during
/// `check_plugin` dry-runs (`test_http`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckHttpMock {
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub headers: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Options controlling one isolated [`check_plugin_source`] verification run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginCheckOptions {
    pub workspace_name: Option<String>,
    pub test_request: Option<PluginCheckHttpRequest>,
    pub test_response: Option<PluginCheckHttpResponse>,
    pub test_action: Option<PluginCheckAction>,
    pub test_http: Vec<PluginCheckHttpMock>,
    pub test_ai: Vec<PluginCheckAiMock>,
    pub test_browser: Vec<PluginCheckBrowserMock>,
    pub test_exec: Vec<PluginCheckExecMock>,
    pub test_ws: Vec<PluginCheckWsMock>,
    pub test_dialog: Vec<PluginCheckDialogMock>,
    pub test_ws_message: Option<PluginCheckWsMessage>,
    pub test_event: Option<PluginCheckEvent>,
    pub test_events: Vec<PluginCheckEvent>,
    pub test_page_mount: bool,
    pub test_task: Option<PluginCheckTask>,
    /// Optional inline JS/ESM test script executed in an isolated QuickJS-NG sandbox with
    /// `assert` and `plugin` (`"floatsuite:plugin"`) helpers after standard checks.
    pub test_script: Option<String>,
    pub initial_values: HashMap<String, serde_json::Value>,
}

/// Synthetic WebSocket server script injected into `floatsuite.ws.connect(...)` during
/// `check_plugin` dry-runs (`test_ws`), consumed in FIFO order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckWsMock {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default, alias = "recvMessages")]
    pub recv_messages: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Synthetic native dialog response injected into `floatsuite.dialog.*` during `check_plugin`
/// dry-runs (`test_dialog`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckDialogMock {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Optional synthetic WebSocket frame used to dry-run `onWsMessage(conn, msg)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckWsMessage {
    #[serde(default)]
    pub scheme: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub opcode: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

/// Synthetic local command execution stub injected into `floatsuite.exec` / `floatsuite.shell`
/// during `check_plugin` dry-runs (`test_exec`), consumed in FIFO order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckExecMock {
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default, alias = "match")]
    pub match_text: Option<String>,
    #[serde(default)]
    pub code: Option<i32>,
    #[serde(default)]
    pub stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
    #[serde(default, alias = "timedOut")]
    pub timed_out: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Synthetic tool call returned by a [`PluginCheckAiMock`] during `check_plugin` dry-runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckAiToolCall {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
}

/// Synthetic AI completion stub injected into `floatsuite.ai.*` during `check_plugin` dry-runs
/// (`test_ai`), consumed in FIFO order so multi-step `floatsuite.ai.agent(...)` & `json(...)`
/// flows can be verified offline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckAiMock {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, alias = "match")]
    pub match_text: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub json: Option<serde_json::Value>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default, alias = "toolCalls")]
    pub tool_calls: Vec<PluginCheckAiToolCall>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Synthetic Moli headless render stub injected into `floatsuite.browser.fetch` during
/// `check_plugin` dry-runs (`test_browser`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCheckBrowserMock {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default, alias = "finalUrl")]
    pub final_url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub network: Option<serde_json::Value>,
    #[serde(default, alias = "screenshotBase64")]
    pub screenshot_base64: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Compact summary of parsed `manifest` fields returned inside [`PluginCheckReport`].
#[derive(Debug, Clone, Serialize)]
pub struct PluginManifestSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub scopes: Vec<String>,
    pub methods: Vec<String>,
    pub content_types: Vec<String>,
    pub actions_count: usize,
}

/// Summary of which hook functions the plugin exports.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PluginHooksSummary {
    pub on_request: bool,
    pub on_response: bool,
    pub on_ws_message: bool,
    pub on_action: bool,
    pub render: bool,
    pub on_event: bool,
    pub on_task: bool,
    pub on_search: bool,
    pub on_workspace_open: bool,
    pub on_proxy_state: bool,
    pub on_tick: bool,
}

/// Summary of dry-running `onSearch(query, ctx)` during verification.
#[derive(Debug, Clone, Serialize)]
pub struct SearchCheckSummary {
    pub ok: bool,
    pub hit_count: usize,
    pub error: Option<String>,
}

/// Summary of dry-running a single background `onTask(name, payload, task)` spawned during verification.
#[derive(Debug, Clone, Serialize)]
pub struct TaskCheckSummary {
    pub ok: bool,
    pub task_id: String,
    pub name: String,
    pub error: Option<String>,
}

/// Summary of validating `render(ctx)` output against `PluginUiPage`.
#[derive(Debug, Clone, Serialize)]
pub struct RenderCheckSummary {
    pub ok: bool,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub node_count: usize,
    pub table_count: usize,
    pub table_row_counts: Vec<usize>,
    pub open_overlays: Vec<String>,
    pub error: Option<String>,
}

/// Summary of dry-running `onRequest(req)` or `onResponse(req, res)`.
#[derive(Debug, Clone, Serialize)]
pub struct HookCheckSummary {
    pub ok: bool,
    pub matched_scope: bool,
    pub dropped: bool,
    pub modified: bool,
    pub tags: Vec<String>,
    pub note: Option<String>,
    pub patch_summary: Option<String>,
    pub error: Option<String>,
}

/// Summary of dry-running `onEvent(eventId, payload, ctx)` and its post-event `render(ctx)`.
#[derive(Debug, Clone, Serialize)]
pub struct EventCheckSummary {
    pub ok: bool,
    pub event_id: String,
    pub notify: Option<String>,
    pub has_open_repeater: bool,
    pub has_save_file: bool,
    pub has_send_to_ai: bool,
    pub has_send_to_terminal: bool,
    pub has_open_history: bool,
    pub has_open_plugin: bool,
    pub set_values_keys: Vec<String>,
    pub rerender_ok: bool,
    pub render_summary: Option<RenderCheckSummary>,
    pub error: Option<String>,
}

/// Summary of simulating a page leave (`closeEvent` with `reason: "page_leave"`) followed by
/// remounting the plugin page (`mountId += 1`, `isFirstRender = true`).
#[derive(Debug, Clone, Serialize)]
pub struct PageMountCheckSummary {
    pub ok: bool,
    pub mount_id: u64,
    pub page_leave_events: Vec<EventCheckSummary>,
    pub open_overlays_before_leave: Vec<String>,
    pub open_overlays_after_remount: Vec<String>,
    pub render_summary: Option<RenderCheckSummary>,
    pub error: Option<String>,
}

/// Summary of dry-running `onAction(actionId, ctx)` during verification.
#[derive(Debug, Clone, Serialize)]
pub struct ActionCheckSummary {
    pub ok: bool,
    pub action_id: String,
    pub notify: Option<String>,
    pub has_open_repeater: bool,
    pub has_replace_repeater: bool,
    pub has_replace_proxy: bool,
    pub has_replace_selection: bool,
    pub has_save_file: bool,
    pub has_send_to_ai: bool,
    pub has_send_to_terminal: bool,
    pub has_open_history: bool,
    pub has_open_plugin: bool,
    pub error: Option<String>,
}

/// Backwards-compatible alias for captured verification log entries.
pub type PluginCheckLogEntry = PluginLogEntry;

/// Structured verification result returned by [`check_plugin_source`].
#[derive(Debug, Clone, Serialize)]
pub struct PluginCheckReport {
    pub ok: bool,
    pub stage_failed: Option<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub manifest: Option<PluginManifestSummary>,
    pub hooks: PluginHooksSummary,
    pub unreached_hooks: Vec<String>,
    pub render_check: Option<RenderCheckSummary>,
    pub post_hook_render_check: Option<RenderCheckSummary>,
    pub request_check: Option<HookCheckSummary>,
    pub response_check: Option<HookCheckSummary>,
    pub action_check: Option<ActionCheckSummary>,
    pub event_check: Option<EventCheckSummary>,
    pub event_sequence_checks: Vec<EventCheckSummary>,
    pub page_mount_check: Option<PageMountCheckSummary>,
    pub search_check: Option<SearchCheckSummary>,
    pub task_checks: Vec<TaskCheckSummary>,
    pub script_check: Option<PluginScriptRunReport>,
    pub logs: Vec<PluginLogEntry>,
}

/// Options controlling one isolated external-JS sandbox run via [`run_plugin_script`].
#[derive(Debug, Clone, Default)]
pub struct PluginScriptRunOptions {
    /// Optional plugin directory (`.plugin/` bundle or standalone repo directory with `package.json`/`index.js`).
    pub plugin_dir: Option<PathBuf>,
    /// Optional on-disk path of the external script (enables relative imports from the script's directory).
    pub script_path: Option<PathBuf>,
    /// Full UTF-8 JS/ESM source code to execute.
    pub script_source: String,
    /// Execution timeout in milliseconds (default `15_000`, clamped `100..=120_000`).
    pub timeout_ms: Option<u64>,
    /// Allow real outbound HTTP requests (default `false`: dry-run mocks only).
    pub allow_live_http: bool,
    /// Allow real local command execution via `floatsuite.exec` / `shell` (default `false`).
    pub allow_live_exec: bool,
    pub test_http: Vec<PluginCheckHttpMock>,
    pub test_ai: Vec<PluginCheckAiMock>,
    pub test_browser: Vec<PluginCheckBrowserMock>,
    pub test_exec: Vec<PluginCheckExecMock>,
    pub test_ws: Vec<PluginCheckWsMock>,
    pub test_dialog: Vec<PluginCheckDialogMock>,
    pub initial_values: HashMap<String, serde_json::Value>,
}

/// Structured result returned by [`run_plugin_script`].
#[derive(Debug, Clone, Serialize)]
pub struct PluginScriptRunReport {
    pub ok: bool,
    pub plugin_id: Option<String>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
    pub logs: Vec<PluginLogEntry>,
}

/// Compiles and dry-runs a plugin source file inside a completely isolated QuickJS VM + in-memory
/// SQLite sandbox (zero side effects on workspace `data.db` or live `PluginManager`).
pub fn check_plugin_source(
    path: PathBuf,
    source: String,
    opts: PluginCheckOptions,
) -> PluginCheckReport {
    let captured_logs: Arc<Mutex<Vec<PluginLogEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&captured_logs);
    let log_sink: LogSink = Arc::new(move |_pid, level, message| {
        if let Ok(mut guard) = logs_ref.lock()
            && guard.len() < 100
        {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            let seq = (guard.len() as u64) + 1;
            guard.push(PluginLogEntry {
                seq,
                timestamp_ms: ts,
                level,
                message,
            });
        }
    });

    let state_store = PluginStateStore::new();
    state_store.set_mode(PluginHostMode::DryRun);
    if !opts.test_http.is_empty() {
        let mocks = opts
            .test_http
            .iter()
            .map(|m| {
                let mut headers = Vec::new();
                for (k, v) in &m.headers {
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    headers.push((k.clone(), s));
                }
                DryRunHttpMock {
                    method: m.method.clone(),
                    url_pattern: m.url.clone(),
                    status: m.status.unwrap_or(200),
                    headers,
                    body: m.body.clone().unwrap_or_default(),
                }
            })
            .collect();
        state_store.set_dry_run_http_mocks(mocks);
    }
    if !opts.test_ai.is_empty() {
        let ai_mocks = opts
            .test_ai
            .iter()
            .map(|m| {
                let content = m.content.clone().or_else(|| {
                    m.json
                        .as_ref()
                        .and_then(|v| serde_json::to_string(v).ok())
                });
                let tool_calls = m
                    .tool_calls
                    .iter()
                    .map(|tc| DryRunAiToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments: tc.arguments.clone(),
                    })
                    .collect();
                DryRunAiMock {
                    model: m.model.clone(),
                    match_text: m.match_text.clone(),
                    content,
                    reasoning: m.reasoning.clone(),
                    tool_calls,
                    error: m.error.clone(),
                }
            })
            .collect();
        state_store.set_dry_run_ai_mocks(ai_mocks);
    }
    if !opts.test_browser.is_empty() {
        let b_mocks = opts
            .test_browser
            .iter()
            .map(|m| DryRunBrowserMock {
                url_pattern: m.url.clone(),
                status: m.status,
                final_url: m.final_url.clone(),
                title: m.title.clone(),
                content: m.content.clone(),
                html: m.html.clone(),
                network: m.network.clone(),
                screenshot_base64: m.screenshot_base64.clone(),
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_browser_mocks(b_mocks);
    }
    if !opts.test_exec.is_empty() {
        let e_mocks = opts
            .test_exec
            .iter()
            .map(|m| DryRunExecMock {
                program: m.program.clone(),
                match_text: m.match_text.clone(),
                code: m.code,
                stdout: m.stdout.clone(),
                stderr: m.stderr.clone(),
                timed_out: m.timed_out,
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_exec_mocks(e_mocks);
    }
    if !opts.test_ws.is_empty() {
        let ws_mocks = opts
            .test_ws
            .iter()
            .map(|m| DryRunWsMock {
                url_pattern: m.url.clone(),
                recv_messages: m.recv_messages.clone(),
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_ws_mocks(ws_mocks);
    }
    if !opts.test_dialog.is_empty() {
        let d_mocks = opts
            .test_dialog
            .iter()
            .map(|m| {
                let kind = m.kind.as_deref().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "openfile" | "open_file" => Some(crate::types::PluginDialogKind::OpenFile),
                    "openfiles" | "open_files" => Some(crate::types::PluginDialogKind::OpenFiles),
                    "openfolder" | "open_folder" => Some(crate::types::PluginDialogKind::OpenFolder),
                    "savefile" | "save_file" => Some(crate::types::PluginDialogKind::SaveFile),
                    _ => None,
                });
                DryRunDialogMock {
                    kind,
                    paths: m.paths.iter().map(PathBuf::from).collect(),
                }
            })
            .collect();
        state_store.set_dry_run_dialog_mocks(d_mocks);
    }
    state_store.set_clipboard_provider(Arc::new(MemoryClipboardProvider::default()));
    state_store.enable_sandbox_bundle_overlay();
    let dry_tasks = PluginTaskManager::new_dry_run(state_store.clone());
    state_store.attach_task_manager(Some(&dry_tasks));
    let _dry_data_tmp = tempfile::tempdir().ok();
    if let Some(tmp) = _dry_data_tmp.as_ref() {
        state_store.attach_workspace_data_dir(Some(tmp.path().to_path_buf()));
    }
    let _dry_home_tmp = tempfile::tempdir().ok();
    if let Some(home_tmp) = _dry_home_tmp.as_ref() {
        state_store.attach_plugin_home_dir(Some(home_tmp.path().to_path_buf()));
    }
    let _dry_ws_tmp = tempfile::tempdir().ok();
    if let Some(ws_tmp) = _dry_ws_tmp.as_ref() {
        state_store.set_workspace_root(Some(ws_tmp.path().to_path_buf()));
    }

    let mut report = PluginCheckReport {
        ok: true,
        stage_failed: None,
        errors: Vec::new(),
        warnings: Vec::new(),
        manifest: None,
        hooks: PluginHooksSummary::default(),
        unreached_hooks: Vec::new(),
        render_check: None,
        post_hook_render_check: None,
        request_check: None,
        response_check: None,
        action_check: None,
        event_check: None,
        event_sequence_checks: Vec::new(),
        page_mount_check: None,
        search_check: None,
        task_checks: Vec::new(),
        script_check: None,
        logs: Vec::new(),
    };

    // 1. Compile ESM source & validate manifest + actions schema.
    let compiled = match inspect_esm_plugin(
        path.clone(),
        PluginOrigin::Workspace,
        source,
        Arc::clone(&log_sink),
        state_store.clone(),
    ) {
        Ok(c) => c,
        Err(err) => {
            report.ok = false;
            report.stage_failed = Some(
                match &err {
                    PluginError::InvalidManifest(_) => "manifest",
                    _ => "compile",
                }
                .to_owned(),
            );
            report.errors.push(err.to_string());
            report.logs = collect_logs(&captured_logs);
            return report;
        }
    };
    if let Some(dir) = compiled.bundle_dir.as_ref() {
        state_store.set_bundle_root(&compiled.manifest.id, Some(dir.clone()));
    }

    report.manifest = Some(PluginManifestSummary {
        id: compiled.manifest.id.clone(),
        name: compiled.manifest.name.clone(),
        version: compiled.manifest.version.clone(),
        scopes: compiled.manifest.scopes.clone(),
        methods: compiled.manifest.methods.clone(),
        content_types: compiled.manifest.content_types.clone(),
        actions_count: compiled.manifest.actions.len(),
    });
    report.hooks = PluginHooksSummary {
        on_request: compiled.has_request_hook,
        on_response: compiled.has_response_hook,
        on_ws_message: compiled.has_ws_message_hook,
        on_action: compiled.has_action_hook,
        render: compiled.has_render_hook,
        on_event: compiled.has_event_hook,
        on_task: compiled.has_task_hook,
        on_search: compiled.has_search_hook,
        on_workspace_open: compiled.has_workspace_open_hook,
        on_proxy_state: compiled.has_proxy_state_hook,
        on_tick: compiled.has_tick_hook,
    };

    let matcher = ScopeMatcher::from_manifest(&compiled.manifest);
    if (compiled.has_request_hook || compiled.has_response_hook || compiled.has_ws_message_hook)
        && !matcher.has_any_scope()
    {
        report.warnings.push(
            "插件导出了 onRequest/onResponse/onWsMessage，但 manifest.scopes 为空，代理流量不会触发该钩子（如需全量匹配请设为 [\"*\"]）".to_owned(),
        );
    }
    if !compiled.manifest.actions.is_empty() && !compiled.has_action_hook {
        report.warnings.push(
            "manifest.actions 非空，但插件未导出 export function onAction(actionId, ctx)".to_owned(),
        );
    }

    let mut vm = match WorkerVm::new(Arc::clone(&log_sink), state_store.clone()) {
        Ok(v) => v,
        Err(err) => {
            report.ok = false;
            report.stage_failed = Some("vm_init".to_owned());
            report.errors.push(err.to_string());
            report.logs = collect_logs(&captured_logs);
            return report;
        }
    };

    let mut info = PluginInfo {
        manifest: compiled.manifest.clone(),
        origin: PluginOrigin::Workspace,
        path: path.clone(),
        bundle_dir: compiled.bundle_dir.clone(),
        is_symlink: false,
        enabled: true,
        status: PluginStatus::Loaded,
        has_request_hook: compiled.has_request_hook,
        has_response_hook: compiled.has_response_hook,
        has_action_hook: compiled.has_action_hook,
        has_render_hook: compiled.has_render_hook,
        has_event_hook: compiled.has_event_hook,
        has_search_hook: compiled.has_search_hook,
        hits: 0,
        total_us: 0,
        last_error: None,
    };
    let mut ui_ctx = PluginUiContext {
        workspace_name: opts.workspace_name.or_else(|| Some("workspace".to_owned())),
        values: opts.initial_values.clone(),
        tasks: Vec::new(),
        page: PluginUiPageMeta {
            id: compiled.manifest.id.clone(),
            mount_id: 1,
            is_first_render: true,
        },
    };
    let mut last_rendered_page: Option<PluginUiPage> = None;

    // 2. Empty-state render(ctx) check (always runs when render() is exported).
    if compiled.has_render_hook {
        let snap_logs = snapshot_logs(&captured_logs);
        match vm.invoke_render(1, &compiled, &info, &snap_logs, &ui_ctx, &log_sink, &state_store) {
            Ok(page) => {
                let summary = summarize_page(&page);
                if has_interactive_controls(&page) && !compiled.has_event_hook {
                    report.warnings.push(
                        "render(ctx) 包含交互控件（button/switch/select/input 等），但未导出 export function onEvent(eventId, payload, ctx)".to_owned(),
                    );
                } else if compiled.has_event_hook {
                    for w in analyze_unwired_ui_events(
                        &page,
                        &compiled.source,
                        compiled.bundle_dir.as_deref(),
                    ) {
                        if !report.warnings.contains(&w) {
                            report.warnings.push(w);
                        }
                    }
                }
                for w in analyze_plugin_ui_layout(&page, &compiled.manifest.name) {
                    if !report.warnings.contains(&w) {
                        report.warnings.push(w);
                    }
                }
                report.render_check = Some(summary);
                last_rendered_page = Some(page);
            }
            Err(err) => {
                let msg = err.to_string();
                report.ok = false;
                report.stage_failed.get_or_insert_with(|| "render".to_owned());
                report.errors.push(format!("render(ctx) 初始渲染失败: {msg}"));
                report.render_check = Some(RenderCheckSummary {
                    ok: false,
                    title: None,
                    subtitle: None,
                    node_count: 0,
                    table_count: 0,
                    table_row_counts: Vec::new(),
                    open_overlays: Vec::new(),
                    error: Some(msg),
                });
            }
        }
        ui_ctx.page.is_first_render = false;
    }

    // 3. Optional onRequest(req) dry-run.
    let mut ran_traffic_hook = false;
    let built_req = opts
        .test_request
        .as_ref()
        .map(build_request_input)
        .or_else(|| {
            opts.test_response
                .as_ref()
                .map(|_| build_request_input(&PluginCheckHttpRequest::default()))
        });

    if let Some(req_input) = built_req.as_ref() {
        if opts.test_request.is_some() {
            if !compiled.has_request_hook {
                report.warnings.push(
                    "提供了 test_request，但插件未导出 onRequest(req)".to_owned(),
                );
            } else {
                let matched = matcher.matches_request(&req_input.meta);
                if !matched {
                    report.warnings.push(format!(
                        "test_request ({} {}://{}:{}{}) 未命中 manifest scopes/methods/contentTypes，仍已强制执行 onRequest(req) 以便验证逻辑",
                        req_input.meta.method,
                        req_input.meta.scheme,
                        req_input.meta.host,
                        req_input.meta.port,
                        req_input.meta.path
                    ));
                }
                ran_traffic_hook = true;
                info.hits += 1;
                match vm.invoke_request(1, &compiled, req_input, &log_sink, &state_store) {
                    Ok(patch) => {
                        let (dropped, modified, summary) = summarize_request_patch(&patch);
                        report.request_check = Some(HookCheckSummary {
                            ok: true,
                            matched_scope: matched,
                            dropped,
                            modified,
                            tags: Vec::new(),
                            note: None,
                            patch_summary: summary,
                            error: None,
                        });
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        report.ok = false;
                        report
                            .stage_failed
                            .get_or_insert_with(|| "onRequest".to_owned());
                        report.errors.push(format!("onRequest(req) 执行失败: {msg}"));
                        report.request_check = Some(HookCheckSummary {
                            ok: false,
                            matched_scope: matched,
                            dropped: false,
                            modified: false,
                            tags: Vec::new(),
                            note: None,
                            patch_summary: None,
                            error: Some(msg),
                        });
                    }
                }
            }
        }

        // 4. Optional onResponse(req, res) dry-run.
        if let Some(test_resp) = opts.test_response.as_ref() {
            if !compiled.has_response_hook {
                report.warnings.push(
                    "提供了 test_response，但插件未导出 onResponse(req, res)".to_owned(),
                );
            } else {
                let resp_input = build_response_input(req_input, test_resp);
                let resp_meta = ResponseHookMeta {
                    scheme: resp_input.req_meta.scheme.clone(),
                    host: resp_input.req_meta.host.clone(),
                    port: resp_input.req_meta.port,
                    method: resp_input.req_meta.method.clone(),
                    path: resp_input.req_meta.path.clone(),
                    query: resp_input.req_meta.query.clone(),
                    status: resp_input.status,
                    content_type: header_ci(&resp_input.resp_headers, "content-type"),
                    content_length: Some(resp_input.resp_body.len()),
                };
                let matched = matcher.matches_response(&resp_meta);
                if !matched {
                    report.warnings.push(format!(
                        "test_response (status={}) 未命中 manifest scopes/methods/contentTypes，仍已强制执行 onResponse(req, res) 以便验证逻辑",
                        resp_input.status
                    ));
                }
                ran_traffic_hook = true;
                info.hits += 1;
                match vm.invoke_response(1, &compiled, &resp_input, &log_sink, &state_store) {
                    Ok(patch) => {
                        let modified = patch.modifies_wire();
                        let summary = summarize_response_patch(&patch);
                        report.response_check = Some(HookCheckSummary {
                            ok: true,
                            matched_scope: matched,
                            dropped: false,
                            modified,
                            tags: patch.tags,
                            note: patch.note,
                            patch_summary: summary,
                            error: None,
                        });
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        report.ok = false;
                        report
                            .stage_failed
                            .get_or_insert_with(|| "onResponse".to_owned());
                        report
                            .errors
                            .push(format!("onResponse(req, res) 执行失败: {msg}"));
                        report.response_check = Some(HookCheckSummary {
                            ok: false,
                            matched_scope: matched,
                            dropped: false,
                            modified: false,
                            tags: Vec::new(),
                            note: None,
                            patch_summary: None,
                            error: Some(msg),
                        });
                    }
                }
            }
        }
    }

    // 4.4 Optional onWsMessage(conn, msg) dry-run.
    let mut ran_ws_message_hook = false;
    if let Some(ws_msg) = opts.test_ws_message {
        if !compiled.has_ws_message_hook {
            report.warnings.push(
                "提供了 test_ws_message，但插件未导出 onWsMessage(conn, msg)".to_owned(),
            );
        } else {
            let scheme = ws_msg.scheme.unwrap_or_else(|| "wss".to_owned());
            let default_port = if scheme.eq_ignore_ascii_case("ws") { 80 } else { 443 };
            let direction = match ws_msg
                .direction
                .as_deref()
                .unwrap_or("c2s")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "s2c" | "in" | "server" => floatsuite_core::ws_wire::WsDirection::ServerToClient,
                _ => floatsuite_core::ws_wire::WsDirection::ClientToServer,
            };
            let opcode = match ws_msg
                .opcode
                .as_deref()
                .unwrap_or("text")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "binary" => floatsuite_core::ws_wire::WsOpcode::Binary,
                _ => floatsuite_core::ws_wire::WsOpcode::Text,
            };
            let input = Arc::new(crate::types::WsMessageHookInput {
                connection_id: 1,
                scheme,
                host: ws_msg.host.unwrap_or_else(|| "ws.example.test".to_owned()),
                port: ws_msg.port.unwrap_or(default_port),
                path: ws_msg.path.unwrap_or_else(|| "/ws".to_owned()),
                query: ws_msg.query.unwrap_or_default(),
                direction,
                opcode,
                payload: ws_msg.text.unwrap_or_default().into_bytes(),
                truncated: false,
            });
            ran_traffic_hook = true;
            ran_ws_message_hook = true;
            info.hits += 1;
            if let Err(err) = vm.invoke_ws_message(1, &compiled, &input, &log_sink, &state_store) {
                report.ok = false;
                report
                    .stage_failed
                    .get_or_insert_with(|| "onWsMessage".to_owned());
                report
                    .errors
                    .push(format!("onWsMessage(conn, msg) 执行失败: {err}"));
            }
        }
    }

    // 4.5 Optional onAction(actionId, ctx) dry-run (may mutate storage or spawn background tasks).
    let mut ran_action_hook = false;
    if let Some(act) = opts.test_action {
        if !compiled.has_action_hook {
            report.warnings.push(
                "提供了 test_action，但插件未导出 onAction(actionId, ctx)".to_owned(),
            );
        } else {
            ran_action_hook = true;
            let target = act
                .target
                .as_deref()
                .and_then(ActionTarget::parse_js)
                .unwrap_or(ActionTarget::History);
            let req_spec = act.request.as_ref().or(opts.test_request.as_ref());
            let req_data = req_spec.map(|r| {
                let built = build_request_input(r);
                ActionRequestData {
                    scheme: built.meta.scheme,
                    host: built.meta.host,
                    port: built.meta.port,
                    method: built.meta.method,
                    path: built.meta.path,
                    query: built.meta.query,
                    headers: built.headers,
                    body: built.body,
                }
            });
            let res_spec = act.response.as_ref().or(opts.test_response.as_ref());
            let res_data = res_spec.map(|r| {
                let mut headers = Vec::new();
                for (k, v) in &r.headers {
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    headers.push((k.clone(), s));
                }
                ActionResponseData {
                    status: r.status.unwrap_or(200),
                    reason: r.reason.clone().unwrap_or_else(|| "OK".to_owned()),
                    headers,
                    body: Arc::from(r.body.as_deref().unwrap_or("").as_bytes()),
                    content_encoding: None,
                }
            });
            let action_ctx = ActionContext {
                target,
                history: None,
                request: req_data,
                response: res_data,
                file: None,
                folder: None,
                selection: act.selection.clone(),
            };
            match vm.invoke_action(
                1,
                &compiled,
                &act.action_id,
                &action_ctx,
                &log_sink,
                &state_store,
            ) {
                Ok(effects) => {
                    report.action_check = Some(ActionCheckSummary {
                        ok: true,
                        action_id: act.action_id,
                        notify: effects.notify,
                        has_open_repeater: effects.open_repeater.is_some(),
                        has_replace_repeater: effects.replace_repeater.is_some(),
                        has_replace_proxy: effects.replace_proxy.is_some(),
                        has_replace_selection: effects.replace_selection.is_some(),
                        has_save_file: effects.save_file.is_some(),
                        has_send_to_ai: effects.send_to_ai.is_some(),
                        has_send_to_terminal: effects.send_to_terminal.is_some(),
                        has_open_history: effects.open_history.is_some(),
                        has_open_plugin: effects.open_plugin.is_some(),
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    report.ok = false;
                    report
                        .stage_failed
                        .get_or_insert_with(|| "onAction".to_owned());
                    report
                        .errors
                        .push(format!("onAction('{}') 执行失败: {msg}", act.action_id));
                    report.action_check = Some(ActionCheckSummary {
                        ok: false,
                        action_id: act.action_id,
                        notify: None,
                        has_open_repeater: false,
                        has_replace_repeater: false,
                        has_replace_proxy: false,
                        has_replace_selection: false,
                        has_save_file: false,
                        has_send_to_ai: false,
                        has_send_to_terminal: false,
                        has_open_history: false,
                        has_open_plugin: false,
                        error: Some(msg),
                    });
                }
            }
        }
    }

    // 4.6 Drain any tasks spawned by onRequest/onResponse/onAction BEFORE running test_events
    //     so UI event sequences can immediately inspect findings written by background tasks!
    let mut task_runs = 0usize;
    let mut ran_pre_event_task = false;
    while task_runs < 8
        && let Some(req) = dry_tasks.pop_dry_run_task()
    {
        task_runs += 1;
        ran_pre_event_task = true;
        if !compiled.has_task_hook {
            let msg = format!(
                "fs.task.spawn('{}') 被调用，但插件未导出 onTask(name, payload, task)",
                req.name
            );
            report.ok = false;
            report
                .stage_failed
                .get_or_insert_with(|| "onTask".to_owned());
            report.errors.push(msg.clone());
            report.task_checks.push(TaskCheckSummary {
                ok: false,
                task_id: req.id,
                name: req.name,
                error: Some(msg),
            });
            continue;
        }
        if !dry_tasks.mark_running(&req.id) {
            continue;
        }
        let dt_prog = Arc::clone(&dry_tasks);
        let tid_prog = req.id.clone();
        let prog_cb = Arc::new(move |done: u64, total: u64, msg: String, force: bool| {
            dt_prog.update_progress(&tid_prog, done, total, msg, force);
        });
        let dt_log = Arc::clone(&dry_tasks);
        let tid_log = req.id.clone();
        let task_log_cb = Arc::new(move |msg: String| {
            dt_log.append_log(&tid_log, msg);
        });
        match vm.invoke_task(
            1,
            &compiled,
            &req.id,
            &req.name,
            &req.title,
            req.task_ref.as_deref(),
            &req.payload,
            500,
            Arc::clone(&req.cancel),
            prog_cb,
            task_log_cb,
            &log_sink,
            &state_store,
        ) {
            Ok(val) => {
                dry_tasks.mark_finished(&req.id, PluginTaskStatus::Done, val, None);
                report.task_checks.push(TaskCheckSummary {
                    ok: true,
                    task_id: req.id,
                    name: req.name,
                    error: None,
                });
            }
            Err(err) => {
                let msg = err.to_string();
                dry_tasks.mark_finished(&req.id, PluginTaskStatus::Error, None, Some(msg.clone()));
                report.ok = false;
                report
                    .stage_failed
                    .get_or_insert_with(|| "onTask".to_owned());
                report
                    .errors
                    .push(format!("onTask('{}') 执行失败: {msg}", req.name));
                report.task_checks.push(TaskCheckSummary {
                    ok: false,
                    task_id: req.id,
                    name: req.name,
                    error: Some(msg),
                });
            }
        }
    }

    // 5. Re-run render(ctx) AFTER onRequest/onResponse/onAction/spawned tasks populated state/db!
    // This catches schema bugs that only happen when tables/cards have real rows (e.g. non-string
    // row.id or sequence-typed cells).
    if (ran_traffic_hook || ran_action_hook || ran_pre_event_task) && compiled.has_render_hook {
        ui_ctx.tasks = dry_tasks.list_for_plugin(&compiled.manifest.id);
        let snap_logs = snapshot_logs(&captured_logs);
        match vm.invoke_render(1, &compiled, &info, &snap_logs, &ui_ctx, &log_sink, &state_store) {
            Ok(page) => {
                report.post_hook_render_check = Some(summarize_page(&page));
                last_rendered_page = Some(page);
            }
            Err(err) => {
                let msg = err.to_string();
                report.ok = false;
                report.stage_failed.get_or_insert_with(|| "render".to_owned());
                report.errors.push(format!(
                    "render(ctx) 在写入流量数据后渲染失败: {msg}"
                ));
                report.post_hook_render_check = Some(RenderCheckSummary {
                    ok: false,
                    title: None,
                    subtitle: None,
                    node_count: 0,
                    table_count: 0,
                    table_row_counts: Vec::new(),
                    open_overlays: Vec::new(),
                    error: Some(msg),
                });
            }
        }
    }

    // 6. Optional onEvent(eventId, payload, ctx) dry-run (single `test_event` and/or sequential
    //    `test_events` where each step's `setValues` persists into the next step's `ctx.values`).
    let mut run_one_event = |ev: PluginCheckEvent,
                             ui_ctx: &mut PluginUiContext,
                             last_rendered_page: &mut Option<PluginUiPage>,
                             report: &mut PluginCheckReport|
     -> EventCheckSummary {
        for (k, v) in ev.values {
            ui_ctx.values.insert(k, v);
        }
        ui_ctx.page.is_first_render = false;
        let snap_logs = snapshot_logs(&captured_logs);
        match vm.invoke_event(
            1,
            &compiled,
            &info,
            &snap_logs,
            &ev.event_id,
            &ev.payload,
            ui_ctx,
            &log_sink,
            &state_store,
        ) {
            Ok(outcome) => {
                let mut set_values_keys: Vec<String> = outcome.set_values.keys().cloned().collect();
                set_values_keys.sort();
                for (k, v) in outcome.set_values {
                    ui_ctx.values.insert(k, v);
                }
                let render_summary = outcome.page.as_ref().map(summarize_page);
                if let Some(page) = outcome.page {
                    *last_rendered_page = Some(page);
                }
                EventCheckSummary {
                    ok: true,
                    event_id: ev.event_id,
                    notify: outcome.effects.notify,
                    has_open_repeater: outcome.effects.open_repeater.is_some(),
                    has_save_file: outcome.effects.save_file.is_some(),
                    has_send_to_ai: outcome.effects.send_to_ai.is_some(),
                    has_send_to_terminal: outcome.effects.send_to_terminal.is_some(),
                    has_open_history: outcome.effects.open_history.is_some(),
                    has_open_plugin: outcome.effects.open_plugin.is_some(),
                    set_values_keys,
                    rerender_ok: !compiled.has_render_hook || render_summary.is_some(),
                    render_summary,
                    error: None,
                }
            }
            Err(err) => {
                let msg = err.to_string();
                report.ok = false;
                report
                    .stage_failed
                    .get_or_insert_with(|| "onEvent".to_owned());
                report
                    .errors
                    .push(format!("onEvent('{}') 执行失败: {msg}", ev.event_id));
                EventCheckSummary {
                    ok: false,
                    event_id: ev.event_id,
                    notify: None,
                    has_open_repeater: false,
                    has_save_file: false,
                    has_send_to_ai: false,
                    has_send_to_terminal: false,
                    has_open_history: false,
                    has_open_plugin: false,
                    set_values_keys: Vec::new(),
                    rerender_ok: false,
                    render_summary: None,
                    error: Some(msg),
                }
            }
        }
    };

    if let Some(ev) = opts.test_event {
        if !compiled.has_event_hook {
            report.warnings.push(
                "提供了 test_event，但插件未导出 onEvent(eventId, payload, ctx)".to_owned(),
            );
        } else {
            let summary = run_one_event(ev, &mut ui_ctx, &mut last_rendered_page, &mut report);
            report.event_check = Some(summary);
        }
    }

    if !opts.test_events.is_empty() {
        if !compiled.has_event_hook {
            report.warnings.push(
                "提供了 test_events，但插件未导出 onEvent(eventId, payload, ctx)".to_owned(),
            );
        } else {
            for ev in opts.test_events {
                let summary = run_one_event(ev, &mut ui_ctx, &mut last_rendered_page, &mut report);
                report.event_sequence_checks.push(summary);
            }
        }
    }

    // 6.5 Optional page leave + remount lifecycle simulation (`test_page_mount`).
    if opts.test_page_mount {
        let open_before = last_rendered_page
            .as_ref()
            .map(collect_open_overlays_with_close_events)
            .unwrap_or_default();
        let open_overlays_before_leave: Vec<String> =
            open_before.iter().map(|(lbl, _, _)| lbl.clone()).collect();
        let mut page_leave_events = Vec::new();
        let mut leave_ok = true;
        if compiled.has_event_hook {
            for (_lbl, node_id, close_ev) in &open_before {
                if let Some(ev_id) = close_ev.as_deref().filter(|s| !s.trim().is_empty()) {
                    let ev = PluginCheckEvent {
                        event_id: ev_id.to_owned(),
                        payload: serde_json::json!({
                            "id": node_id,
                            "open": false,
                            "reason": "page_leave",
                        }),
                        values: HashMap::new(),
                    };
                    let sum = run_one_event(ev, &mut ui_ctx, &mut last_rendered_page, &mut report);
                    if !sum.ok {
                        leave_ok = false;
                    }
                    page_leave_events.push(sum);
                }
            }
        }

        ui_ctx.page.mount_id = ui_ctx.page.mount_id.saturating_add(1);
        ui_ctx.page.is_first_render = true;
        let next_mount_id = ui_ctx.page.mount_id;

        if compiled.has_render_hook {
            let snap_logs = snapshot_logs(&captured_logs);
            match vm.invoke_render(
                1,
                &compiled,
                &info,
                &snap_logs,
                &ui_ctx,
                &log_sink,
                &state_store,
            ) {
                Ok(page) => {
                    let summary = summarize_page(&page);
                    let open_after = summary.open_overlays.clone();
                    let still_open: Vec<&String> = open_after
                        .iter()
                        .filter(|o| open_overlays_before_leave.contains(o))
                        .collect();
                    if !still_open.is_empty() {
                        report.warnings.push(format!(
                            "页面重挂提示: 切走前打开的浮层 {:?} 在重新挂载（mountId={}）后仍为 open: true，请检查 closeEvent（reason: 'page_leave'）或 ctx.page.isFirstRender 清理逻辑",
                            still_open, next_mount_id
                        ));
                    }
                    report.page_mount_check = Some(PageMountCheckSummary {
                        ok: leave_ok,
                        mount_id: next_mount_id,
                        page_leave_events,
                        open_overlays_before_leave,
                        open_overlays_after_remount: open_after,
                        render_summary: Some(summary),
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    report.ok = false;
                    report
                        .stage_failed
                        .get_or_insert_with(|| "render".to_owned());
                    report.errors.push(format!(
                        "render(ctx) 在模拟切页重挂（mountId={next_mount_id}）后渲染失败: {msg}"
                    ));
                    report.page_mount_check = Some(PageMountCheckSummary {
                        ok: false,
                        mount_id: next_mount_id,
                        page_leave_events,
                        open_overlays_before_leave,
                        open_overlays_after_remount: Vec::new(),
                        render_summary: None,
                        error: Some(msg),
                    });
                }
            }
            ui_ctx.page.is_first_render = false;
        } else {
            report.page_mount_check = Some(PageMountCheckSummary {
                ok: leave_ok,
                mount_id: next_mount_id,
                page_leave_events,
                open_overlays_before_leave,
                open_overlays_after_remount: Vec::new(),
                render_summary: None,
                error: None,
            });
        }
    }

    // 7. Optional explicit `test_task` + any background tasks spawned via `fs.task.spawn` (capped at 8).
    if let Some(tt) = opts.test_task {
        if !compiled.has_task_hook {
            report.warnings.push(
                "提供了 test_task，但插件未导出 onTask(name, payload, task)".to_owned(),
            );
        } else if let Err(err) = dry_tasks.spawn(
            &compiled.manifest.id,
            tt.name,
            tt.payload,
            tt.title,
            None,
            None,
            tt.task_ref,
        ) {
            report.ok = false;
            report.stage_failed.get_or_insert_with(|| "onTask".to_owned());
            report.errors.push(format!("test_task 派发失败: {err}"));
        }
    }

    let mut ran_any_task = false;
    while task_runs < 8
        && let Some(req) = dry_tasks.pop_dry_run_task()
    {
        task_runs += 1;
        ran_any_task = true;
        if !compiled.has_task_hook {
            let msg = format!(
                "fs.task.spawn('{}') 被调用，但插件未导出 onTask(name, payload, task)",
                req.name
            );
            report.ok = false;
            report.stage_failed.get_or_insert_with(|| "onTask".to_owned());
            report.errors.push(msg.clone());
            report.task_checks.push(TaskCheckSummary {
                ok: false,
                task_id: req.id,
                name: req.name,
                error: Some(msg),
            });
            continue;
        }
        if !dry_tasks.mark_running(&req.id) {
            continue;
        }
        let dt_prog = Arc::clone(&dry_tasks);
        let tid_prog = req.id.clone();
        let prog_cb = Arc::new(move |done: u64, total: u64, msg: String, force: bool| {
            dt_prog.update_progress(&tid_prog, done, total, msg, force);
        });
        let dt_log = Arc::clone(&dry_tasks);
        let tid_log = req.id.clone();
        let task_log_cb = Arc::new(move |msg: String| {
            dt_log.append_log(&tid_log, msg);
        });
        match vm.invoke_task(
            1,
            &compiled,
            &req.id,
            &req.name,
            &req.title,
            req.task_ref.as_deref(),
            &req.payload,
            500,
            Arc::clone(&req.cancel),
            prog_cb,
            task_log_cb,
            &log_sink,
            &state_store,
        ) {
            Ok(val) => {
                dry_tasks.mark_finished(&req.id, PluginTaskStatus::Done, val, None);
                report.task_checks.push(TaskCheckSummary {
                    ok: true,
                    task_id: req.id,
                    name: req.name,
                    error: None,
                });
            }
            Err(err) => {
                let msg = err.to_string();
                dry_tasks.mark_finished(&req.id, PluginTaskStatus::Error, None, Some(msg.clone()));
                report.ok = false;
                report.stage_failed.get_or_insert_with(|| "onTask".to_owned());
                report
                    .errors
                    .push(format!("onTask('{}') 执行失败: {msg}", req.name));
                report.task_checks.push(TaskCheckSummary {
                    ok: false,
                    task_id: req.id,
                    name: req.name,
                    error: Some(msg),
                });
            }
        }
    }

    if ran_any_task && compiled.has_render_hook {
        let mut post_task_ctx = ui_ctx.clone();
        post_task_ctx.tasks = dry_tasks.list_for_plugin(&compiled.manifest.id);
        let snap_logs = snapshot_logs(&captured_logs);
        match vm.invoke_render(
            1,
            &compiled,
            &info,
            &snap_logs,
            &post_task_ctx,
            &log_sink,
            &state_store,
        ) {
            Ok(page) => {
                report.post_hook_render_check = Some(summarize_page(&page));
            }
            Err(err) => {
                let msg = err.to_string();
                report.ok = false;
                report.stage_failed.get_or_insert_with(|| "render".to_owned());
                report
                    .errors
                    .push(format!("render(ctx) 在后台任务完成后渲染失败: {msg}"));
                report.post_hook_render_check = Some(RenderCheckSummary {
                    ok: false,
                    title: None,
                    subtitle: None,
                    node_count: 0,
                    table_count: 0,
                    table_row_counts: Vec::new(),
                    open_overlays: Vec::new(),
                    error: Some(msg),
                });
            }
        }
    }

    // 8. Optional read-only onSearch(query, ctx) dry-run when exported.
    if compiled.has_search_hook {
        let search_q = crate::types::PluginSearchQuery {
            query: "test".to_owned(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            limit: 10,
        };
        match vm.invoke_search(1, &compiled, &search_q, &log_sink, &state_store) {
            Ok(hits) => {
                report.search_check = Some(SearchCheckSummary {
                    ok: true,
                    hit_count: hits.len(),
                    error: None,
                });
            }
            Err(err) => {
                let msg = err.to_string();
                report.ok = false;
                report
                    .stage_failed
                    .get_or_insert_with(|| "onSearch".to_owned());
                report.errors.push(format!("onSearch(query) 执行失败: {msg}"));
                report.search_check = Some(SearchCheckSummary {
                    ok: false,
                    hit_count: 0,
                    error: Some(msg),
                });
            }
        }
    }

    // 8.5 Optional custom `test_script` assertion run in an isolated sandbox against this plugin.
    if let Some(script_src) = opts.test_script.as_deref().filter(|s| !s.trim().is_empty()) {
        let plugin_dir_for_script = compiled
            .bundle_dir
            .clone()
            .or_else(|| path.parent().map(Path::to_path_buf));
        let script_report = run_plugin_script(PluginScriptRunOptions {
            plugin_dir: plugin_dir_for_script,
            script_path: None,
            script_source: script_src.to_owned(),
            timeout_ms: Some(15_000),
            allow_live_http: false,
            allow_live_exec: false,
            test_http: opts.test_http.clone(),
            test_ai: opts.test_ai.clone(),
            test_browser: opts.test_browser.clone(),
            test_exec: opts.test_exec.clone(),
            test_ws: opts.test_ws.clone(),
            test_dialog: opts.test_dialog.clone(),
            initial_values: opts.initial_values.clone(),
        });
        if !script_report.ok {
            report.ok = false;
            report
                .stage_failed
                .get_or_insert_with(|| "test_script".to_owned());
            if let Some(err) = &script_report.error {
                report.errors.push(format!("test_script 执行失败: {err}"));
            }
        }
        report.script_check = Some(script_report);
    }

    // 9. Compute unreached exported hooks and warn if error logs were captured (e.g. inside catch).
    if compiled.has_request_hook && report.request_check.is_none() {
        report.unreached_hooks.push("onRequest".to_owned());
    }
    if compiled.has_response_hook && report.response_check.is_none() {
        report.unreached_hooks.push("onResponse".to_owned());
    }
    if compiled.has_ws_message_hook && !ran_ws_message_hook {
        report.unreached_hooks.push("onWsMessage".to_owned());
    }
    if compiled.has_action_hook && report.action_check.is_none() {
        report.unreached_hooks.push("onAction".to_owned());
    }
    if compiled.has_event_hook
        && report.event_check.is_none()
        && report.event_sequence_checks.is_empty()
        && !report
            .page_mount_check
            .as_ref()
            .is_some_and(|m| !m.page_leave_events.is_empty())
    {
        report.unreached_hooks.push("onEvent".to_owned());
    }
    if compiled.has_task_hook && report.task_checks.is_empty() {
        report.unreached_hooks.push("onTask".to_owned());
    }
    if compiled.has_search_hook && report.search_check.is_none() {
        report.unreached_hooks.push("onSearch".to_owned());
    }

    report.logs = collect_logs(&captured_logs);
    let error_log_count = report
        .logs
        .iter()
        .filter(|l| l.level == PluginLogLevel::Error)
        .count();
    if error_log_count > 0 {
        report.warnings.push(format!(
            "dry-run 期间捕获到 {error_log_count} 条 floatsuite.log.error 日志（请检查 logs，可能存在被 try/catch 吞掉的运行时异常）"
        ));
    }
    report
}

/// Resolves `(bundle_dir, entry_file)` for a `.plugin/` directory, a standalone plugin repo
/// directory (containing `package.json` / `index.js`), or a direct entry JS file.
pub fn resolve_any_plugin_entry(path: &Path) -> Result<(PathBuf, PathBuf), String> {
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("无法访问插件路径 '{}': {e}", path.display()))?;
    if canon.is_file() {
        let dir = crate::types::bundle_dir_for_path(&canon)
            .or_else(|| canon.parent().map(Path::to_path_buf))
            .ok_or_else(|| format!("无法定位插件目录: {}", canon.display()))?;
        return Ok((dir, canon));
    }
    if !canon.is_dir() {
        return Err(format!("插件路径既不是目录也不是文件: {}", canon.display()));
    }
    // Check `package.json` `"module"` / `"main"` first, then standard `index.js` / `index.mjs`.
    let pkg_path = canon.join("package.json");
    if pkg_path.is_file()
        && let Ok(raw) = std::fs::read_to_string(&pkg_path)
        && let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        for field in ["module", "main"] {
            if let Some(rel) = pkg.get(field).and_then(|v| v.as_str()).map(str::trim)
                && !rel.is_empty()
            {
                let cand = canon.join(rel.trim_start_matches("./"));
                if cand.is_file() {
                    let cand_canon = std::fs::canonicalize(&cand).unwrap_or(cand);
                    if cand_canon.starts_with(&canon) {
                        return Ok((canon, cand_canon));
                    }
                }
            }
        }
    }
    for name in crate::types::PLUGIN_BUNDLE_ENTRY_FILES {
        let cand = canon.join(name);
        if cand.is_file() {
            return Ok((canon, cand));
        }
    }
    Err(format!(
        "目录 '{}' 中未找到插件入口文件（package.json main/module 或 index.js / index.mjs）",
        canon.display()
    ))
}

/// Checks a plugin directory (either `<name>.plugin/` or a standalone plugin repo directory) using
/// [`check_plugin_source`]. Non-`.plugin` repo directories are transparently linked/copied into a
/// temporary `<name>.plugin/` directory so module loading matches production `.plugin/` bundles.
pub fn check_plugin_dir_with_options(
    plugin_path: &Path,
    opts: PluginCheckOptions,
) -> PluginCheckReport {
    let (dir, entry) = match resolve_any_plugin_entry(plugin_path) {
        Ok(pair) => pair,
        Err(err) => {
            return PluginCheckReport {
                ok: false,
                stage_failed: Some("resolve".to_owned()),
                errors: vec![err],
                warnings: Vec::new(),
                manifest: None,
                hooks: PluginHooksSummary::default(),
                unreached_hooks: Vec::new(),
                render_check: None,
                post_hook_render_check: None,
                request_check: None,
                response_check: None,
                action_check: None,
                event_check: None,
                event_sequence_checks: Vec::new(),
                page_mount_check: None,
                search_check: None,
                task_checks: Vec::new(),
                script_check: None,
                logs: Vec::new(),
            };
        }
    };

    let _stage_tmp: Option<tempfile::TempDir>;
    let (effective_entry, rel_ok) = if crate::types::is_plugin_bundle_dir(&dir) {
        _stage_tmp = None;
        (entry, true)
    } else {
        match tempfile::tempdir() {
            Ok(tmp) => {
                let stem = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("plugin");
                let staged_dir = tmp.path().join(format!("{stem}.plugin"));
                let rel_entry = entry.strip_prefix(&dir).unwrap_or(Path::new("index.js"));
                let copied = copy_dir_for_check(&dir, &staged_dir);
                _stage_tmp = Some(tmp);
                if copied.is_ok() {
                    (staged_dir.join(rel_entry), true)
                } else {
                    (entry, false)
                }
            }
            Err(_) => {
                _stage_tmp = None;
                (entry, false)
            }
        }
    };
    let _ = rel_ok;

    let source = match std::fs::read_to_string(&effective_entry) {
        Ok(s) => s,
        Err(err) => {
            return PluginCheckReport {
                ok: false,
                stage_failed: Some("read".to_owned()),
                errors: vec![format!("读取插件入口失败: {err}")],
                warnings: Vec::new(),
                manifest: None,
                hooks: PluginHooksSummary::default(),
                unreached_hooks: Vec::new(),
                render_check: None,
                post_hook_render_check: None,
                request_check: None,
                response_check: None,
                action_check: None,
                event_check: None,
                event_sequence_checks: Vec::new(),
                page_mount_check: None,
                search_check: None,
                task_checks: Vec::new(),
                script_check: None,
                logs: Vec::new(),
            };
        }
    };
    check_plugin_source(effective_entry, source, opts)
}

fn copy_dir_for_check(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if matches!(name_s.as_ref(), ".git" | "target" | ".DS_Store") {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            copy_dir_for_check(&from, &to)?;
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Runs an external JS/ESM script inside an isolated QuickJS-NG sandbox with the full
/// `floatsuite.*` host API, temporary `data/` & `home/` directories, `assert` helpers,
/// and optional `"floatsuite:plugin"` / `globalThis.plugin` bindings.
pub fn run_plugin_script(opts: PluginScriptRunOptions) -> PluginScriptRunReport {
    let started = std::time::Instant::now();
    let captured_logs: Arc<Mutex<Vec<PluginLogEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = Arc::clone(&captured_logs);
    let log_sink: LogSink = Arc::new(move |_pid, level, message| {
        if let Ok(mut guard) = logs_ref.lock()
            && guard.len() < 400
        {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            let seq = (guard.len() as u64) + 1;
            guard.push(PluginLogEntry {
                seq,
                timestamp_ms: ts,
                level,
                message,
            });
        }
    });

    let resolved_plugin = match opts.plugin_dir.as_deref() {
        Some(dir) => match resolve_any_plugin_entry(dir) {
            Ok(pair) => Some(pair),
            Err(err) => {
                return PluginScriptRunReport {
                    ok: false,
                    plugin_id: None,
                    result: None,
                    error: Some(err),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    logs: Vec::new(),
                };
            }
        },
        None => None,
    };

    let state_store = PluginStateStore::new();
    let use_live = opts.allow_live_http || opts.allow_live_exec;
    state_store.set_mode(if use_live {
        PluginHostMode::Live
    } else {
        PluginHostMode::DryRun
    });
    if opts.allow_live_exec {
        let mut rcfg = state_store.runtime_config();
        rcfg.allow_exec = true;
        state_store.set_runtime_config(rcfg);
    }

    if !opts.test_http.is_empty() {
        let mocks = opts
            .test_http
            .iter()
            .map(|m| {
                let mut headers = Vec::new();
                for (k, v) in &m.headers {
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    headers.push((k.clone(), s));
                }
                DryRunHttpMock {
                    method: m.method.clone(),
                    url_pattern: m.url.clone(),
                    status: m.status.unwrap_or(200),
                    headers,
                    body: m.body.clone().unwrap_or_default(),
                }
            })
            .collect();
        state_store.set_dry_run_http_mocks(mocks);
    }
    if !opts.test_ai.is_empty() {
        let ai_mocks = opts
            .test_ai
            .iter()
            .map(|m| {
                let content = m.content.clone().or_else(|| {
                    m.json
                        .as_ref()
                        .and_then(|v| serde_json::to_string(v).ok())
                });
                let tool_calls = m
                    .tool_calls
                    .iter()
                    .map(|tc| DryRunAiToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments: tc.arguments.clone(),
                    })
                    .collect();
                DryRunAiMock {
                    model: m.model.clone(),
                    match_text: m.match_text.clone(),
                    content,
                    reasoning: m.reasoning.clone(),
                    tool_calls,
                    error: m.error.clone(),
                }
            })
            .collect();
        state_store.set_dry_run_ai_mocks(ai_mocks);
    }
    if !opts.test_browser.is_empty() {
        let b_mocks = opts
            .test_browser
            .iter()
            .map(|m| DryRunBrowserMock {
                url_pattern: m.url.clone(),
                status: m.status,
                final_url: m.final_url.clone(),
                title: m.title.clone(),
                content: m.content.clone(),
                html: m.html.clone(),
                network: m.network.clone(),
                screenshot_base64: m.screenshot_base64.clone(),
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_browser_mocks(b_mocks);
    }
    if !opts.test_exec.is_empty() {
        let e_mocks = opts
            .test_exec
            .iter()
            .map(|m| DryRunExecMock {
                program: m.program.clone(),
                match_text: m.match_text.clone(),
                code: m.code,
                stdout: m.stdout.clone(),
                stderr: m.stderr.clone(),
                timed_out: m.timed_out,
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_exec_mocks(e_mocks);
    }
    if !opts.test_ws.is_empty() {
        let ws_mocks = opts
            .test_ws
            .iter()
            .map(|m| DryRunWsMock {
                url_pattern: m.url.clone(),
                recv_messages: m.recv_messages.clone(),
                error: m.error.clone(),
            })
            .collect();
        state_store.set_dry_run_ws_mocks(ws_mocks);
    }
    if !opts.test_dialog.is_empty() {
        let d_mocks = opts
            .test_dialog
            .iter()
            .map(|m| {
                let kind = m.kind.as_deref().and_then(|s| {
                    match s.trim().to_ascii_lowercase().as_str() {
                        "openfile" | "open_file" => Some(crate::types::PluginDialogKind::OpenFile),
                        "openfiles" | "open_files" => {
                            Some(crate::types::PluginDialogKind::OpenFiles)
                        }
                        "openfolder" | "open_folder" => {
                            Some(crate::types::PluginDialogKind::OpenFolder)
                        }
                        "savefile" | "save_file" => Some(crate::types::PluginDialogKind::SaveFile),
                        _ => None,
                    }
                });
                DryRunDialogMock {
                    kind,
                    paths: m.paths.iter().map(PathBuf::from).collect(),
                }
            })
            .collect();
        state_store.set_dry_run_dialog_mocks(d_mocks);
    }

    state_store.set_clipboard_provider(Arc::new(MemoryClipboardProvider::default()));
    state_store.enable_sandbox_bundle_overlay();
    let dry_tasks = PluginTaskManager::new_dry_run(state_store.clone());
    state_store.attach_task_manager(Some(&dry_tasks));

    let _dry_data_tmp = tempfile::tempdir().ok();
    if let Some(tmp) = _dry_data_tmp.as_ref() {
        state_store.attach_workspace_data_dir(Some(tmp.path().to_path_buf()));
    }
    let _dry_home_tmp = tempfile::tempdir().ok();
    if let Some(home_tmp) = _dry_home_tmp.as_ref() {
        state_store.attach_plugin_home_dir(Some(home_tmp.path().to_path_buf()));
    }
    let _dry_ws_tmp = tempfile::tempdir().ok();
    if let Some(ws_tmp) = _dry_ws_tmp.as_ref() {
        state_store.set_workspace_root(Some(ws_tmp.path().to_path_buf()));
    }

    // Derive plugin_id from package.json `floatsuite.id` / `name` or directory stem.
    let plugin_id = resolved_plugin
        .as_ref()
        .map(|(dir, _)| infer_plugin_id_from_dir(dir))
        .unwrap_or_else(|| "sandbox-script".to_owned());

    if let Some((dir, _)) = resolved_plugin.as_ref() {
        state_store.set_bundle_root(&plugin_id, Some(dir.clone()));
    }

    let (result, error) = crate::quickjs::run_sandbox_script(
        &plugin_id,
        resolved_plugin.as_ref().map(|(d, _)| d.as_path()),
        resolved_plugin.as_ref().map(|(_, e)| e.as_path()),
        opts.script_path.as_deref(),
        &opts.script_source,
        &opts.initial_values,
        opts.timeout_ms.unwrap_or(15_000),
        log_sink,
        state_store,
    );

    PluginScriptRunReport {
        ok: error.is_none(),
        plugin_id: resolved_plugin.map(|_| plugin_id),
        result,
        error,
        elapsed_ms: started.elapsed().as_millis() as u64,
        logs: collect_logs(&captured_logs),
    }
}

fn infer_plugin_id_from_dir(dir: &Path) -> String {
    let pkg_path = dir.join("package.json");
    if let Ok(raw) = std::fs::read_to_string(&pkg_path)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        if let Some(id) = v
            .pointer("/floatsuite/id")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return id.to_owned();
        }
        if let Some(name) = v
            .get("name")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let stripped = name.rsplit('/').next().unwrap_or(name);
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    dir.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.strip_suffix(".plugin").unwrap_or(s))
        .filter(|s| !s.is_empty())
        .unwrap_or("sandbox-plugin")
        .to_owned()
}

fn flatten_headers(map: &HashMap<String, serde_json::Value>) -> Vec<(String, String)> {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut out = Vec::new();
    for k in keys {
        match &map[k] {
            serde_json::Value::String(s) => out.push((k.clone(), s.clone())),
            serde_json::Value::Array(arr) => {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        out.push((k.clone(), s.to_owned()));
                    } else if !v.is_null() {
                        out.push((k.clone(), v.to_string()));
                    }
                }
            }
            serde_json::Value::Null => {}
            other => out.push((k.clone(), other.to_string())),
        }
    }
    out
}

fn header_ci(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

fn build_request_input(req: &PluginCheckHttpRequest) -> RequestHookInput {
    let scheme = req
        .scheme
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https")
        .to_ascii_lowercase();
    let host = req
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("example.com")
        .to_owned();
    let port = req
        .port
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    let method = req
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let path = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_owned();
    let query = req.query.clone().unwrap_or_default();
    let headers = flatten_headers(&req.headers);
    let body_bytes: Vec<u8> = req.body.as_deref().unwrap_or("").as_bytes().to_vec();
    let content_type = header_ci(&headers, "content-type");
    let body_len = body_bytes.len();
    RequestHookInput {
        meta: RequestHookMeta {
            scheme,
            host,
            port,
            method,
            path,
            query,
            content_type,
            body_len,
        },
        headers,
        body: Arc::from(body_bytes),
    }
}

fn build_response_input(
    req: &RequestHookInput,
    resp: &PluginCheckHttpResponse,
) -> ResponseHookInput {
    let status = resp.status.unwrap_or(200);
    let reason = resp
        .reason
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "OK".to_owned());
    let resp_headers = flatten_headers(&resp.headers);
    let content_encoding = header_ci(&resp_headers, "content-encoding");
    let resp_body: Vec<u8> = resp.body.as_deref().unwrap_or("").as_bytes().to_vec();
    ResponseHookInput {
        req_meta: req.meta.clone(),
        req_headers: req.headers.clone(),
        req_body: Arc::clone(&req.body),
        status,
        reason,
        resp_headers,
        resp_body: Arc::from(resp_body),
        content_encoding,
    }
}

fn summarize_request_patch(patch: &RequestPatch) -> (bool, bool, Option<String>) {
    match patch {
        RequestPatch::Pass => (false, false, None),
        RequestPatch::Drop => (true, true, Some("dropped request".to_owned())),
        RequestPatch::Modify(m) => {
            let mut parts = Vec::new();
            if let Some(method) = &m.method {
                parts.push(format!("method={method}"));
            }
            if let Some(path) = &m.path {
                parts.push(format!("path={path}"));
            }
            if let Some(query) = &m.query {
                parts.push(format!("query={query}"));
            }
            if let Some(hdr) = &m.headers {
                match hdr {
                    HeaderEdit::FullReplace(list) => {
                        parts.push(format!("headers=full({})", list.len()));
                    }
                    HeaderEdit::Patch(ops) => {
                        parts.push(format!("headers=patch({})", ops.len()));
                    }
                }
            }
            if let Some(body) = &m.body {
                parts.push(format!("body={}B", body.len()));
            }
            (false, true, Some(parts.join(", ")))
        }
    }
}

fn summarize_response_patch(patch: &crate::types::ResponsePatch) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(status) = patch.status {
        parts.push(format!("status={status}"));
    }
    if let Some(hdr) = &patch.headers {
        match hdr {
            HeaderEdit::FullReplace(list) => parts.push(format!("headers=full({})", list.len())),
            HeaderEdit::Patch(ops) => parts.push(format!("headers=patch({})", ops.len())),
        }
    }
    if let Some(body) = &patch.body {
        parts.push(format!("body={}B", body.len()));
    }
    if !patch.tags.is_empty() {
        parts.push(format!("tags={:?}", patch.tags));
    }
    if patch.note.is_some() {
        parts.push("note=set".to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn summarize_page(page: &PluginUiPage) -> RenderCheckSummary {
    let mut node_count = 0usize;
    let mut table_row_counts = Vec::new();
    let mut open_overlays = Vec::new();
    for node in &page.body {
        walk_page_node(node, &mut node_count, &mut table_row_counts, &mut open_overlays);
    }
    RenderCheckSummary {
        ok: true,
        title: page.title.clone(),
        subtitle: page.subtitle.clone(),
        node_count,
        table_count: table_row_counts.len(),
        table_row_counts,
        open_overlays,
        error: None,
    }
}

fn collect_open_overlays_with_close_events(
    page: &PluginUiPage,
) -> Vec<(String, String, Option<String>)> {
    fn walk(node: &PluginUiNode, out: &mut Vec<(String, String, Option<String>)>) {
        match node {
            PluginUiNode::Drawer {
                id,
                open,
                close_event,
                body,
                footer,
                ..
            } => {
                if *open {
                    out.push((format!("drawer:{id}"), id.clone(), close_event.clone()));
                }
                for child in body.iter().chain(footer.iter()) {
                    walk(child, out);
                }
            }
            PluginUiNode::Dialog {
                id,
                open,
                close_event,
                body,
                footer,
                ..
            } => {
                if *open {
                    out.push((format!("dialog:{id}"), id.clone(), close_event.clone()));
                }
                for child in body.iter().chain(footer.iter()) {
                    walk(child, out);
                }
            }
            PluginUiNode::Column { children, .. }
            | PluginUiNode::Row { children, .. }
            | PluginUiNode::Flow { children, .. }
            | PluginUiNode::Grid { children, .. }
            | PluginUiNode::Card { children, .. }
            | PluginUiNode::Scroll { children, .. }
            | PluginUiNode::Container { children, .. }
            | PluginUiNode::Collapse { children, .. }
            | PluginUiNode::Popover { children, .. } => {
                for child in children {
                    walk(child, out);
                }
            }
            PluginUiNode::Split { first, second, .. } => {
                for child in first.iter().chain(second.iter()) {
                    walk(child, out);
                }
            }
            PluginUiNode::HoverCard {
                trigger, children, ..
            } => {
                for child in trigger.iter().chain(children.iter()) {
                    walk(child, out);
                }
            }
            PluginUiNode::Tabs { items, .. } => {
                for tab in items {
                    for child in &tab.children {
                        walk(child, out);
                    }
                }
            }
            PluginUiNode::Accordion { items, .. } => {
                for item in items {
                    for child in &item.children {
                        walk(child, out);
                    }
                }
            }
            PluginUiNode::Reorderable { items, .. } => {
                for item in items {
                    for child in &item.children {
                        walk(child, out);
                    }
                }
            }
            PluginUiNode::StateBound { node, .. } => walk(node, out),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for node in &page.body {
        walk(node, &mut out);
    }
    out
}

fn walk_page_node(
    node: &PluginUiNode,
    node_count: &mut usize,
    table_row_counts: &mut Vec<usize>,
    open_overlays: &mut Vec<String>,
) {
    *node_count += 1;
    match node {
        PluginUiNode::Column { children, .. }
        | PluginUiNode::Row { children, .. }
        | PluginUiNode::Flow { children, .. }
        | PluginUiNode::Grid { children, .. }
        | PluginUiNode::Card { children, .. }
        | PluginUiNode::Scroll { children, .. }
        | PluginUiNode::Container { children, .. }
        | PluginUiNode::Collapse { children, .. }
        | PluginUiNode::Popover { children, .. } => {
            for child in children {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
        }
        PluginUiNode::Split { first, second, .. } => {
            for child in first {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
            for child in second {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
        }
        PluginUiNode::HoverCard {
            trigger, children, ..
        } => {
            for child in trigger.iter().chain(children.iter()) {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
        }
        PluginUiNode::Dialog {
            id,
            open,
            body,
            footer,
            ..
        } => {
            if *open {
                open_overlays.push(format!("dialog:{id}"));
            }
            for child in body {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
            for child in footer {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
        }
        PluginUiNode::Drawer {
            id,
            open,
            body,
            footer,
            ..
        } => {
            if *open {
                open_overlays.push(format!("drawer:{id}"));
            }
            for child in body {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
            for child in footer {
                walk_page_node(child, node_count, table_row_counts, open_overlays);
            }
        }
        PluginUiNode::Tabs { items, .. } => {
            for tab in items {
                for child in &tab.children {
                    walk_page_node(child, node_count, table_row_counts, open_overlays);
                }
            }
        }
        PluginUiNode::Accordion { items, .. } => {
            for item in items {
                for child in &item.children {
                    walk_page_node(child, node_count, table_row_counts, open_overlays);
                }
            }
        }
        PluginUiNode::Reorderable { items, .. } => {
            for item in items {
                for child in &item.children {
                    walk_page_node(child, node_count, table_row_counts, open_overlays);
                }
            }
        }
        PluginUiNode::Kv { items } => {
            for item in items {
                if let crate::types::PluginUiCellValue::Nodes(nodes) = &item.value {
                    for child in nodes {
                        walk_page_node(child, node_count, table_row_counts, open_overlays);
                    }
                }
            }
        }
        PluginUiNode::Table { rows, .. } => {
            table_row_counts.push(rows.len());
            for row in rows {
                for cell in row.cells.values() {
                    if let crate::types::PluginUiCellValue::Nodes(nodes) = cell {
                        for child in nodes {
                            walk_page_node(child, node_count, table_row_counts, open_overlays);
                        }
                    }
                }
            }
        }
        PluginUiNode::StateBound { node, .. } => {
            *node_count -= 1;
            walk_page_node(node, node_count, table_row_counts, open_overlays);
        }
        _ => {}
    }
}

/// Static layout & Winc design audit executed automatically by `check_plugin` so AI agents catch
/// common visual/ergonomic bugs (crowded non-wrapping rows, split-in-centered, nested cards,
/// mis-aligned multi-column rows, excessive table widths) before shipping to the user.
fn analyze_plugin_ui_layout(page: &PluginUiPage, manifest_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let is_centered = matches!(page.layout, crate::types::PluginUiPageLayout::Centered);
    if let Some(title) = page.title.as_deref().map(str::trim)
        && !title.is_empty()
        && !manifest_name.trim().is_empty()
        && title.eq_ignore_ascii_case(manifest_name.trim())
    {
        out.push(
            "UI 提示: page.title 与插件名称重复（宿主顶部栏已展示插件名），建议省略 title 或仅保留简短 subtitle，避免重复占高度".to_owned(),
        );
    }

    let mut stat_count = 0usize;
    let mut warned_split_centered = false;
    let mut warned_nested_card = false;
    let mut warned_row_wrap = false;
    let mut warned_row_align = false;
    let mut warned_row_equal_cols = false;
    let mut warned_table_width = false;

    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: &PluginUiNode,
        is_centered: bool,
        inside_card: bool,
        stat_count: &mut usize,
        warned_split_centered: &mut bool,
        warned_nested_card: &mut bool,
        warned_row_wrap: &mut bool,
        warned_row_align: &mut bool,
        warned_row_equal_cols: &mut bool,
        warned_table_width: &mut bool,
        out: &mut Vec<String>,
    ) {
        match node {
            PluginUiNode::StateBound { node, .. } => walk(
                node,
                is_centered,
                inside_card,
                stat_count,
                warned_split_centered,
                warned_nested_card,
                warned_row_wrap,
                warned_row_align,
                warned_row_equal_cols,
                warned_table_width,
                out,
            ),
            PluginUiNode::Split { first, second, .. } => {
                if is_centered && !*warned_split_centered {
                    *warned_split_centered = true;
                    out.push(
                        "UI 布局警告: 在 layout='centered' 中使用 split 易产生双层滚动或高度受限，建议改为 ui.page({ layout: 'full', ... })".to_owned(),
                    );
                }
                for c in first.iter().chain(second.iter()) {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Card { children, .. } => {
                if inside_card && !*warned_nested_card {
                    *warned_nested_card = true;
                    out.push(
                        "UI 设计警告: 检测到 card 嵌套 card，易显得厚重老土；内层请改用 ui.col + ui.divider() 或无边框 ui.box".to_owned(),
                    );
                }
                for c in children {
                    walk(
                        c,
                        is_centered,
                        true,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Row {
                align,
                wrap,
                children,
                ..
            } => {
                if !*wrap && children.len() >= 6 && !*warned_row_wrap {
                    *warned_row_wrap = true;
                    out.push(format!(
                        "UI 布局警告: 水平 row 包含 {} 个子元素且未开启 wrap，窄屏或打开 AI 面板时极易挤压溢界，建议加 {{ wrap: true }} 或改用 ui.flow(...)",
                        children.len()
                    ));
                }
                let tall_child_count = children
                    .iter()
                    .filter(|c| {
                        matches!(
                            c,
                            PluginUiNode::Column { .. }
                                | PluginUiNode::Card { .. }
                                | PluginUiNode::Table { .. }
                                | PluginUiNode::Scroll { .. }
                                | PluginUiNode::Container {
                                    direction: crate::types::PluginUiBoxDirection::Column,
                                    ..
                                }
                        )
                    })
                    .count();
                if tall_child_count >= 2 {
                    if align.is_none() && !*warned_row_align {
                        *warned_row_align = true;
                        out.push(
                            "UI 布局警告: 水平 row 内放置了多个纵向栏位但未指定 align，默认垂直居中会导致短侧栏悬空在中间；请传 { align: 'start' } 或改用 ui.split(left, right, { size: 220 })".to_owned(),
                        );
                    }
                    let unsized_cols = children
                        .iter()
                        .filter(|c| {
                            matches!(c, PluginUiNode::Column { .. } | PluginUiNode::Card { .. })
                        })
                        .count();
                    if unsized_cols >= 2 && !*warned_row_equal_cols {
                        *warned_row_equal_cols = true;
                        out.push(
                            "UI 布局建议: 水平 row 内并排多个 ui.col/ui.card 会按 50/50 均分宽度（侧栏会过宽）；左右主从或导航+表单请改用 ui.split(left, right, { size: 200 }) 或给侧栏使用 ui.box(..., { width: 200 })".to_owned(),
                        );
                    }
                }
                for c in children {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Table { columns, .. } => {
                let total_w: f32 = columns.iter().filter_map(|c| c.width).sum();
                if total_w > 1100.0 && !*warned_table_width {
                    *warned_table_width = true;
                    out.push(format!(
                        "UI 布局警告: 表格固定列宽总和达 {:.0}px（>1100px），窄窗口下易被挤压，建议精简列宽并留出 1 列不设 width 自适应",
                        total_w
                    ));
                }
            }
            PluginUiNode::Stat { .. } => {
                *stat_count += 1;
            }
            PluginUiNode::Column { children, .. }
            | PluginUiNode::Flow { children, .. }
            | PluginUiNode::Grid { children, .. }
            | PluginUiNode::Scroll { children, .. }
            | PluginUiNode::Container { children, .. }
            | PluginUiNode::Collapse { children, .. } => {
                for c in children {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Tabs { items, .. } => {
                for it in items {
                    for c in &it.children {
                        walk(
                            c,
                            is_centered,
                            inside_card,
                            stat_count,
                            warned_split_centered,
                            warned_nested_card,
                            warned_row_wrap,
                            warned_row_align,
                            warned_row_equal_cols,
                            warned_table_width,
                            out,
                        );
                    }
                }
            }
            PluginUiNode::Dialog {
                width,
                body,
                footer,
                ..
            } => {
                let dlg_w = width.unwrap_or(520.0);
                fn inspect_dialog_body(node: &PluginUiNode, dlg_w: f32, out: &mut Vec<String>) {
                    match node {
                        PluginUiNode::StateBound { node, .. } => {
                            inspect_dialog_body(node, dlg_w, out);
                        }
                        PluginUiNode::Scroll {
                            height,
                            max_height,
                            children,
                        } => {
                            if height.is_some() && max_height.is_none() {
                                let msg = "UI 布局提示: ui.dialog 内部正文区已自带最大 85vh 自动滚动，无需再包固定 height 的 ui.scroll（如需局部滚动请改用 { maxHeight }）".to_owned();
                                if !out.contains(&msg) {
                                    out.push(msg);
                                }
                            }
                            for c in children {
                                inspect_dialog_body(c, dlg_w, out);
                            }
                        }
                        PluginUiNode::Grid { cols, children, .. } => {
                            let c_num = (*cols).clamp(1, 6) as f32;
                            if c_num >= 3.0 && dlg_w < 560.0 {
                                let msg = format!(
                                    "UI 布局警告: 宽度 {:.0}px 的 ui.dialog 内使用了 {}-列 ui.grid，单列过窄易挤压；建议放宽 dialog.width (>= 620) 或减少列数",
                                    dlg_w, *cols
                                );
                                if !out.contains(&msg) {
                                    out.push(msg);
                                }
                            }
                            let col_budget = ((dlg_w - 48.0) / c_num).max(80.0);
                            for ch in children {
                                if let PluginUiNode::NumberInput {
                                    width: Some(w), ..
                                } = ch
                                    && *w > col_budget + 8.0
                                {
                                    let msg = format!(
                                        "UI 布局警告: ui.grid({}) 内 numberInput 指定了 width={:.0}px，超过单列预算约 {:.0}px，建议省略 width 让其自适应列宽",
                                        *cols, w, col_budget
                                    );
                                    if !out.contains(&msg) {
                                        out.push(msg);
                                    }
                                }
                                inspect_dialog_body(ch, dlg_w, out);
                            }
                        }
                        PluginUiNode::Collapse {
                            subtitle, children, ..
                        } => {
                            if let Some(sub) = subtitle.as_deref()
                                && sub.chars().count() > 40
                            {
                                let msg = "UI 布局提示: ui.collapse 的 subtitle 超过 40 字，窄弹窗下会自动省略号截断，建议保持简短".to_owned();
                                if !out.contains(&msg) {
                                    out.push(msg);
                                }
                            }
                            for c in children {
                                inspect_dialog_body(c, dlg_w, out);
                            }
                        }
                        PluginUiNode::Row { children, .. }
                        | PluginUiNode::Column { children, .. }
                        | PluginUiNode::Flow { children, .. }
                        | PluginUiNode::Card { children, .. }
                        | PluginUiNode::Container { children, .. } => {
                            for c in children {
                                inspect_dialog_body(c, dlg_w, out);
                            }
                        }
                        _ => {}
                    }
                }
                for c in body {
                    inspect_dialog_body(c, dlg_w, out);
                }
                if dlg_w < 420.0 {
                    let footer_has_spacer = footer.iter().any(|n| match n {
                        PluginUiNode::Spacer => true,
                        PluginUiNode::Row { children, .. } => {
                            children.iter().any(|c| matches!(c, PluginUiNode::Spacer))
                        }
                        _ => false,
                    });
                    if footer_has_spacer {
                        let msg = "UI 布局提示: 窄弹窗 (width < 420) 的 footer 中使用 ui.spacer() 易导致按钮空间紧张，建议直接省略 spacer 使用默认右对齐".to_owned();
                        if !out.contains(&msg) {
                            out.push(msg);
                        }
                    }
                }
                for c in body.iter().chain(footer.iter()) {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Drawer { body, footer, .. } => {
                for c in body.iter().chain(footer.iter()) {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Popover { children, .. } => {
                for c in children {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::HoverCard {
                trigger, children, ..
            } => {
                for c in trigger.iter().chain(children.iter()) {
                    walk(
                        c,
                        is_centered,
                        inside_card,
                        stat_count,
                        warned_split_centered,
                        warned_nested_card,
                        warned_row_wrap,
                        warned_row_align,
                        warned_row_equal_cols,
                        warned_table_width,
                        out,
                    );
                }
            }
            PluginUiNode::Accordion { items, .. } => {
                for it in items {
                    for c in &it.children {
                        walk(
                            c,
                            is_centered,
                            inside_card,
                            stat_count,
                            warned_split_centered,
                            warned_nested_card,
                            warned_row_wrap,
                            warned_row_align,
                            warned_row_equal_cols,
                            warned_table_width,
                            out,
                        );
                    }
                }
            }
            PluginUiNode::Reorderable { items, .. } => {
                for it in items {
                    for c in &it.children {
                        walk(
                            c,
                            is_centered,
                            inside_card,
                            stat_count,
                            warned_split_centered,
                            warned_nested_card,
                            warned_row_wrap,
                            warned_row_align,
                            warned_row_equal_cols,
                            warned_table_width,
                            out,
                        );
                    }
                }
            }
            _ => {}
        }
    }

    for node in &page.body {
        walk(
            node,
            is_centered,
            false,
            &mut stat_count,
            &mut warned_split_centered,
            &mut warned_nested_card,
            &mut warned_row_wrap,
            &mut warned_row_align,
            &mut warned_row_equal_cols,
            &mut warned_table_width,
            &mut out,
        );
    }
    if stat_count > 5 {
        out.push(format!(
            "UI 设计建议: 单页使用了 {stat_count} 个 stat 指标卡，建议精简为 2–4 个核心指标或改为顶部紧凑徽标摘要行"
        ));
    }
    if has_overlay_inside_tabs_or_scroll(page) {
        out.push(
            "UI 布局警告: ui.drawer / ui.dialog 不应嵌套在 ui.tabs 或 ui.scroll 子层中，请将其常驻在 ui.page.body 顶层并以固定 id + open 布尔值控制显隐".to_owned(),
        );
    }
    out
}

fn has_overlay_inside_tabs_or_scroll(page: &PluginUiPage) -> bool {
    fn walk(node: &PluginUiNode, inside_risky_parent: bool) -> bool {
        match node {
            PluginUiNode::StateBound { node, .. } => walk(node, inside_risky_parent),
            PluginUiNode::Drawer { body, footer, .. }
            | PluginUiNode::Dialog { body, footer, .. } => {
                inside_risky_parent || body.iter().chain(footer.iter()).any(|c| walk(c, false))
            }
            PluginUiNode::Scroll { children, .. } => children.iter().any(|c| walk(c, true)),
            PluginUiNode::Tabs { items, .. } => items
                .iter()
                .any(|it| it.children.iter().any(|c| walk(c, true))),
            PluginUiNode::Column { children, .. }
            | PluginUiNode::Row { children, .. }
            | PluginUiNode::Flow { children, .. }
            | PluginUiNode::Grid { children, .. }
            | PluginUiNode::Card { children, .. }
            | PluginUiNode::Container { children, .. }
            | PluginUiNode::Collapse { children, .. }
            | PluginUiNode::Popover { children, .. } => {
                children.iter().any(|c| walk(c, inside_risky_parent))
            }
            PluginUiNode::Split { first, second, .. } => first
                .iter()
                .chain(second.iter())
                .any(|c| walk(c, inside_risky_parent)),
            PluginUiNode::HoverCard {
                trigger, children, ..
            } => trigger
                .iter()
                .chain(children.iter())
                .any(|c| walk(c, inside_risky_parent)),
            PluginUiNode::Accordion { items, .. } => items
                .iter()
                .any(|it| it.children.iter().any(|c| walk(c, inside_risky_parent))),
            PluginUiNode::Reorderable { items, .. } => items
                .iter()
                .any(|it| it.children.iter().any(|c| walk(c, inside_risky_parent))),
            _ => false,
        }
    }
    page.body.iter().any(|n| walk(n, false))
}

fn has_interactive_controls(page: &PluginUiPage) -> bool {
    fn check(node: &PluginUiNode) -> bool {
        match node {
            PluginUiNode::StateBound { node, .. } => match node.as_ref() {
                PluginUiNode::Select { event, .. } | PluginUiNode::Segmented { event, .. } => {
                    event.is_some()
                }
                other => check(other),
            },
            PluginUiNode::Button { .. } => true,
            PluginUiNode::Link { event, .. } | PluginUiNode::Stat { event, .. } => {
                event.is_some()
            }
            PluginUiNode::Input {
                state_key,
                submit_event,
                change_event,
                ..
            } => state_key.is_none() || submit_event.is_some() || change_event.is_some(),
            PluginUiNode::Select { .. } | PluginUiNode::Segmented { .. } => true,
            PluginUiNode::Switch {
                state_key, event, ..
            }
            | PluginUiNode::Checkbox {
                state_key, event, ..
            }
            | PluginUiNode::Slider {
                state_key, event, ..
            }
            | PluginUiNode::RadioGroup {
                state_key, event, ..
            }
            | PluginUiNode::NumberInput {
                state_key, event, ..
            }
            | PluginUiNode::Combobox {
                state_key, event, ..
            }
            | PluginUiNode::ToggleGroup {
                state_key, event, ..
            }
            | PluginUiNode::RangeSlider {
                state_key, event, ..
            }
            | PluginUiNode::DatePicker {
                state_key, event, ..
            }
            | PluginUiNode::TimeInput {
                state_key, event, ..
            }
            | PluginUiNode::ColorPicker {
                state_key, event, ..
            }
            | PluginUiNode::Pagination {
                state_key, event, ..
            }
            | PluginUiNode::Reorderable {
                state_key, event, ..
            } => state_key.is_none() || event.is_some(),
            PluginUiNode::Dropdown { .. } => true,
            PluginUiNode::Breadcrumb { items, event, .. } => {
                event.is_some() || items.iter().any(|i| i.event.is_some())
            }
            PluginUiNode::Accordion {
                items,
                event,
                state_key,
                ..
            } => event.is_some() && state_key.is_none() || items.iter().any(|it| it.children.iter().any(check)),
            PluginUiNode::Popover { children, .. } => children.iter().any(check),
            PluginUiNode::HoverCard {
                trigger, children, ..
            } => trigger.iter().any(check) || children.iter().any(check),
            PluginUiNode::Tree { select_event, .. } => select_event.is_some(),
            PluginUiNode::BarChart { items, .. } => items.iter().any(|i| i.event.is_some()),
            PluginUiNode::Dialog {
                close_event,
                body,
                footer,
                ..
            }
            | PluginUiNode::Drawer {
                close_event,
                body,
                footer,
                ..
            } => {
                close_event.is_some() || body.iter().any(check) || footer.iter().any(check)
            }
            PluginUiNode::Table {
                rows,
                select_event,
                double_click_event,
                sort_event,
                ..
            } => {
                select_event.is_some()
                    || double_click_event.is_some()
                    || sort_event.is_some()
                    || rows.iter().any(|r| {
                        r.action.is_some()
                            || !r.context_menu.is_empty()
                            || r.cells.values().any(|c| match c {
                                crate::types::PluginUiCellValue::Nodes(nodes) => {
                                    nodes.iter().any(check)
                                }
                                crate::types::PluginUiCellValue::Text(_) => false,
                            })
                    })
            }
            PluginUiNode::Kv { items } => items.iter().any(|it| match &it.value {
                crate::types::PluginUiCellValue::Nodes(nodes) => nodes.iter().any(check),
                crate::types::PluginUiCellValue::Text(_) => false,
            }),
            PluginUiNode::Card {
                children,
                context_menu,
                event,
                ..
            }
            | PluginUiNode::Container {
                children,
                context_menu,
                event,
                ..
            } => event.is_some() || !context_menu.is_empty() || children.iter().any(check),
            PluginUiNode::Code { context_menu, .. }
            | PluginUiNode::HttpView { context_menu, .. } => !context_menu.is_empty(),
            PluginUiNode::Column { children, .. }
            | PluginUiNode::Row { children, .. }
            | PluginUiNode::Flow { children, .. }
            | PluginUiNode::Grid { children, .. }
            | PluginUiNode::Scroll { children, .. }
            | PluginUiNode::Collapse { children, .. } => children.iter().any(check),
            PluginUiNode::Split { first, second, .. } => {
                first.iter().any(check) || second.iter().any(check)
            }
            PluginUiNode::Tabs {
                items,
                event,
                state_key,
                ..
            } => {
                (event.is_some() || state_key.is_none())
                    && (event.is_some() || items.iter().any(|t| t.children.iter().any(check)))
            }
            _ => false,
        }
    }
    page.body.iter().any(check)
}

fn collect_menu_event_ids(items: &[crate::types::PluginUiMenuItem], out: &mut Vec<String>) {
    for item in items {
        if item.children.is_empty() {
            let id = item.id.trim();
            if !id.is_empty() && !out.iter().any(|e| e == id) {
                out.push(id.to_owned());
            }
        } else {
            collect_menu_event_ids(&item.children, out);
        }
    }
}

fn collect_bound_event_ids(page: &PluginUiPage) -> Vec<String> {
    fn push_opt(opt: &Option<String>, out: &mut Vec<String>) {
        if let Some(s) = opt.as_deref().map(str::trim)
            && !s.is_empty()
            && !out.iter().any(|e| e == s)
        {
            out.push(s.to_owned());
        }
    }
    fn walk(node: &PluginUiNode, out: &mut Vec<String>) {
        match node {
            PluginUiNode::StateBound { node, .. } => walk(node, out),
            PluginUiNode::Button { id, event, .. } => {
                let eid = event.as_deref().unwrap_or(id.as_str()).trim();
                if !eid.is_empty() && !out.iter().any(|e| e == eid) {
                    out.push(eid.to_owned());
                }
            }
            PluginUiNode::Link { event, .. } | PluginUiNode::Stat { event, .. } => {
                push_opt(event, out);
            }
            PluginUiNode::Input {
                submit_event,
                change_event,
                ..
            } => {
                push_opt(submit_event, out);
                push_opt(change_event, out);
            }
            PluginUiNode::Switch { event, .. }
            | PluginUiNode::Checkbox { event, .. }
            | PluginUiNode::Slider { event, .. }
            | PluginUiNode::RadioGroup { event, .. }
            | PluginUiNode::Select { event, .. }
            | PluginUiNode::Segmented { event, .. }
            | PluginUiNode::NumberInput { event, .. }
            | PluginUiNode::Combobox { event, .. }
            | PluginUiNode::ToggleGroup { event, .. }
            | PluginUiNode::RangeSlider { event, .. }
            | PluginUiNode::DatePicker { event, .. }
            | PluginUiNode::TimeInput { event, .. }
            | PluginUiNode::ColorPicker { event, .. }
            | PluginUiNode::Pagination { event, .. } => {
                push_opt(event, out);
            }
            PluginUiNode::Dropdown { items, .. } => {
                collect_menu_event_ids(items, out);
            }
            PluginUiNode::Breadcrumb { items, event, .. } => {
                push_opt(event, out);
                for it in items {
                    push_opt(&it.event, out);
                }
            }
            PluginUiNode::Tree { select_event, .. } => {
                push_opt(select_event, out);
            }
            PluginUiNode::BarChart { items, .. } => {
                for it in items {
                    push_opt(&it.event, out);
                }
            }
            PluginUiNode::Dialog {
                close_event,
                body,
                footer,
                ..
            }
            | PluginUiNode::Drawer {
                close_event,
                body,
                footer,
                ..
            } => {
                push_opt(close_event, out);
                for c in body.iter().chain(footer.iter()) {
                    walk(c, out);
                }
            }
            PluginUiNode::Table {
                rows,
                select_event,
                double_click_event,
                sort_event,
                ..
            } => {
                push_opt(select_event, out);
                push_opt(double_click_event, out);
                push_opt(sort_event, out);
                for r in rows {
                    for act in r.all_actions() {
                        let aid = act.id.trim();
                        if !aid.is_empty() && !out.iter().any(|e| e == aid) {
                            out.push(aid.to_owned());
                        }
                    }
                    collect_menu_event_ids(&r.context_menu, out);
                    for cell in r.cells.values() {
                        if let crate::types::PluginUiCellValue::Nodes(nodes) = cell {
                            for c in nodes {
                                walk(c, out);
                            }
                        }
                    }
                }
            }
            PluginUiNode::Kv { items } => {
                for it in items {
                    if let crate::types::PluginUiCellValue::Nodes(nodes) = &it.value {
                        for c in nodes {
                            walk(c, out);
                        }
                    }
                }
            }
            PluginUiNode::Card {
                children,
                context_menu,
                event,
                ..
            }
            | PluginUiNode::Container {
                children,
                context_menu,
                event,
                ..
            } => {
                push_opt(event, out);
                collect_menu_event_ids(context_menu, out);
                for c in children {
                    walk(c, out);
                }
            }
            PluginUiNode::Code { context_menu, .. }
            | PluginUiNode::HttpView { context_menu, .. } => {
                collect_menu_event_ids(context_menu, out);
            }
            PluginUiNode::Column { children, .. }
            | PluginUiNode::Row { children, .. }
            | PluginUiNode::Flow { children, .. }
            | PluginUiNode::Grid { children, .. }
            | PluginUiNode::Scroll { children, .. }
            | PluginUiNode::Collapse { children, .. }
            | PluginUiNode::Popover { children, .. } => {
                for c in children {
                    walk(c, out);
                }
            }
            PluginUiNode::Split { first, second, .. } => {
                for c in first.iter().chain(second.iter()) {
                    walk(c, out);
                }
            }
            PluginUiNode::HoverCard {
                trigger, children, ..
            } => {
                for c in trigger.iter().chain(children.iter()) {
                    walk(c, out);
                }
            }
            PluginUiNode::Tabs { items, event, .. } => {
                push_opt(event, out);
                for tab in items {
                    for c in &tab.children {
                        walk(c, out);
                    }
                }
            }
            PluginUiNode::Accordion { items, event, .. } => {
                push_opt(event, out);
                for it in items {
                    for c in &it.children {
                        walk(c, out);
                    }
                }
            }
            PluginUiNode::Reorderable { items, event, .. } => {
                push_opt(event, out);
                for it in items {
                    for c in &it.children {
                        walk(c, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for node in &page.body {
        walk(node, &mut out);
    }
    out
}

fn strip_js_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_quote: Option<u8> = None;
    let mut in_line = false;
    let mut in_block = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line {
            if b == b'\n' {
                in_line = false;
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if in_block {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                if b == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_quote {
            if b == b'\\' && i + 1 < bytes.len() {
                let esc_len = src[i + 1..].chars().next().map_or(0, char::len_utf8);
                let ch_end = i + 1 + esc_len;
                out.push_str(&src[i..ch_end]);
                i = ch_end;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            let ch = src[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                in_line = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'*' {
                in_block = true;
                i += 2;
                continue;
            }
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            in_quote = Some(b);
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn collect_plugin_js_corpus(entry_source: &str, bundle_dir: Option<&std::path::Path>) -> String {
    let mut combined = String::with_capacity(entry_source.len() + 4096);
    combined.push_str(&strip_js_comments(entry_source));
    let Some(dir) = bundle_dir else {
        return combined;
    };
    let mut stack = vec![dir.to_path_buf()];
    let mut files_read = 0usize;
    let mut bytes_read = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            if files_read >= 32 || bytes_read >= 512 * 1024 {
                break;
            }
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !matches!(name.as_str(), "node_modules" | "data" | ".git") {
                    stack.push(p);
                }
            } else if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("js" | "mjs" | "cjs")
            ) && let Ok(text) = std::fs::read_to_string(&p)
            {
                if text == entry_source {
                    continue;
                }
                bytes_read += text.len();
                files_read += 1;
                combined.push('\n');
                combined.push_str(&strip_js_comments(&text));
            }
        }
    }
    combined
}

fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn count_whole_word(haystack: &str, word: &str) -> usize {
    if word.is_empty() {
        return 0;
    }
    let hb = haystack.as_bytes();
    let mut count = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = haystack[pos..].find(word) {
        let start = pos + rel;
        let end = start + word.len();
        let left_ok = start == 0 || !is_js_ident_byte(hb[start - 1]);
        let right_ok = end == hb.len() || !is_js_ident_byte(hb[end]);
        if left_ok && right_ok {
            count += 1;
        }
        pos = end;
    }
    count
}

fn is_event_id_wired_in_js(corpus: &str, event_id: &str) -> bool {
    let double_q = format!("\"{event_id}\"");
    let single_q = format!("'{event_id}'");
    let backtick_q = format!("`{event_id}`");
    let mut direct_hits = corpus.matches(&double_q).count()
        + corpus.matches(&single_q).count()
        + corpus.matches(&backtick_q).count();

    // Dispatch-table property key or shorthand method: `evt_name:` or `evt_name(`
    if event_id.bytes().all(is_js_ident_byte) {
        let key_colon = format!("{event_id}:");
        let hb = corpus.as_bytes();
        let mut pos = 0usize;
        while let Some(rel) = corpus[pos..].find(&key_colon) {
            let start = pos + rel;
            let left_ok = start == 0 || !is_js_ident_byte(hb[start - 1]);
            if left_ok {
                direct_hits += 1;
            }
            pos = start + key_colon.len();
        }
    }
    if direct_hits >= 2 {
        return true;
    }

    // Constant alias pattern:
    // - `const EVT_SAVE = "save_cfg"` (literal appears once, const ident used >= 3x total)
    // - `const EVENTS = { SAVE: "save_cfg" }` (accessed via `.SAVE` elsewhere, never DSL prop keys like `event:`)
    if direct_hits == 1 {
        let needle = if corpus.contains(&double_q) {
            &double_q
        } else if corpus.contains(&single_q) {
            &single_q
        } else {
            &backtick_q
        };
        if let Some(pos) = corpus.find(needle) {
            let line_start = corpus[..pos].rfind('\n').map_or(0, |i| i + 1);
            let before = corpus[line_start..pos].trim_end();
            if let Some(lhs) = before.strip_suffix('=') {
                let ident: String = lhs
                    .trim_end()
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                if !ident.is_empty() && count_whole_word(corpus, &ident) >= 3 {
                    return true;
                }
            } else if let Some(lhs) = before.strip_suffix(':') {
                let ident: String = lhs
                    .trim_end()
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let is_dsl_prop = matches!(
                    ident.as_str(),
                    "id" | "event"
                        | "closeEvent"
                        | "selectEvent"
                        | "changeEvent"
                        | "submitEvent"
                        | "sortEvent"
                        | "doubleClickEvent"
                        | "action"
                );
                if !ident.is_empty()
                    && !is_dsl_prop
                    && corpus.contains(&format!(".{ident}"))
                    && count_whole_word(corpus, &ident) >= 3
                {
                    return true;
                }
            }
        }
    }

    // Dynamic prefix dispatch (e.g. `del:42` matched by `eventId.startsWith("del:")` or `` `del:${id}` ``)
    for (idx, ch) in event_id.char_indices() {
        if matches!(ch, ':' | '-' | '_' | '.' | '/') && idx >= 1 {
            let prefix = &event_id[..idx + ch.len_utf8()];
            let p_dq = format!("\"{prefix}\"");
            let p_sq = format!("'{prefix}'");
            let p_bt = format!("`{prefix}");
            let p_re = format!("/^{prefix}");
            let hits = corpus.matches(&p_dq).count()
                + corpus.matches(&p_sq).count()
                + corpus.matches(&p_bt).count()
                + corpus.matches(&p_re).count();
            if hits >= 2 {
                return true;
            }
            if hits == 1
                && (corpus.contains(&format!("startsWith({p_dq})"))
                    || corpus.contains(&format!("startsWith({p_sq})"))
                    || corpus.contains(&p_re))
            {
                return true;
            }
        }
    }

    false
}

/// Scans bound event IDs in `page` against the plugin's JS sources and warns when an event ID
/// appears to have no handler reference (catching typos and forgotten `onEvent` branches).
fn analyze_unwired_ui_events(
    page: &PluginUiPage,
    entry_source: &str,
    bundle_dir: Option<&std::path::Path>,
) -> Vec<String> {
    let event_ids = collect_bound_event_ids(page);
    if event_ids.is_empty() {
        return Vec::new();
    }
    let corpus = collect_plugin_js_corpus(entry_source, bundle_dir);
    let unwired: Vec<String> = event_ids
        .into_iter()
        .filter(|eid| !is_event_id_wired_in_js(&corpus, eid))
        .collect();
    if unwired.is_empty() {
        return Vec::new();
    }
    let preview: Vec<&str> = unwired.iter().take(8).map(String::as_str).collect();
    let suffix = if unwired.len() > 8 {
        format!(" 等共 {} 个", unwired.len())
    } else {
        String::new()
    };
    vec![format!(
        "疑似未接线事件: [{}]{} 仅在 UI 声明中出现，未在 onEvent/处理表中找到匹配分支或前缀分发，请确认是否漏接线或拼写错误",
        preview.join(", "),
        suffix
    )]
}

fn snapshot_logs(logs: &Arc<Mutex<Vec<PluginLogEntry>>>) -> Vec<PluginLogEntry> {
    logs.lock().map(|g| g.clone()).unwrap_or_default()
}

fn collect_logs(logs: &Arc<Mutex<Vec<PluginLogEntry>>>) -> Vec<PluginLogEntry> {
    snapshot_logs(logs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_plugin_catches_render_sequence_cells_with_json_excerpt() {
        let src = r#"
export const manifest = {
  id: "bad-cells",
  name: "Bad Cells",
  version: "1.0.0",
  scopes: ["*"]
};
export function render(ctx) {
  return {
    title: "Test",
    body: [{
      type: "table",
      columns: [{ key: "host", title: "Host" }],
      rows: [{ id: "1", cells: ["example.com"] }]
    }]
  };
}
"#;
        let report = check_plugin_source(
            PathBuf::from("bad-cells.plugin"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(!report.ok);
        assert_eq!(report.stage_failed.as_deref(), Some("render"));
        let err = report.errors.join("\n");
        assert!(err.contains("expected a map"), "err={err}");
        assert!(err.contains("<<<"), "should include JSON column excerpt: {err}");
        assert!(err.contains("cells"), "excerpt should show offending field: {err}");
    }

    #[test]
    fn check_plugin_catches_post_hook_render_bug_when_records_populate_table() {
        let src = r#"
export const manifest = {
  id: "shiro-bad-cells",
  name: "Shiro Bad Cells",
  version: "1.0.0",
  scopes: ["*"],
  methods: ["GET"]
};
export function onResponse(req, res) {
  floatsuite.data.appendJsonl("hits.jsonl", { id: 1, host: req.host, path: req.path, summary: "found" });
}
export function render(ctx) {
  const rows = floatsuite.data.readJsonl("hits.jsonl", { limit: 20 });
  return {
    title: "Hits",
    body: [{
      type: "table",
      columns: [{ key: "host", title: "Host" }],
      rows: rows.map(r => ({ id: r.id, cells: [r.host] }))
    }]
  };
}
"#;
        let report = check_plugin_source(
            PathBuf::from("shiro-bad-cells.plugin"),
            src.to_owned(),
            PluginCheckOptions {
                test_request: Some(PluginCheckHttpRequest {
                    host: Some("target.local".to_owned()),
                    method: Some("GET".to_owned()),
                    path: Some("/login".to_owned()),
                    ..Default::default()
                }),
                test_response: Some(PluginCheckHttpResponse {
                    status: Some(200),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        // Empty-state render passes (0 rows), but post-hook render FAILS because cells is an array!
        assert!(report.render_check.as_ref().is_some_and(|r| r.ok));
        assert!(!report.ok);
        assert_eq!(report.stage_failed.as_deref(), Some("render"));
        assert!(
            report
                .post_hook_render_check
                .as_ref()
                .is_some_and(|r| !r.ok)
        );
        assert!(
            report.errors.join("\n").contains("expected a map"),
            "errors={:?}",
            report.errors
        );

        // Meanwhile, SDK v2 lenient serde accepts numeric TableRow.id and numeric/bool cells!
        let lenient_src = r#"
export const manifest = {
  id: "lenient-row-ok",
  name: "Lenient Row OK",
  version: "1.0.0",
  scopes: ["*"],
  methods: ["GET"]
};
export function onResponse(req, res) {
  floatsuite.data.appendJsonl("hits.jsonl", { id: 1, host: req.host, path: req.path, summary: "found" });
}
export function render(ctx) {
  const rows = floatsuite.data.readJsonl("hits.jsonl", { limit: 20 });
  return {
    title: "Hits",
    body: [{
      type: "table",
      columns: [{ key: "host", title: "Host" }, { key: "status", title: "Status" }],
      rows: rows.map(r => ({ id: r.id, cells: { host: r.host, status: 200 } }))
    }]
  };
}
"#;
        let lenient_report = check_plugin_source(
            PathBuf::from("lenient-row-ok.plugin"),
            lenient_src.to_owned(),
            PluginCheckOptions {
                test_request: Some(PluginCheckHttpRequest {
                    host: Some("target.local".to_owned()),
                    method: Some("GET".to_owned()),
                    path: Some("/login".to_owned()),
                    ..Default::default()
                }),
                test_response: Some(PluginCheckHttpResponse {
                    status: Some(200),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(
            lenient_report.ok,
            "numeric TableRow.id & cells should pass lenient serde: {:?}",
            lenient_report.errors
        );
    }

    #[test]
    fn check_plugin_passes_full_db_hooks_render_and_event_in_isolated_sandbox() {
        let src = r#"
export const manifest = {
  id: "full-ok",
  name: "Full OK",
  version: "1.0.0",
  scopes: ["*"],
  methods: ["GET"]
};
function getDb() {
  return floatsuite.data.sqlite("hosts.db");
}
export function onRequest(req) {
  const db = getDb();
  db.exec("CREATE TABLE IF NOT EXISTS hosts (host TEXT PRIMARY KEY, hits INTEGER NOT NULL)");
  db.exec("INSERT INTO hosts(host, hits) VALUES (?, 1) ON CONFLICT(host) DO UPDATE SET hits = hits + 1", [req.host]);
  fs.log.info("seen " + req.host);
  return { headers: { "X-Probe": "1" } };
}
export function onResponse(req, res) {
  return { tags: ["checked"], note: "ok" };
}
export function render(ctx) {
  const db = getDb();
  const hasTbl = db.tables().includes("hosts");
  const rows = hasTbl ? db.query("SELECT host, hits FROM hosts ORDER BY hits DESC") : [];
  return {
    title: "Full OK",
    body: [
      { type: "button", id: "ping", label: "Ping" },
      {
        type: "table",
        columns: [{ key: "host", title: "Host" }, { key: "hits", title: "Hits" }],
        rows: rows.map(r => ({ id: String(r.host), cells: { host: String(r.host), hits: String(r.hits) } }))
      }
    ]
  };
}
export function onEvent(eventId) {
  if (eventId === "ping") return { notify: "pong" };
}
"#;
        let report = check_plugin_source(
            PathBuf::from("full-ok.plugin"),
            src.to_owned(),
            PluginCheckOptions {
                test_request: Some(PluginCheckHttpRequest {
                    host: Some("demo.test".to_owned()),
                    method: Some("GET".to_owned()),
                    path: Some("/".to_owned()),
                    ..Default::default()
                }),
                test_response: Some(PluginCheckHttpResponse {
                    status: Some(200),
                    ..Default::default()
                }),
                test_event: Some(PluginCheckEvent {
                    event_id: "ping".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(report.ok, "expected ok report, got: {report:?}");
        assert!(report.request_check.as_ref().is_some_and(|r| r.ok && r.modified && r.matched_scope));
        assert!(report.response_check.as_ref().is_some_and(|r| r.ok && r.tags == vec!["checked"]));
        assert_eq!(
            report.post_hook_render_check.as_ref().map(|r| r.table_row_counts.clone()),
            Some(vec![1])
        );
        assert_eq!(
            report.event_check.as_ref().and_then(|e| e.notify.as_deref()),
            Some("pong")
        );
        assert!(report.logs.iter().any(|l| l.message == "seen demo.test"));
    }

    #[test]
    fn check_plugin_validates_free_layout_context_menus_and_cross_module_effects() {
        let src = r#"
export const manifest = {
  id: "free-layout",
  name: "Free Layout",
  version: "1.0.0",
  scopes: ["*"]
};
export function render(ctx) {
  return {
    title: "Workbench",
    layout: "full",
    padding: 8,
    body: [
      {
        type: "split",
        id: "main-split",
        direction: "vertical",
        size: 260,
        first: [
          {
            type: "table",
            id: "hits",
            selectedId: "row-1",
            selectEvent: "pick-row",
            columns: [{ key: "host", title: "Host", mono: true }],
            rows: [{
              id: "row-1",
              cells: { host: "10.66.66.2" },
              contextMenu: [
                { id: "handoff", label: "发送到其他插件", payload: { host: "10.66.66.2" } },
                {
                  label: "更多工具",
                  children: [
                    { id: "to-ai", label: "交给 AI 分析", payload: { host: "10.66.66.2" } }
                  ]
                }
              ],
              context: {
                request: { scheme: "http", host: "10.66.66.2", port: 8080, method: "GET", path: "/login", headers: { Cookie: "rememberMe=1" } },
                response: { status: 200, headers: { "Set-Cookie": "rememberMe=deleteMe" }, body: "ok" }
              }
            }]
          }
        ],
        second: [
          {
            type: "tabs",
            id: "detail-tabs",
            items: [
              {
                id: "req",
                label: "请求报文",
                children: [
                  { type: "httpView", title: "请求", method: "GET", path: "/login", headers: { Cookie: "rememberMe=1" } }
                ]
              },
              {
                id: "meta",
                label: "进度与标签",
                children: [
                  { type: "progress", label: "扫描进度", value: 75, tone: "accent" },
                  { type: "tags", items: [{ text: "Shiro", tone: "danger" }] },
                  { type: "collapse", id: "c1", title: "详情", defaultOpen: true, children: [{ type: "text", text: "ok" }] }
                ]
              }
            ]
          }
        ]
      }
    ]
  };
}
export function onEvent(eventId, payload) {
  if (eventId === "handoff") {
    return {
      sendToAi: { prompt: "分析 " + payload.host, context: "raw", contextLabel: payload.host },
      sendToTerminal: { command: "echo " + payload.host, run: false },
      openHistory: { search: payload.host },
      openPlugin: { pluginId: "other-plugin", eventId: "load", payload }
    };
  }
}
"#;
        let report = check_plugin_source(
            PathBuf::from("free-layout.plugin"),
            src.to_owned(),
            PluginCheckOptions {
                test_event: Some(PluginCheckEvent {
                    event_id: "handoff".to_owned(),
                    payload: serde_json::json!({ "host": "10.66.66.2" }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(report.ok, "expected ok, got: {report:?}");
        let ev = report.event_check.expect("event check");
        assert!(ev.ok);
        assert!(ev.has_send_to_ai);
        assert!(ev.has_send_to_terminal);
        assert!(ev.has_open_history);
        assert!(ev.has_open_plugin);
    }

    #[test]
    fn check_plugin_supports_bundle_dir_reads_resources_and_isolates_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("shiro-pack.plugin");
        std::fs::create_dir_all(&bundle).expect("bundle dir");
        std::fs::write(bundle.join("keys.txt"), "keyA\nkeyB\n").expect("keys.txt");
        let entry = bundle.join("index.js");
        let src = r#"
const KEYS = fs.bundle.readText("keys.txt").trim().split("\n");
export const manifest = {
  id: "shiro-pack",
  name: "Shiro Pack",
  version: "1.0.0",
  scopes: ["*"]
};
export function render() {
  return {
    title: "Shiro Pack",
    body: [{ type: "text", text: "keys=" + KEYS.length }]
  };
}
export function onEvent(id) {
  if (id === "save") {
    fs.bundle.writeText("cache.txt", "temp-only");
    return { notify: fs.bundle.readText("cache.txt") };
  }
}
"#;
        std::fs::write(&entry, src).expect("write index.js");

        let report = check_plugin_source(
            entry,
            src.to_owned(),
            PluginCheckOptions {
                test_event: Some(PluginCheckEvent {
                    event_id: "save".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(report.ok, "expected ok report, got: {report:?}");
        assert_eq!(
            report.event_check.as_ref().and_then(|e| e.notify.as_deref()),
            Some("temp-only")
        );
        // Sandbox overlay must NEVER write cache.txt to real disk!
        assert!(!bundle.join("cache.txt").exists());
    }

    #[test]
    fn check_plugin_dry_runs_spawned_on_task_and_isolates_network_exec_and_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("active.plugin");
        std::fs::create_dir_all(&bundle).expect("mkdir");
        let entry = bundle.join("index.js");
        let report_file = dir.path().join("should-not-exist.txt");
        let src = format!(
            r#"
export const manifest = {{
  id: "active-dry",
  name: "Active Dry",
  version: "1.0.0",
  scopes: ["*"]
}};
export function onEvent(id, payload) {{
  if (id === "scan") {{
    const t = fs.task.spawn("probe", {{ host: "127.0.0.1" }}, {{ dedupeKey: "probe-1" }});
    return {{ notify: t.id }};
  }}
}}
export function onTask(name, payload, task) {{
  task.progress(1, 2, "probing");
  const r = fs.http.get("http://127.0.0.1:1/never-sent");
  const sh = fs.exec("nonexistent_cmd_999", ["x"]);
  fs.file.writeText({report_path:?}, "virtual:" + r.status + ":" + sh.code);
  floatsuite.data.writeText("last.txt", fs.file.readText({report_path:?}));
  task.progress(2, 2, "done");
  return {{ status: r.status }};
}}
export function render(ctx) {{
  return {{
    title: "Active Dry",
    subtitle: "tasks=" + ctx.tasks.length + " last=" + (floatsuite.data.readText("last.txt") || ""),
    body: [{{ type: "text", text: "ok" }}]
  }};
}}
"#,
            report_path = report_file.display().to_string()
        );
        std::fs::write(&entry, &src).expect("write index.js");

        let report = check_plugin_source(
            entry,
            src,
            PluginCheckOptions {
                test_event: Some(PluginCheckEvent {
                    event_id: "scan".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(report.ok, "expected ok dry-run report, got: {report:?}");
        assert!(report.hooks.on_task);
        assert_eq!(report.task_checks.len(), 1);
        assert!(report.task_checks[0].ok);
        assert_eq!(
            report
                .post_hook_render_check
                .as_ref()
                .and_then(|r| r.subtitle.as_deref()),
            Some("tasks=1 last=virtual:200:0")
        );
        assert!(!report_file.exists(), "DryRun must never write real files on disk");
    }

    #[test]
    fn check_plugin_reports_and_dry_runs_on_search_hook() {
        let ok_src = r#"
export const manifest = { id: "search-verify", name: "SearchVerify", version: "1.0.0" };
export function onSearch(q) {
  return [{ title: "Found " + q, snippet: "detail" }];
}
"#;
        let ok_report = check_plugin_source(
            PathBuf::from("search-verify.plugin/index.js"),
            ok_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(ok_report.ok, "expected ok report, got: {ok_report:?}");
        assert!(ok_report.hooks.on_search);
        let sc = ok_report.search_check.expect("search_check");
        assert!(sc.ok);
        assert_eq!(sc.hit_count, 1);

        // Mutating floatsuite.data inside onSearch must be rejected by HookKind::Search guard.
        let bad_src = r#"
export const manifest = { id: "search-bad", name: "SearchBad", version: "1.0.0" };
export function onSearch(q) {
  floatsuite.data.writeText("mutated.txt", "true");
  return [];
}
"#;
        let bad_report = check_plugin_source(
            PathBuf::from("search-bad.plugin/index.js"),
            bad_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(!bad_report.ok);
        assert_eq!(bad_report.stage_failed.as_deref(), Some("onSearch"));
        let bad_sc = bad_report.search_check.expect("bad search_check");
        assert!(!bad_sc.ok);
        assert!(
            bad_sc
                .error
                .as_deref()
                .is_some_and(|e| e.contains("onSearch()")),
            "expected onSearch() error, got: {:?}",
            bad_sc.error
        );
    }

    #[test]
    fn check_plugin_supports_test_task_reports_unreached_hooks_and_error_logs() {
        let src = r#"
export const manifest = {
  id: "v25-check",
  name: "v25 Check",
  version: "1.0.0",
  scopes: ["*"]
};
export function onResponse(req, res) {
  try {
    throw new Error("swallowed-inside-catch");
  } catch (e) {
    floatsuite.log.error("caught: " + e.message);
  }
}
export function onTask(name, payload, task) {
  task.log("running " + name + " ref=" + task.ref);
  task.progress(1, 1, "done", { force: true });
  floatsuite.data.writeText("task_ran.txt", name + ":" + payload.target);
  return { ok: true };
}
export function render(ctx) {
  return {
    title: "v25",
    subtitle: String(floatsuite.data.readText("task_ran.txt") || "none"),
    body: [{ type: "text", text: "ok" }]
  };
}
"#;
        // 1) Without test_task or test_response, both onResponse and onTask are reported in unreached_hooks.
        let partial = check_plugin_source(
            PathBuf::from("v25-check.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(partial.ok);
        assert!(partial.unreached_hooks.contains(&"onResponse".to_owned()));
        assert!(partial.unreached_hooks.contains(&"onTask".to_owned()));

        // 2) With test_response + test_task, both hooks are reached and error logs inside catch are captured + warned!
        let full = check_plugin_source(
            PathBuf::from("v25-check.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_response: Some(PluginCheckHttpResponse {
                    status: Some(200),
                    ..Default::default()
                }),
                test_task: Some(PluginCheckTask {
                    name: "probe".to_owned(),
                    payload: serde_json::json!({ "target": "10.0.0.1" }),
                    title: Some("Probe 10.0.0.1".to_owned()),
                    task_ref: Some("ref-10".to_owned()),
                }),
                ..Default::default()
            },
        );
        assert!(full.ok, "expected ok: {full:?}");
        assert!(
            full.unreached_hooks.is_empty(),
            "all exported hooks should be reached: {:?}",
            full.unreached_hooks
        );
        assert_eq!(full.task_checks.len(), 1);
        assert!(full.task_checks[0].ok);
        assert_eq!(
            full.post_hook_render_check
                .as_ref()
                .and_then(|r| r.subtitle.as_deref()),
            Some("probe:10.0.0.1")
        );
        assert!(full.logs.iter().any(|l| {
            l.level == PluginLogLevel::Error && l.message.contains("swallowed-inside-catch")
        }));
        assert!(full.logs.iter().any(|l| l.message.contains("ref=ref-10")));
        assert!(
            full.warnings
                .iter()
                .any(|w| w.contains("floatsuite.log.error")),
            "expected warning for captured error logs: {:?}",
            full.warnings
        );
    }

    #[test]
    fn ui_sdk_v27_rich_cells_and_new_components_validate_strictly() {
        let valid_src = r#"
export const manifest = { id: "ui-v27-rich", name: "UI v2.7 Rich", scopes: [] };
const ui = floatsuite.ui;
export function render() {
  return ui.page({
    title: "Rich UI v2.7",
    body: [
      ui.flow([
        ui.icon("shield", { tone: "accent" }),
        ui.badge("Shiro: 85", { tone: "success", icon: "check", tooltip: "confirmed" }),
        ui.spacer(),
        ui.link("Open Docs", { event: "open_docs", icon: "external" }),
      ]),
      ui.kv({
        status: ui.badge("Active", "success"),
        tags: [ui.badge("Java", "info"), ui.badge("Shiro", "warning")],
        count: 42,
      }),
      ui.table(
        [
          { key: "app", title: "应用", sortable: true },
          { key: "verdict", title: "结论" },
          { key: "score", title: "分数", align: "end", sortable: true },
        ],
        [
          {
            id: "r1",
            cells: {
              app: ui.row([ui.icon("globe", { tone: "accent" }), ui.text("10.66.66.2:32778", { mono: true })]),
              verdict: [ui.badge("Shiro: 85", "success"), ui.badge("Apache: 72", "info")],
              score: 85,
            },
            actions: [{ id: "reprobe", label: "重测", icon: "refresh" }],
          },
        ],
        { id: "apps", compact: true, selectable: "multi", selectEvent: "on_sel" }
      ),
      ui.checkbox("chk_only", "仅看高危", { checked: false, stateKey: "only_high" }),
      ui.slider("min_score", { label: "最低置信度", min: 0, max: 100, step: 5, value: 60, suffix: "%" }),
      ui.radioGroup("mode", ["passive", "active"], { label: "模式", value: "passive", direction: "row" }),
      ui.diff("line1\nold\n", "line1\nnew\n", { title: "响应对比", leftTitle: "Before", rightTitle: "After" }),
      ui.tree("site_tree", [{ id: "root", label: "10.66.66.2:32778", expanded: true, children: [{ id: "login", label: "/login", badge: "200" }] }], { selectEvent: "tree_sel" }),
      ui.barChart([{ label: "2xx", value: 12, tone: "success", event: "filter_status" }, { label: "4xx", value: 3, tone: "warning" }], { title: "状态分布" }),
      ui.dialog("detail_dlg", { title: "详情弹窗", open: false, closeEvent: "close_dlg", body: [ui.text("hello")], footer: [ui.button("ok", "确定", { variant: "primary" })] }),
    ],
  });
}
export function onEvent() {}
"#;
        let ok_rep = check_plugin_source(
            PathBuf::from("ui-v27-rich.plugin/index.js"),
            valid_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(ok_rep.ok, "expected valid v2.7 UI page to pass: {ok_rep:?}");

        // Invalid node inside table cell MUST be strictly rejected (never coerced to JSON string)!
        let bad_cell_src = r#"
export const manifest = { id: "ui-v27-bad", name: "UI v2.7 Bad", scopes: [] };
export function render() {
  return {
    title: "Bad Cell",
    body: [{
      type: "table",
      columns: [{ key: "verdict", title: "结论" }],
      rows: [{ id: "1", cells: { verdict: { type: "definitely-not-a-node", foo: 1 } } }]
    }]
  };
}
"#;
        let bad_rep = check_plugin_source(
            PathBuf::from("ui-v27-bad.plugin/index.js"),
            bad_cell_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(
            !bad_rep.ok,
            "invalid node inside table cell MUST fail check_plugin validation: {bad_rep:?}"
        );
        assert!(
            bad_rep
                .errors
                .iter()
                .any(|e| e.contains("verdict") || e.contains("definitely-not-a-node")),
            "expected clear cell error message, got: {:?}",
            bad_rep.errors
        );
    }

    #[test]
    fn check_plugin_emits_actionable_ui_layout_and_design_warnings() {
        let messy_src = r#"
export const manifest = { id: "messy-ui", name: "Messy UI", version: "1.0.0", scopes: [] };
export function render() {
  const ui = floatsuite.ui;
  return ui.page({
    title: "Messy UI",
    layout: "centered",
    body: [
      ui.row([
        ui.button("b1", "1"), ui.button("b2", "2"), ui.button("b3", "3"),
        ui.button("b4", "4"), ui.button("b5", "5"), ui.button("b6", "6")
      ]),
      ui.row([
        ui.col([ui.text("nav")]),
        ui.card([ui.card([ui.text("nested")])])
      ]),
      ui.split([ui.text("left")], [ui.text("right")])
    ]
  });
}
export function onEvent() { return {}; }
"#;
        let rep = check_plugin_source(
            PathBuf::from("messy-ui.plugin/index.js"),
            messy_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(rep.ok, "layout lint emits warnings, not hard errors: {rep:?}");
        assert!(
            rep.warnings.iter().any(|w| w.contains("page.title")),
            "expected duplicate title warning: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("wrap")),
            "expected crowded non-wrapping row warning: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("card 嵌套 card")),
            "expected nested card warning: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("layout='centered'")),
            "expected split-in-centered warning: {:?}",
            rep.warnings
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("align: 'start'")),
            "expected multi-column row align warning: {:?}",
            rep.warnings
        );

        // `ui.text(..., { size: "sm" | "lg" | 14 })` AND raw JSON `{ type: "text", size: "sm" }`
        // must both accept string aliases & numeric px, and `ctx.page` must be populated.
        let size_src = r#"
export const manifest = { id: "text-size", name: "Text Size", version: "1.0.0", scopes: [] };
export function render(ctx) {
  const ui = floatsuite.ui;
  if (!ctx.page || ctx.page.id !== "text-size" || ctx.page.mountId !== 1 || ctx.page.isFirstRender !== true) {
    throw new Error("missing ctx.page metadata: " + JSON.stringify(ctx.page));
  }
  return ui.page({
    layout: "full",
    body: [
      ui.text("small", { size: "sm" }),
      ui.text("large", { size: "lg" }),
      ui.text("exact", { size: 14 }),
      { type: "text", text: "raw-sm", size: "sm" },
      { type: "icon", name: "info", size: "lg" }
    ]
  });
}
"#;
        let size_rep = check_plugin_source(
            PathBuf::from("text-size.plugin/index.js"),
            size_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(size_rep.ok, "string and numeric text size must both succeed: {size_rep:?}");
    }

    #[test]
    fn check_plugin_validates_all_cpui_v28_components_and_lenient_aliases() {
        let src = r##"
export const manifest = { id: "v28-all", name: "V28 All Widgets", version: "1.0.0", scopes: [] };
export function render() {
  const ui = floatsuite.ui;
  return ui.page({
    layout: "full",
    body: [
      ui.breadcrumb(["root", { label: "api", icon: "globe", event: "crumb" }, "v1"]),
      ui.steps(1, [{ title: "收集" }, { title: "扫描", description: "进行中" }, { title: "完成" }]),
      ui.row([
        ui.dropdown("dd", "操作", [{ id: "export", label: "导出", icon: "save" }], { variant: "outline" }),
        ui.popover("pop", "筛选", [ui.text("过滤条件", { size: "sm" })], { width: 220 }),
        ui.hoverCard([ui.badge("悬停预览", "info")], [ui.text("悬浮卡片正文")]),
        ui.kbd(["⌘", "K"]),
        ui.avatar("Admin", { tone: "accent", size: 28 }),
        ui.spinner("加载中"),
      ], { wrap: true }),
      ui.accordion("acc", [
        { id: "a1", title: "第一组", badge: "2", children: [ui.text("内容 1")] },
        { id: "a2", title: "第二组", children: [ui.text("内容 2")] },
      ], { active: "a1", stateKey: "acc" }),
      ui.numberInput("num", { label: "并发", value: 16, min: 1, max: 64, step: 2, stateKey: "num" }),
      ui.combobox("cb", ["shiro", "struts2", "fastjson"], { value: "shiro", placeholder: "搜索框架", stateKey: "cb" }),
      ui.toggleGroup("tg", [{ value: "get", label: "GET" }, { value: "post", label: "POST" }], { multiple: true, values: ["get"], outline: true, stateKey: "tg" }),
      ui.rangeSlider("rs", { label: "状态码范围", low: 200, high: 500, min: 100, max: 599, step: 1, stateKey: "rs" }),
      ui.datePicker("dp", { label: "日期", value: "2026-12-29", stateKey: "dp" }),
      ui.timeInput("ti", { label: "时间", value: "09:30", stateKey: "ti" }),
      ui.colorPicker("cp", { label: "标记色", value: "#2563eb", presets: ["#2563eb", "#dc2626"], stateKey: "cp" }),
      ui.input("ta", { label: "多行输入", value: "line1", multiline: true, rows: 3 }),
      ui.code("const x = 1;", { language: "js", title: "示例" }),
      ui.icon("shield", { size: "sm", tone: "accent" }),
      ui.image("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", { alt: "1px", width: 24, height: 24 }),
      ui.skeleton({ lines: 2, height: 14 }),
      ui.reorderable("ord", [{ id: "r1", label: "规则 A" }, { id: "r2", label: "规则 B" }], { event: "reordered" }),
      ui.pagination("pg", 1, 5, { siblings: 1, stateKey: "pg" }),
      ui.drawer("drw", { title: "详情抽屉", subtitle: "Shiro", open: true, side: "right", size: 420, mask: false, topOffset: 44, closeOnOutsideClick: true, closeEvent: "close_drw", body: [ui.text("抽屉内容")], footer: [ui.button("ok", "关闭")] }),
      ui.drawer("drw_below", { title: "让出标签", open: false, belowTabs: true, mask: false, body: [] }),
      ui.drawer("drw_inset", { title: "偏移", open: false, inset: { top: 48 }, mask: false, body: [] }),
    ],
  });
}
export function onEvent() { return {}; }
"##;
        let rep = check_plugin_source(
            PathBuf::from("v28-all.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(
            rep.ok,
            "all 21 v2.8 cpui widgets and field aliases must pass check_plugin: {rep:?}"
        );
        let rc = rep.render_check.as_ref().expect("render_check");
        assert!(
            rc.open_overlays.iter().any(|o| o == "drawer:drw"),
            "open drawer must be listed in render_check.open_overlays: {:?}",
            rc.open_overlays
        );
    }

    #[test]
    fn check_plugin_counts_drawer_subtrees_supports_event_sequences_and_page_mount_lifecycle() {
        let src = r#"
export const manifest = { id: "drawer-seq", name: "Drawer Seq", version: "1.0.0", scopes: [] };

export function render(ctx) {
  const ui = floatsuite.ui;
  const sel = (ctx.values && ctx.values.sel) || "";
  const pageMeta = ctx.page || { mountId: 0, isFirstRender: false };
  return ui.page({
    layout: "full",
    subtitle: "mount=" + pageMeta.mountId + " first=" + pageMeta.isFirstRender + " sel=" + sel,
    body: [
      ui.button("open_a", "打开 A"),
      ui.drawer("app_drawer", {
        title: sel || "详情",
        open: Boolean(sel),
        side: "right",
        size: 460,
        closeEvent: "clear_sel",
        body: sel
          ? [
              ui.text("已选: " + sel),
              ui.table(
                [{ key: "k", title: "证据" }],
                [{ id: "e1", cells: { k: "Shiro rememberMe" } }],
                { id: "ev_tbl" }
              ),
            ]
          : [],
      }),
    ],
  });
}

export function onEvent(eventId, payload) {
  if (eventId === "select_app") {
    return { setValues: { sel: (payload && payload.id) || "app-1" } };
  }
  if (eventId === "clear_sel") {
    return { setValues: { sel: "" } };
  }
  return {};
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("drawer-seq.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_events: vec![
                    // Step 1: open drawer -> drawer table & body nodes must be counted + open_overlays populated!
                    PluginCheckEvent {
                        event_id: "select_app".to_owned(),
                        payload: serde_json::json!({ "id": "app-1" }),
                        values: HashMap::new(),
                    },
                    // Step 2: close drawer -> setValues clears sel, open_overlays empty!
                    PluginCheckEvent {
                        event_id: "clear_sel".to_owned(),
                        payload: serde_json::json!({ "id": "app_drawer", "open": false, "reason": "dismiss" }),
                        values: HashMap::new(),
                    },
                    // Step 3: reopen SAME drawer id with another app!
                    PluginCheckEvent {
                        event_id: "select_app".to_owned(),
                        payload: serde_json::json!({ "id": "app-2" }),
                        values: HashMap::new(),
                    },
                ],
                test_page_mount: true,
                ..Default::default()
            },
        );
        assert!(rep.ok, "sequence + page mount check must pass: {rep:?}");
        assert!(
            !rep.unreached_hooks.iter().any(|h| h == "onEvent"),
            "onEvent must be marked reached when covered by test_events"
        );
        assert_eq!(rep.event_sequence_checks.len(), 3);

        // Step 1: drawer is open, its inner table & nodes are counted!
        let s1 = rep.event_sequence_checks[0]
            .render_summary
            .as_ref()
            .expect("step 1 render");
        assert_eq!(s1.open_overlays, vec!["drawer:app_drawer".to_owned()]);
        assert_eq!(s1.table_count, 1, "table inside ui.drawer must be counted");
        assert_eq!(s1.table_row_counts, vec![1]);
        assert!(s1.node_count >= 4, "drawer body nodes must be counted: {}", s1.node_count);

        // Step 2: drawer is closed!
        let s2 = rep.event_sequence_checks[1]
            .render_summary
            .as_ref()
            .expect("step 2 render");
        assert!(s2.open_overlays.is_empty());
        assert_eq!(s2.table_count, 0);

        // Step 3: drawer reopened with app-2!
        let s3 = rep.event_sequence_checks[2]
            .render_summary
            .as_ref()
            .expect("step 3 render");
        assert_eq!(s3.open_overlays, vec!["drawer:app_drawer".to_owned()]);
        assert_eq!(s3.table_count, 1);

        // Page mount simulation: dispatches `clear_sel` (`reason: "page_leave"`), persists setValues,
        // remounts with mountId=2 & isFirstRender=true, and leaves zero open overlays!
        let pm = rep.page_mount_check.as_ref().expect("page_mount_check");
        assert!(pm.ok);
        assert_eq!(pm.mount_id, 2);
        assert_eq!(pm.open_overlays_before_leave, vec!["drawer:app_drawer".to_owned()]);
        assert_eq!(pm.page_leave_events.len(), 1);
        assert_eq!(pm.page_leave_events[0].event_id, "clear_sel");
        assert_eq!(pm.page_leave_events[0].set_values_keys, vec!["sel".to_owned()]);
        assert!(
            pm.open_overlays_after_remount.is_empty(),
            "after page_leave setValues clears sel, remount must have zero open overlays"
        );
        assert_eq!(
            pm.render_summary
                .as_ref()
                .and_then(|r| r.subtitle.as_deref()),
            Some("mount=2 first=true sel=")
        );

        // Nesting ui.drawer inside ui.tabs triggers the layout warning!
        let nested_src = r#"
export const manifest = { id: "nested-drw", name: "Nested", version: "1.0.0", scopes: [] };
export function render() {
  const ui = floatsuite.ui;
  return ui.page({
    layout: "full",
    body: [
      ui.tabs("t", [{ id: "a", label: "A", children: [ui.drawer("d", { title: "D", open: false, body: [] })] }]),
    ],
  });
}
export function onEvent() { return {}; }
"#;
        let nested_rep = check_plugin_source(
            PathBuf::from("nested-drw.plugin/index.js"),
            nested_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(
            nested_rep
                .warnings
                .iter()
                .any(|w| w.contains("ui.tabs 或 ui.scroll")),
            "expected nested drawer warning: {:?}",
            nested_rep.warnings
        );
    }

    #[test]
    fn check_plugin_supports_test_action_and_test_http_mocks_end_to_end() {
        let src = r#"
export const manifest = {
  id: "shiro-scan-test",
  name: "Shiro 探测",
  version: "1.0.0",
  scopes: [],
  actions: [{ id: "scan_shiro", title: "Shiro 探测", targets: ["history"] }],
};

export function onAction(actionId, ctx) {
  if (actionId === "scan_shiro" && ctx.request) {
    const target = `${ctx.request.scheme}://${ctx.request.host}:${ctx.request.port}${ctx.request.path}`;
    floatsuite.task.spawn("probe_shiro", { url: target }, { title: "探测 " + target });
    return { notify: "已启动探测任务" };
  }
  return {};
}

export async function onTask(name, payload) {
  if (name === "probe_shiro") {
    const res = await floatsuite.http.get(payload.url, { headers: { Cookie: "rememberMe=1" } });
    const sc = String((res.headers && (res.headers["set-cookie"] || res.headers["Set-Cookie"])) || "");
    if (res.status === 200 && sc.indexOf("deleteMe") >= 0) {
      const db = floatsuite.data.sqlite("hits.db");
      db.exec("CREATE TABLE IF NOT EXISTS hits (id TEXT PRIMARY KEY, url TEXT, evidence TEXT, body TEXT)");
      db.exec("INSERT OR REPLACE INTO hits(id, url, evidence, body) VALUES (?, ?, ?, ?)", ["hit-1", payload.url, sc, res.body]);
      return { found: true };
    }
  }
  return { found: false };
}

export function render(ctx) {
  const ui = floatsuite.ui;
  const db = floatsuite.data.sqlite("hits.db");
  const rows = db.tables().includes("hits") ? db.query("SELECT id, url, evidence, body FROM hits") : [];
  const sel = (ctx.values && ctx.values.sel) || "";
  const hit = rows.find((r) => r.id === sel) || null;
  return ui.page({
    layout: "full",
    body: [
      ui.table(
        [
          { key: "url", title: "目标", width: 220, mono: true },
          { key: "evidence", title: "证据", noWrap: true },
        ],
        rows.map((r) => ({
          id: r.id,
          tone: "danger",
          cells: { url: r.url, evidence: [ui.badge("Shiro", "danger"), ui.text(r.evidence)] },
        })),
        { id: "hits", selectedId: sel, selectEvent: "pick_hit" }
      ),
      ui.drawer("hit_drawer", {
        title: hit ? hit.url : "",
        open: Boolean(hit),
        mask: false,
        attach: "edge",
        belowTabs: true,
        inset: { bottom: 40 },
        closeEvent: "clear_hit",
        body: hit ? [ui.code(hit.body, { language: "text", maxHeight: 220 })] : [],
      }),
    ],
  });
}

export function onEvent(eventId, payload) {
  if (eventId === "pick_hit") return { setValues: { sel: (payload && payload.id) || "hit-1" } };
  if (eventId === "clear_hit") return { setValues: { sel: "" } };
  return {};
}
"#;
        let mut mock_headers = HashMap::new();
        mock_headers.insert(
            "Set-Cookie".to_owned(),
            serde_json::Value::String("rememberMe=deleteMe; Path=/".to_owned()),
        );
        let rep = check_plugin_source(
            PathBuf::from("shiro-scan-test.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_http: vec![PluginCheckHttpMock {
                    method: Some("GET".to_owned()),
                    url: Some("10.66.66.2".to_owned()),
                    status: Some(200),
                    headers: mock_headers,
                    body: Some("<html>Shiro Login</html>".to_owned()),
                }],
                test_action: Some(PluginCheckAction {
                    action_id: "scan_shiro".to_owned(),
                    target: Some("history".to_owned()),
                    request: Some(PluginCheckHttpRequest {
                        scheme: Some("http".to_owned()),
                        host: Some("10.66.66.2".to_owned()),
                        port: Some(8080),
                        method: Some("GET".to_owned()),
                        path: Some("/login".to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                test_events: vec![PluginCheckEvent {
                    event_id: "pick_hit".to_owned(),
                    payload: serde_json::json!({ "id": "hit-1" }),
                    values: HashMap::new(),
                }],
                test_page_mount: true,
                ..Default::default()
            },
        );
        assert!(rep.ok, "test_action + test_http + test_events + test_page_mount must pass: {rep:?}");
        assert!(
            !rep.unreached_hooks.iter().any(|h| h == "onAction" || h == "onTask" || h == "onEvent"),
            "all hooks must be reached: {:?}",
            rep.unreached_hooks
        );
        let act = rep.action_check.as_ref().expect("action_check");
        assert!(act.ok);
        assert_eq!(act.notify.as_deref(), Some("已启动探测任务"));
        assert_eq!(rep.task_checks.len(), 1);
        assert!(rep.task_checks[0].ok);
        let post = rep.post_hook_render_check.as_ref().expect("post_hook_render_check");
        assert_eq!(post.table_row_counts, vec![1], "mocked HTTP hit must populate 1 table row");
        let step1 = rep.event_sequence_checks[0].render_summary.as_ref().expect("step 1");
        assert_eq!(step1.open_overlays, vec!["drawer:hit_drawer".to_owned()]);
        let pm = rep.page_mount_check.as_ref().expect("page_mount_check");
        assert!(pm.open_overlays_after_remount.is_empty());
    }

    #[test]
    fn check_plugin_supports_test_ai_and_test_http_for_js_backend_mapper_agent() {
        let src = r#"
export const manifest = {
  id: "js-backend-mapper-test",
  name: "JS 后端测绘",
  version: "1.0.0",
  scopes: [],
};

export function render(ctx) {
  const ui = floatsuite.ui;
  const db = floatsuite.data.sqlite("map.db");
  const rows = db.tables().includes("apis")
    ? db.query("SELECT id, method, path, source FROM apis")
    : [];
  const modelVal = (ctx.values && ctx.values.model) || "";
  return ui.page({
    layout: "full",
    body: [
      ui.row([
        ui.select("model", floatsuite.ai.modelOptions(), { value: modelVal, label: "模型" }),
        ui.button("run_map", "开始测绘", { variant: "primary" }),
      ]),
      ui.table(
        [
          { key: "method", title: "方法", width: 80 },
          { key: "path", title: "真实 API 端点", mono: true },
          { key: "source", title: "来源 JS", mono: true },
        ],
        rows.map((r) => ({ id: r.id, cells: { method: r.method, path: r.path, source: r.source } })),
        { id: "apis" }
      ),
    ],
  });
}

export function onEvent(eventId, payload, ctx) {
  if (eventId === "run_map") {
    floatsuite.task.spawn("map_target", { url: "https://portal.test/", model: ctx.values.model || "" });
    return { notify: "开始测绘" };
  }
  return {};
}

export function onTask(name, payload, task) {
  if (name !== "map_target") return {};
  const res = floatsuite.ai.agent({
    model: payload.model,
    system: "分析 JS 提取真实后端 API 端点",
    prompt: "目标 URL: " + payload.url,
    outputFormat: "json",
    maxSteps: 4,
    tools: [
      {
        name: "fetch_url",
        description: "抓取页面或 JS 文件",
        parameters: { type: "object", properties: { url: { type: "string" } }, required: ["url"] },
        execute(args) {
          const r = floatsuite.http.get(args.url);
          return { status: r.status, body: r.text() };
        },
      },
    ],
    onStep(info) {
      task.progress(info.step, info.maxSteps, info.toolName || "thinking");
    },
  });
  if (!res.ok || !res.data || !Array.isArray(res.data.endpoints)) {
    throw new Error("agent failed: " + (res.error || "no endpoints"));
  }
  const db = floatsuite.data.sqlite("map.db");
  db.exec("CREATE TABLE IF NOT EXISTS apis (id TEXT PRIMARY KEY, method TEXT, path TEXT, source TEXT)");
  for (const ep of res.data.endpoints) {
    db.exec(
      "INSERT OR REPLACE INTO apis(id, method, path, source) VALUES (?, ?, ?, ?)",
      [ep.method + ":" + ep.path, ep.method, ep.path, ep.source || ""]
    );
  }
  return { count: res.data.endpoints.length };
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("js-backend-mapper-test.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_http: vec![PluginCheckHttpMock {
                    method: Some("GET".to_owned()),
                    url: Some("portal.test/app.js".to_owned()),
                    status: Some(200),
                    headers: HashMap::new(),
                    body: Some("axios.post('/internal/v3/orders/export', payload)".to_owned()),
                }],
                test_ai: vec![
                    PluginCheckAiMock {
                        tool_calls: vec![PluginCheckAiToolCall {
                            id: Some("call_1".to_owned()),
                            name: "fetch_url".to_owned(),
                            arguments: serde_json::json!({ "url": "https://portal.test/app.js" }),
                        }],
                        ..Default::default()
                    },
                    PluginCheckAiMock {
                        match_text: Some("/internal/v3/orders/export".to_owned()),
                        json: Some(serde_json::json!({
                            "endpoints": [
                                { "method": "POST", "path": "/internal/v3/orders/export", "source": "app.js" }
                            ]
                        })),
                        ..Default::default()
                    },
                ],
                test_task: Some(PluginCheckTask {
                    name: "map_target".to_owned(),
                    payload: serde_json::json!({ "url": "https://portal.test/", "model": "" }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(rep.ok, "test_ai + test_http agent dry-run must pass: {rep:?}");
        assert_eq!(rep.task_checks.len(), 1);
        assert!(rep.task_checks[0].ok);
        let post = rep
            .post_hook_render_check
            .as_ref()
            .expect("post_hook_render_check");
        assert_eq!(post.table_row_counts, vec![1]);
    }

    #[test]
    fn check_plugin_warns_on_unwired_ui_events_and_allows_constants_and_prefixes() {
        let src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "unwired-evt-test", name: "Unwired Event Test" };
const EVT_REFRESH = "do_refresh";
export function render() {
  return ui.page({
    title: "Test",
    body: [
      ui.button("btn_ok", "Wired", { event: EVT_REFRESH }),
      ui.button("btn_pfx", "Delete", { event: "del:row_42" }),
      ui.button("btn_typo", "Broken", { event: "totally_unwired_evt" }),
      ui.select("sel_bound", ["a", "b"], { stateKey: "sel_key" }),
    ]
  });
}
export function onEvent(id) {
  if (id === EVT_REFRESH) return { refresh: true };
  if (id.startsWith("del:")) return { refresh: true };
  return {};
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("unwired-evt-test.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(rep.ok, "unwired events should be warnings, not errors: {rep:?}");
        assert!(
            rep.warnings.iter().any(|w| w.contains("totally_unwired_evt")),
            "expected warning for unwired event 'totally_unwired_evt', got: {:?}",
            rep.warnings
        );
        assert!(
            !rep.warnings.iter().any(|w| w.contains("do_refresh")),
            "constant-wired event must not warn: {:?}",
            rep.warnings
        );
        assert!(
            !rep.warnings.iter().any(|w| w.contains("del:row_42")),
            "prefix-wired event must not warn: {:?}",
            rep.warnings
        );
    }

    #[test]
    fn check_plugin_statekey_select_and_segmented_do_not_false_warn_missing_on_event() {
        let src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "statekey-sel-test", name: "StateKey Sel Test" };
export function render() {
  return ui.page({
    title: "StateKey Only",
    body: [
      ui.select("page_size", [10, 25, 50], { stateKey: "pageSize" }),
      ui.segmented("mode_seg", ["fast", "deep"], { stateKey: "scanMode" }),
    ]
  });
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("statekey-sel-test.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(rep.ok, "must render cleanly with numeric options: {rep:?}");
        assert!(
            !rep.warnings.iter().any(|w| w.contains("onEvent")),
            "stateKey-only Select/Segmented must not warn about missing onEvent: {:?}",
            rep.warnings
        );
    }

    #[test]
    fn check_plugin_sdk_contract_parity_fixes() {
        let src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "parity-fixes", name: "Parity Fixes" };
export function render() {
  // P0 #2: undefined/null min/max/value on slider, numberInput, rangeSlider
  // P0 #3: falsy tab entries & children in ui.tabs
  // P0 #4: history.query statusClass "2xx"
  // P0 #5: terminal.run({ run: false })
  // P0 #6: reorderable stateKey hydration
  // P0 #7: menu item icon & separator alias
  // P2 #20: tls.certInfo derBase64 field
  const hist = floatsuite.history.query({ statusClass: "2xx", limit: 5 });
  return ui.page({
    title: "Parity",
    body: [
      ui.text("hist=" + hist.length),
      ui.slider("sl", { min: undefined, max: undefined, value: undefined }),
      ui.numberInput("ni", { min: undefined, max: undefined, value: null }),
      ui.rangeSlider("rs", { min: undefined, max: undefined, low: undefined, high: null }),
      ui.tabs("t1", [
        null,
        { id: "a", label: "Tab A", children: [false, ui.text("Inside A"), null] },
      ]),
      ui.dropdown("dd", "菜单", [
        { id: "ev_save", label: "保存", icon: "save", separator: true }
      ]),
      ui.reorderable("ord", [
        { id: "first", label: "One" },
        { id: "second", label: "Two" }
      ], { stateKey: "ord_key" }),
      ui.table(
        [{ key: "k", title: "K" }],
        [{ id: "r1", cells: { k: "v1" } }],
        { id: "tbl", selectable: "multi", selectedIds: [] }
      ),
    ]
  });
}
export function onEvent(id) {
  if (id === "ev_save") {
    const term = floatsuite.terminal.run("echo hi", { run: false });
    const cert = floatsuite.tls.certInfo("example.com", 443);
    if (!term || typeof cert.derBase64 !== "string") {
      throw new Error("missing derBase64 or term stub");
    }
    return {
      saveFile: { path: "reports/out.txt", content: "hello" },
      openFile: { path: "reports/out.txt" },
    };
  }
  return {};
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("parity-fixes.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_event: Some(PluginCheckEvent {
                    event_id: "ev_save".to_owned(),
                    payload: serde_json::json!({}),
                    values: HashMap::new(),
                }),
                ..Default::default()
            },
        );
        assert!(rep.ok, "parity fixes plugin must pass check_plugin: {rep:?}");
        let ev_chk = rep.event_check.as_ref().expect("event_check");
        assert!(ev_chk.ok, "ev_save must succeed: {ev_chk:?}");
        assert!(ev_chk.has_save_file, "saveFile with `path` alias must be recognized");
    }

    #[test]
    fn strip_js_comments_handles_escaped_non_ascii_without_panicking() {
        let js = "const a = \"\\中\"; // line comment\nconst b = `\\😀`; /* block */ const c = '\\é';";
        let stripped = strip_js_comments(js);
        assert!(stripped.contains("\"\\中\""));
        assert!(stripped.contains("`\\😀`"));
        assert!(stripped.contains("'\\é'"));
        assert!(!stripped.contains("line comment"));
        assert!(!stripped.contains("block"));

        let plugin_src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "escaped-utf8-test", name: "Escaped UTF8" };
export function render() {
  const s1 = "\中";
  const s2 = `\😀`;
  return ui.page({
    title: "Escaped",
    body: [
      ui.text(s1 + s2),
      ui.button("go", "Go"),
    ]
  });
}
export function onEvent(id) {
  if (id === "go") return { notify: "\中" };
  return {};
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("escaped-utf8-test.plugin/index.js"),
            plugin_src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(rep.ok, "plugin with escaped non-ASCII chars must verify cleanly: {rep:?}");
    }

    #[test]
    fn sdk_v2_numeric_controls_guard_empty_string_values_and_preserve_zero() {
        let src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "empty-str-num-test", name: "Empty Str Num" };
export function render() {
  const sEmpty = ui.slider("s1", { min: 10, max: 100, value: "" });
  const nEmpty = ui.numberInput("n1", { min: 5, max: 50, value: "" });
  const rEmpty = ui.rangeSlider("r1", { min: 10, max: 100, low: "", high: "" });
  const sZero = ui.slider("s2", { min: -10, max: 10, value: 0 });
  const nZero = ui.numberInput("n2", { min: -5, max: 5, value: 0 });
  const rZero = ui.rangeSlider("r2", { min: -10, max: 10, low: 0, high: 0 });

  if (sEmpty.value !== 10) throw new Error("slider empty value expected 10, got " + sEmpty.value);
  if (nEmpty.value !== 5) throw new Error("numberInput empty value expected 5, got " + nEmpty.value);
  if (rEmpty.low !== 10 || rEmpty.high !== 100) {
    throw new Error("rangeSlider empty low/high expected 10/100, got " + rEmpty.low + "/" + rEmpty.high);
  }
  if (sZero.value !== 0) throw new Error("slider explicit 0 expected 0, got " + sZero.value);
  if (nZero.value !== 0) throw new Error("numberInput explicit 0 expected 0, got " + nZero.value);
  if (rZero.low !== 0 || rZero.high !== 0) {
    throw new Error("rangeSlider explicit 0 expected 0/0, got " + rZero.low + "/" + rZero.high);
  }

  return ui.page({
    title: "Numeric Guards",
    body: [sEmpty, nEmpty, rEmpty, sZero, nZero, rZero],
  });
}
export function onEvent() { return {}; }
"#;
        let rep = check_plugin_source(
            PathBuf::from("empty-str-num-test.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions::default(),
        );
        assert!(rep.ok, "numeric control empty-string guard test failed: {rep:?}");
    }

    #[test]
    fn check_plugin_supports_test_exec_mocks_and_isolated_plugin_home() {
        let src = r#"
const ui = floatsuite.ui;
export const manifest = { id: "exec-home-probe", name: "Exec & Home Probe" };
export function onTask(name, payload, task) {
  if (!floatsuite.exec.isAllowed()) throw new Error("expected allow_exec true in dryRun");
  const javaBin = floatsuite.exec.which("java");
  if (!javaBin) throw new Error("expected dryRun which stub");
  const jarPath = floatsuite.home.path("tools/probe.jar");
  floatsuite.home.writeJson("last-jar.json", { javaBin, jarPath });
  const r1 = floatsuite.exec(javaBin, ["-jar", jarPath, "--version"]);
  if (!r1.ok || !r1.dryRun || !r1.stdout.includes("probe-v2.1")) {
    throw new Error("unexpected mocked exec r1: " + JSON.stringify(r1));
  }
  const r2 = floatsuite.shell("custom-cli --fail");
  if (r2.ok || r2.code !== 2 || !r2.stderr.includes("bad flag")) {
    throw new Error("unexpected mocked shell r2: " + JSON.stringify(r2));
  }
  return { ver: r1.stdout.trim(), failCode: r2.code };
}
export function render() {
  const saved = floatsuite.home.readJson("last-jar.json", null);
  return ui.page({
    title: "Exec & Home Probe",
    body: [ui.text(saved ? saved.jarPath : floatsuite.home.dir())],
  });
}
"#;
        let rep = check_plugin_source(
            PathBuf::from("exec-home-probe.plugin/index.js"),
            src.to_owned(),
            PluginCheckOptions {
                test_task: Some(PluginCheckTask {
                    name: "run".to_owned(),
                    payload: serde_json::json!({}),
                    title: None,
                    task_ref: None,
                }),
                test_exec: vec![
                    PluginCheckExecMock {
                        program: Some("java".to_owned()),
                        match_text: Some("--version".to_owned()),
                        code: Some(0),
                        stdout: Some("probe-v2.1\n".to_owned()),
                        ..Default::default()
                    },
                    PluginCheckExecMock {
                        match_text: Some("custom-cli".to_owned()),
                        code: Some(2),
                        stderr: Some("bad flag".to_owned()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        assert!(rep.ok, "test_exec + isolated home dry-run must pass: {rep:?}");
        assert_eq!(rep.task_checks.len(), 1);
        assert!(rep.task_checks[0].ok);
    }

    #[test]
    fn check_plugin_supports_ws_dialog_diff_ws_message_and_node_shims() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = tmp.path().join("sdk-ext-probe.plugin");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(
            bundle.join("cjs_helper.cjs"),
            r#"
const path = require("node:path");
const { Buffer } = require("buffer");
const { URL } = require("url");
exports.summarize = function() {
  const joined = path.join("/a/b", "../c/file.txt");
  const b64 = Buffer.from("hello-cjs", "utf8").toString("base64");
  const u = new URL("https://example.test:8443/v1?a=1");
  return joined + "|" + b64 + "|" + u.hostname + ":" + u.port;
};
"#,
        )
        .unwrap();

        let src = r#"
import path from "node:path";
import { Buffer } from "node:buffer";
import { URL } from "node:url";
import cjsHelper from "./cjs_helper.cjs";

const ui = floatsuite.ui;
export const manifest = {
  id: "sdk-ext-probe",
  name: "SDK Ext Probe",
  tickIntervalSecs: 5,
};

export function onWsMessage(conn, msg) {
  if (msg.text === "ping") {
    return { text: "pong", note: "ws-rewritten" };
  }
  return {};
}

export function onWorkspaceOpen(info) {
  floatsuite.cache.set("ws_name", info.name);
}

export function onProxyState(state) {
  floatsuite.cache.set("proxy_running", state.running);
}

export function onTick(tick) {
  floatsuite.cache.set("last_tick", tick.seq);
}

export function onTask(name, payload, task) {
  const b = Buffer.from("abc", "utf8");
  const b2 = Buffer.from(b.toString("hex"), "hex");
  if (b2.toString("utf8") !== "abc" || !Buffer.isBuffer(b2)) {
    throw new Error("global Buffer roundtrip failed");
  }
  const p = path.basename(path.join("dir/sub", "../demo.txt"));
  const u = new URL("wss://echo.test/ws?k=1");
  const cjsOut = cjsHelper.summarize();
  if (p !== "demo.txt" || u.pathname !== "/ws" || !cjsOut.includes("/a/c/file.txt")) {
    throw new Error("node shims failed: " + p + " / " + cjsOut);
  }

  const picked = floatsuite.dialog.openFile({ title: "Pick dict" });
  if (picked !== "/tmp/dict.txt") {
    throw new Error("expected mocked dialog path, got " + JSON.stringify(picked));
  }
  const ws = floatsuite.ws.connect("wss://echo.test/ws");
  ws.send("hi");
  const msg = ws.recv();
  if (!msg || msg.text !== "mock-echo") {
    throw new Error("expected mocked ws recv, got " + JSON.stringify(msg));
  }
  ws.close();

  floatsuite.diff.open("old\n", "new\n", { title: "Check Diff" });
  floatsuite.repeater.openWs("wss://echo.test/ws", { name: "probe-ws" });
  const wsHist = floatsuite.history.wsList({ limit: 5 });
  if (!Array.isArray(wsHist)) throw new Error("history.wsList must return array");

  return { picked, msg: msg.text, cjsOut };
}

export function render() {
  return ui.page({
    title: "SDK Ext Probe",
    body: [ui.text("ok")],
  });
}
"#;
        let entry = bundle.join("index.js");
        std::fs::write(&entry, src).unwrap();

        let rep = check_plugin_source(
            entry,
            src.to_owned(),
            PluginCheckOptions {
                test_task: Some(PluginCheckTask {
                    name: "run".to_owned(),
                    payload: serde_json::json!({}),
                    title: None,
                    task_ref: None,
                }),
                test_ws: vec![PluginCheckWsMock {
                    url: Some("echo.test".to_owned()),
                    recv_messages: vec!["mock-echo".to_owned()],
                    error: None,
                }],
                test_dialog: vec![PluginCheckDialogMock {
                    kind: Some("openFile".to_owned()),
                    paths: vec!["/tmp/dict.txt".to_owned()],
                }],
                test_ws_message: Some(PluginCheckWsMessage {
                    direction: Some("c2s".to_owned()),
                    text: Some("ping".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(rep.ok, "extended SDK check_plugin must pass: {rep:?}");
        assert!(rep.hooks.on_ws_message);
        assert!(rep.hooks.on_workspace_open);
        assert!(rep.hooks.on_proxy_state);
        assert!(rep.hooks.on_tick);
        assert_eq!(rep.task_checks.len(), 1);
        assert!(rep.task_checks[0].ok);
        assert!(
            rep.post_hook_render_check.is_some(),
            "test_ws_message must run onWsMessage and post-hook render"
        );
    }

    #[test]
    fn plugin_manager_dispatches_ws_message_and_lifecycle_hooks() {
        use crate::manager::PluginManager;
        use crate::types::{
            LifecycleProxyState, LifecycleWorkspaceInfo, PluginUiContext, WsMessageHookInput,
        };
        use floatsuite_core::ws_wire::{WsDirection, WsOpcode};

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_dir = tmp.path().join("global");
        let ws_dir = tmp.path().join("ws_plugins");
        let pdir = ws_dir.join("ws-life.plugin");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("index.js"),
            r#"
export const manifest = {
  id: "ws-life",
  name: "WS & Lifecycle",
  scopes: ["wss://*.example.test/*"],
  tickIntervalSecs: 5,
};
export function onWsMessage(conn, msg) {
  if (msg.text === "DROP_ME") return { drop: true, note: "dropped" };
  if (msg.text === "hello") return { text: "hello-edited", note: "edited" };
  return {};
}
export function onWorkspaceOpen(info) {
  floatsuite.cache.set("open", info.name);
}
export function onProxyState(st) {
  floatsuite.cache.set("proxy", st.running ? st.listenAddr : "off");
}
export function onTick(t) {
  floatsuite.cache.set("tick", t.count);
}
export function onEvent(id) {
  if (id === "inspect") {
    return {
      notify: [
        floatsuite.cache.get("open", ""),
        floatsuite.cache.get("proxy", ""),
        String(floatsuite.cache.get("tick", 0)),
      ].join("|"),
    };
  }
  return {};
}
"#,
        )
        .unwrap();

        let mgr = PluginManager::new(global_dir);
        let rep = mgr.reload(Some(&ws_dir), &[]);
        assert_eq!(rep.errors, 0, "reload errors: {rep:?}");
        assert!(mgr.has_ws_message_hooks());

        let base_input = WsMessageHookInput {
            connection_id: 7,
            scheme: "wss".to_owned(),
            host: "ws.example.test".to_owned(),
            port: 443,
            path: "/chat".to_owned(),
            query: String::new(),
            direction: WsDirection::ClientToServer,
            opcode: WsOpcode::Text,
            payload: b"hello".to_vec(),
            truncated: false,
        };
        let patch_edit = mgr.run_ws_message_hooks(base_input.clone());
        assert!(!patch_edit.drop);
        assert_eq!(patch_edit.payload.as_deref(), Some(b"hello-edited".as_slice()));
        assert_eq!(patch_edit.note.as_deref(), Some("edited"));

        let mut drop_input = base_input;
        drop_input.payload = b"DROP_ME".to_vec();
        let patch_drop = mgr.run_ws_message_hooks(drop_input);
        assert!(patch_drop.drop);
        assert_eq!(patch_drop.note.as_deref(), Some("dropped"));

        mgr.dispatch_workspace_open(LifecycleWorkspaceInfo {
            root: "/tmp/demo-ws".to_owned(),
            name: "demo-ws".to_owned(),
        });
        mgr.dispatch_proxy_state(LifecycleProxyState {
            running: true,
            listen_addr: "127.0.0.1:8080".to_owned(),
            intercept_enabled: false,
        });
        let fired = mgr.dispatch_due_ticks();
        assert_eq!(fired, 1, "first dispatch_due_ticks must fire tick #1 immediately");
        assert_eq!(
            mgr.dispatch_due_ticks(),
            0,
            "second dispatch_due_ticks within 5s must be throttled"
        );

        let eff = mgr
            .dispatch_plugin_event(
                "ws-life",
                "inspect",
                serde_json::json!({}),
                PluginUiContext::default(),
            )
            .expect("inspect event");
        assert_eq!(eff.effects.notify.as_deref(), Some("demo-ws|127.0.0.1:8080|1"));
    }

    #[test]
    fn regression_buffer_openws_ws_message_scope_self_proxy_and_large_tick_interval() {
        use std::sync::{Arc, Mutex};
        use crate::host_api::PluginHostEvent;
        use crate::manager::PluginManager;
        use crate::types::{PluginUiContext, WsMessageHookInput};
        use floatsuite_core::ws_wire::{WsDirection, WsOpcode};

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_dir = tmp.path().join("global");
        let ws_dir = tmp.path().join("ws_plugins");
        let pdir = ws_dir.join("r7-regress.plugin");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("index.js"),
            r#"
export const manifest = {
  id: "r7-regress",
  name: "R7 Regression",
  scopes: ["https://*.example.test/*", "ws://127.0.0.1/*"],
  methods: ["POST"],
  contentTypes: ["application/json"],
  ignoreSelfProxy: true,
  tickIntervalSecs: 864000,
};

export function onWsMessage(conn, msg) {
  if (msg.opcode === "binary") return { note: "bin-size:" + msg.size };
  if (msg.text === "echo") return { text: "ok:" + conn.query, note: "matched" };
  return {};
}

export function onTick(t) {
  floatsuite.cache.set("big_tick", t.count);
}

export function onEvent(id) {
  if (id === "check-buffer") {
    // OOB write length clamping & UTF-8 multi-byte boundary safety
    const b = Buffer.alloc(6);
    const n1 = b.write("abcdef", 4, 10);
    if (n1 !== 2 || b.toString("utf8", 4, 6) !== "ab") throw new Error("write OOB clamp: " + n1);
    const u = Buffer.alloc(4);
    const n2 = u.write("中文"); // 6 UTF-8 bytes; only 1 char (3 bytes) fits cleanly
    if (n2 !== 3 || u.toString("utf8", 0, n2) !== "中") throw new Error("utf8 write boundary: " + n2);
    // Negative/NaN end in toString, fill(val, encoding), indexOf/includes, int16/int32, large latin1
    if (Buffer.from("hello").toString("utf8", 0, -1) !== "") throw new Error("negative end");
    const f = Buffer.alloc(4).fill("6162", "hex");
    if (f.toString("ascii") !== "abab") throw new Error("fill(str, enc): " + f.toString("hex"));
    if (!Buffer.isEncoding("base64url") || Buffer.isEncoding("bogus")) throw new Error("isEncoding");
    const num = Buffer.alloc(8);
    num.writeInt16BE(-1234, 0);
    num.writeInt16LE(-5678, 2);
    num.writeInt8(-42, 4);
    if (num.readInt16BE(0) !== -1234 || num.readInt16LE(2) !== -5678 || num.readInt8(4) !== -42) {
      throw new Error("signed int read/write mismatch");
    }
    const hay = Buffer.from("hello world");
    if (hay.indexOf("world") !== 6 || !hay.includes(0x77)) throw new Error("indexOf/includes");
    const big = Buffer.alloc(20000, 0x41);
    if (big.toString("latin1").length !== 20000) throw new Error("chunked latin1 failed");

    // repeater.openWs 2-arg form, title fallback, and scheme validation
    floatsuite.repeater.openWs("wss://api.test/ws", { name: "two-arg" });
    floatsuite.repeater.openWs({ url: "ws://api.test/ws2", title: "title-fallback" });
    let badSchemeThrew = false;
    try { floatsuite.repeater.openWs("http://api.test/not-ws"); } catch (_) { badSchemeThrew = true; }
    if (!badSchemeThrew) throw new Error("openWs must reject non-ws scheme");

    return { notify: "buffer-openws-ok" };
  }
  return {};
}
"#,
        )
        .unwrap();

        let captured_events: Arc<Mutex<Vec<PluginHostEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink = Arc::clone(&captured_events);

        let mgr = PluginManager::new(global_dir);
        mgr.set_proxy_addr(Some("127.0.0.1:8080".to_owned()));
        mgr.set_host_event_sink(Some(Arc::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
        })));
        let rep = mgr.reload(Some(&ws_dir), &[]);
        assert_eq!(rep.errors, 0, "reload errors: {rep:?}");

        // 1) onWsMessage matches wss:// against https:// scope even with HTTP POST + JSON filters!
        let ws_ok = mgr.run_ws_message_hooks(WsMessageHookInput {
            connection_id: 1,
            scheme: "wss".to_owned(),
            host: "ws.example.test".to_owned(),
            port: 443,
            path: "/live".to_owned(),
            query: "k=v".to_owned(),
            direction: WsDirection::ClientToServer,
            opcode: WsOpcode::Text,
            payload: b"echo".to_vec(),
            truncated: false,
        });
        assert_eq!(ws_ok.payload.as_deref(), Some(b"ok:k=v".as_slice()));
        assert_eq!(ws_ok.note.as_deref(), Some("matched"));

        // 2) Binary frame skips UTF-8 decode via lazy getters while still reading msg.size.
        let ws_bin = mgr.run_ws_message_hooks(WsMessageHookInput {
            connection_id: 1,
            scheme: "wss".to_owned(),
            host: "ws.example.test".to_owned(),
            port: 443,
            path: "/live".to_owned(),
            query: String::new(),
            direction: WsDirection::ServerToClient,
            opcode: WsOpcode::Binary,
            payload: vec![0xff, 0x00, 0xfe, 0x01],
            truncated: false,
        });
        assert_eq!(ws_bin.note.as_deref(), Some("bin-size:4"));

        // 3) ignoreSelfProxy blocks onWsMessage targeting the proxy's own listen address.
        let ws_self = mgr.run_ws_message_hooks(WsMessageHookInput {
            connection_id: 2,
            scheme: "ws".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 8080,
            path: "/self".to_owned(),
            query: String::new(),
            direction: WsDirection::ClientToServer,
            opcode: WsOpcode::Text,
            payload: b"echo".to_vec(),
            truncated: false,
        });
        assert!(ws_self.payload.is_none() && ws_self.note.is_none());

        // 4) Large tickIntervalSecs (10 days) must never panic on Instant subtraction underflow.
        assert_eq!(mgr.dispatch_due_ticks(), 1);
        assert_eq!(mgr.dispatch_due_ticks(), 0);

        // 5) Buffer shim & repeater.openWs checks.
        let eff = mgr
            .dispatch_plugin_event(
                "r7-regress",
                "check-buffer",
                serde_json::json!({}),
                PluginUiContext::default(),
            )
            .expect("check-buffer event");
        assert_eq!(eff.effects.notify.as_deref(), Some("buffer-openws-ok"));

        let open_ws_names: Vec<Option<String>> = captured_events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PluginHostEvent::OpenWsRepeater(spec) => Some(spec.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            open_ws_names,
            vec![Some("two-arg".to_owned()), Some("title-fallback".to_owned())]
        );

        // 6) check_plugin reports unreached onWsMessage when test_ws_message is omitted.
        let entry_path = pdir.join("index.js");
        let src = std::fs::read_to_string(&entry_path).unwrap();
        let chk = check_plugin_source(entry_path, src, PluginCheckOptions::default());
        assert!(chk.ok);
        assert!(
            chk.unreached_hooks.iter().any(|h| h == "onWsMessage"),
            "expected onWsMessage in unreached_hooks: {:?}",
            chk.unreached_hooks
        );
    }

    #[test]
    fn run_plugin_script_executes_external_js_with_attached_plugin_mocks_and_assertions() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "floatsuite_run_plugin_script_attached_{}_{nanos}",
            std::process::id()
        ));
        let pdir = dir.join("demo-scanner");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("package.json"),
            r#"{"name":"demo-scanner","main":"index.js"}"#,
        )
        .unwrap();
        std::fs::write(
            pdir.join("index.js"),
            r#"
export const manifest = {
  id: "demo-scanner",
  name: "Demo Scanner",
  version: "0.1.0",
  ui: { page: true }
};

export function render(ctx) {
  const { ui } = floatsuite;
  const saved = floatsuite.data.readJson("state.json") ?? { hits: 0 };
  const count = saved.hits ?? 0;
  return ui.page({
    title: "Demo Scanner",
    body: [
      ui.stat("Hits", String(count)),
      ui.input("target", { value: ctx.values?.target ?? "" }),
      ui.button("Probe", "probe"),
    ],
  });
}

export async function onEvent(id, payload, ctx) {
  if (id === "probe") {
    const resp = await floatsuite.http.get("https://target.test/health");
    const prev = floatsuite.data.readJson("state.json")?.hits ?? 0;
    const next = prev + (resp.status === 200 ? 1 : 0);
    floatsuite.data.writeJson("state.json", { hits: next });
    return { notify: `status:${resp.status}`, setValues: { target: "https://target.test" } };
  }
  return null;
}

export function onRequest(req) {
  if (req.path === "/ping") {
    return { setHeaders: { "X-Demo": "ok" } };
  }
  return null;
}
"#,
        )
        .unwrap();

        let helper_script = dir.join("helper.js");
        std::fs::write(&helper_script, "export const EXPECTED_HEADER = 'ok';\n").unwrap();
        let main_script = dir.join("test_demo.js");
        std::fs::write(
            &main_script,
            r#"
import { EXPECTED_HEADER } from "./helper.js";
import * as mod from "floatsuite:plugin";

assert.equal(mod.manifest.id, "demo-scanner");
assert.equal(plugin.id, "demo-scanner");

const before = plugin.render();
assert.ok(before.ok, "initial render should pass schema validation");
assert.equal(before.page.title, "Demo Scanner");

const reqPatch = plugin.callRequest({ method: "GET", host: "target.test", path: "/ping" });
assert.equal(reqPatch.setHeaders["X-Demo"], EXPECTED_HEADER);

const ev = await plugin.callEvent("probe", {});
assert.equal(ev.notify, "status:200");
assert.equal(plugin.values.target, "https://target.test");

const after = plugin.render();
assert.ok(after.ok, "post-event render should pass schema validation");
assert.equal(after.page.body[0].value, "1");
console.log("all demo assertions passed");
export default { hits: Number(after.page.body[0].value), target: plugin.values.target };
"#,
        )
        .unwrap();

        let rep = run_plugin_script(PluginScriptRunOptions {
            plugin_dir: Some(pdir.clone()),
            script_path: Some(main_script.clone()),
            script_source: std::fs::read_to_string(&main_script).unwrap(),
            timeout_ms: Some(10_000),
            allow_live_http: false,
            allow_live_exec: false,
            test_http: vec![PluginCheckHttpMock {
                method: Some("GET".to_owned()),
                url: Some("target.test/health".to_owned()),
                status: Some(200),
                headers: HashMap::new(),
                body: Some("ok".to_owned()),
            }],
            ..Default::default()
        });
        assert!(rep.ok, "script run failed: {rep:?}");
        assert_eq!(rep.plugin_id.as_deref(), Some("demo-scanner"));
        assert_eq!(
            rep.result,
            Some(serde_json::json!({ "hits": 1, "target": "https://target.test" }))
        );
        assert!(
            rep.logs
                .iter()
                .any(|l| l.message.contains("all demo assertions passed")),
            "expected console.log captured in logs: {:?}",
            rep.logs
        );

        // Also test standalone directory check with `test_script` (non-.plugin Git repo directory).
        let chk = check_plugin_dir_with_options(
            &pdir,
            PluginCheckOptions {
                test_http: vec![PluginCheckHttpMock {
                    method: Some("GET".to_owned()),
                    url: Some("target.test/health".to_owned()),
                    status: Some(200),
                    headers: HashMap::new(),
                    body: Some("ok".to_owned()),
                }],
                test_script: Some(
                    r#"
const res = await plugin.callEvent("probe", {});
assert.equal(res.notify, "status:200");
export default { verified: true };
"#
                    .to_owned(),
                ),
                ..Default::default()
            },
        );
        assert!(chk.ok, "check_plugin_dir_with_options failed: {chk:?}");
        let sc = chk.script_check.expect("script_check must be populated");
        assert!(sc.ok);
        assert_eq!(sc.result, Some(serde_json::json!({ "verified": true })));

        // Failing assertion in `test_script` fails overall check with stage_failed = "test_script".
        let bad = check_plugin_dir_with_options(
            &pdir,
            PluginCheckOptions {
                test_script: Some(r#"assert.equal(1, 2, "intentional mismatch");"#.to_owned()),
                ..Default::default()
            },
        );
        assert!(!bad.ok);
        assert_eq!(bad.stage_failed.as_deref(), Some("test_script"));
        assert!(
            bad.errors
                .iter()
                .any(|e| e.contains("intentional mismatch")),
            "expected assertion error: {:?}",
            bad.errors
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_plugin_script_standalone_without_plugin_supports_floatsuite_crypto_and_rejects_plugin_import() {
        let ok_rep = run_plugin_script(PluginScriptRunOptions {
            script_source: r#"
const h = floatsuite.crypto.sha256("floatsuite");
assert.equal(h.length, 64);
assert.ok(floatsuite.encoding.base64Encode("abc") === "YWJj");
export default { hashLen: h.length };
"#
            .to_owned(),
            ..Default::default()
        });
        assert!(ok_rep.ok, "standalone script failed: {ok_rep:?}");
        assert_eq!(ok_rep.result, Some(serde_json::json!({ "hashLen": 64 })));

        let err_rep = run_plugin_script(PluginScriptRunOptions {
            script_source: r#"import * as p from "floatsuite:plugin"; export default p;"#.to_owned(),
            ..Default::default()
        });
        assert!(!err_rep.ok);
        assert!(
            err_rep
                .error
                .as_deref()
                .unwrap_or("")
                .contains("floatsuite:plugin"),
            "expected clear error for missing --plugin: {err_rep:?}"
        );
    }
}
