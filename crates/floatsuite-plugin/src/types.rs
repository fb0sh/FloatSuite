//! Public data structures shared between `floatsuite-plugin`, `floatsuite-proxy`, and `floatsuite-app`.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Default per-plugin body size ceiling (1 MiB) when `manifest.maxBodyBytes` is omitted.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;
/// Hard ceiling for plugin body inspection matching `MAX_CAPTURE_BODY_BYTES` (10 MiB).
pub const HARD_MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Default priority when `manifest.priority` is omitted (lower runs first).
pub const DEFAULT_PRIORITY: i32 = 100;

/// Where a discovered plugin file lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginOrigin {
    Global,
    Workspace,
}

/// Maximum number of explicit `group` path segments accepted per plugin action.
pub const MAX_ACTION_GROUP_DEPTH: usize = 3;

/// UI context where a plugin right-click action can appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionTarget {
    #[serde(rename = "history")]
    History,
    #[serde(rename = "history.request")]
    HistoryRequest,
    #[serde(rename = "history.response")]
    HistoryResponse,
    #[serde(rename = "proxy")]
    Proxy,
    #[serde(rename = "proxy.request")]
    ProxyRequest,
    #[serde(rename = "proxy.response")]
    ProxyResponse,
    #[serde(rename = "repeater")]
    Repeater,
    #[serde(rename = "repeater.response")]
    RepeaterResponse,
    #[serde(rename = "file")]
    File,
    #[serde(rename = "folder")]
    Folder,
    #[serde(rename = "editor")]
    Editor,
}

impl ActionTarget {
    /// Parses a JS target identifier (case-insensitive), accepting `"repeater.request"` as an
    /// alias for [`Self::Repeater`].
    pub fn parse_js(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "history" => Some(Self::History),
            "history.request" => Some(Self::HistoryRequest),
            "history.response" => Some(Self::HistoryResponse),
            "proxy" => Some(Self::Proxy),
            "proxy.request" => Some(Self::ProxyRequest),
            "proxy.response" => Some(Self::ProxyResponse),
            "repeater" | "repeater.request" => Some(Self::Repeater),
            "repeater.response" => Some(Self::RepeaterResponse),
            "file" => Some(Self::File),
            "folder" => Some(Self::Folder),
            "editor" => Some(Self::Editor),
            _ => None,
        }
    }

    /// Canonical JS identifier exposed in `onAction(actionId, ctx).target`.
    pub const fn as_js_str(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::HistoryRequest => "history.request",
            Self::HistoryResponse => "history.response",
            Self::Proxy => "proxy",
            Self::ProxyRequest => "proxy.request",
            Self::ProxyResponse => "proxy.response",
            Self::Repeater => "repeater",
            Self::RepeaterResponse => "repeater.response",
            Self::File => "file",
            Self::Folder => "folder",
            Self::Editor => "editor",
        }
    }

    /// Returns `true` when this target lives in a dense host menu (row/tree/editor) where
    /// plugin actions default to folding under a single top-level `插件 ▸` submenu.
    pub const fn is_dense_host_menu(self) -> bool {
        matches!(
            self,
            Self::History | Self::Proxy | Self::File | Self::Folder | Self::Editor
        )
    }

    /// Returns `true` when the UI target can carry a text selection (`ctx.selection`).
    pub const fn supports_selection(self) -> bool {
        matches!(
            self,
            Self::HistoryRequest
                | Self::HistoryResponse
                | Self::ProxyRequest
                | Self::ProxyResponse
                | Self::Repeater
                | Self::RepeaterResponse
                | Self::Editor
        )
    }

    /// Canonical `req.origin` value (`"proxy"` / `"repeater"` / `"history"`) for requests
    /// handed to `onAction(actionId, ctx)`.
    pub const fn request_origin(self) -> &'static str {
        match self {
            Self::Repeater | Self::RepeaterResponse => "repeater",
            Self::History | Self::HistoryRequest | Self::HistoryResponse => "history",
            Self::Proxy
            | Self::ProxyRequest
            | Self::ProxyResponse
            | Self::File
            | Self::Folder
            | Self::Editor => "proxy",
        }
    }
}

/// How a plugin action should be nested inside a host context menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPlacement {
    /// Follow host default: dense host menus fold under `插件 ▸`; payload/debug panes group
    /// directly by plugin at the first level.
    #[default]
    Auto,
    /// Force placement under the `插件 ▸` wrapper even in payload/debug panes.
    PluginRoot,
    /// Promote into the current menu's top level (subject to the per-plugin max-2 top slot cap).
    Top,
}

impl ActionPlacement {
    pub fn parse_js(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "plugin_root" | "pluginroot" | "submenu" => Some(Self::PluginRoot),
            "top" | "root" => Some(Self::Top),
            _ => None,
        }
    }
}

/// Optional per-target override inside `manifest.actions[].targets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionTargetBinding {
    pub target: ActionTarget,
    #[serde(default)]
    pub group: Option<Vec<String>>,
    #[serde(default)]
    pub placement: Option<ActionPlacement>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub order: Option<i32>,
}

/// Default sort order for plugin actions within the same menu level.
pub const DEFAULT_ACTION_ORDER: i32 = 100;

fn default_action_order() -> i32 {
    DEFAULT_ACTION_ORDER
}

/// Single context-menu action declared by a plugin's `manifest.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActionSpec {
    pub id: String,
    pub title: String,
    pub targets: Vec<ActionTarget>,
    #[serde(default)]
    pub bindings: Vec<ActionTargetBinding>,
    #[serde(default)]
    pub group: Vec<String>,
    #[serde(default)]
    pub placement: ActionPlacement,
    #[serde(default = "default_action_order")]
    pub order: i32,
    #[serde(default)]
    pub danger: bool,
    #[serde(default, rename = "separatorBefore")]
    pub separator_before: bool,
    #[serde(default, rename = "requiresSelection")]
    pub requires_selection: bool,
}

/// Effective action metadata resolved for a specific [`ActionTarget`] (merging any per-target
/// binding overrides with action-level defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPluginMenuAction {
    pub plugin_id: String,
    pub plugin_name: String,
    pub action_id: String,
    pub title: String,
    pub group: Vec<String>,
    pub placement: ActionPlacement,
    pub order: i32,
    pub danger: bool,
    pub separator_before: bool,
    pub requires_selection: bool,
}

impl PluginActionSpec {
    /// Resolves this action for `target`, honoring explicit target bindings/declarations first
    /// and falling back consistently across paired HTTP message targets (`Proxy` ↔ `ProxyRequest`,
    /// `Proxy` → `ProxyResponse`, `History` ↔ `HistoryRequest`, `History` → `HistoryResponse`,
    /// `Repeater` → `RepeaterResponse`) so plugins targeting HTTP messages work across every
    /// packet surface without requiring boilerplate repetition.
    pub fn resolve_for_target(
        &self,
        plugin_id: &str,
        plugin_name: &str,
        target: ActionTarget,
    ) -> Option<ResolvedPluginMenuAction> {
        let direct_binding = self.bindings.iter().find(|b| b.target == target);
        let direct_match = direct_binding.is_some() || self.targets.contains(&target);

        let fallback = if direct_match {
            None
        } else {
            match target {
                ActionTarget::ProxyRequest | ActionTarget::ProxyResponse => {
                    Some(ActionTarget::Proxy)
                }
                ActionTarget::HistoryRequest | ActionTarget::HistoryResponse => {
                    Some(ActionTarget::History)
                }
                ActionTarget::RepeaterResponse => Some(ActionTarget::Repeater),
                ActionTarget::History if !self.requires_selection => {
                    Some(ActionTarget::HistoryRequest)
                }
                ActionTarget::Proxy if !self.requires_selection => {
                    Some(ActionTarget::ProxyRequest)
                }
                _ => None,
            }
        };

        let binding = direct_binding.or_else(|| {
            fallback.and_then(|fb| self.bindings.iter().find(|b| b.target == fb))
        });
        let matched = direct_match
            || fallback.is_some_and(|fb| binding.is_some() || self.targets.contains(&fb));
        if !matched {
            return None;
        }
        let title = binding
            .and_then(|b| b.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.title.clone());
        let group = binding
            .and_then(|b| b.group.clone())
            .unwrap_or_else(|| self.group.clone());
        let placement = binding
            .and_then(|b| b.placement)
            .unwrap_or(self.placement);
        let order = binding.and_then(|b| b.order).unwrap_or(self.order);
        Some(ResolvedPluginMenuAction {
            plugin_id: plugin_id.to_owned(),
            plugin_name: plugin_name.to_owned(),
            action_id: self.id.clone(),
            title,
            group,
            placement,
            order,
            danger: self.danger,
            separator_before: self.separator_before,
            requires_selection: self.requires_selection,
        })
    }
}

/// Parsed metadata exported as `export const manifest = { ... }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default, rename = "contentTypes")]
    pub content_types: Vec<String>,
    #[serde(default = "default_max_body_bytes", rename = "maxBodyBytes")]
    pub max_body_bytes: usize,
    #[serde(default)]
    pub actions: Vec<PluginActionSpec>,
    /// When `true` (default), traffic targeting FloatSuite's own local proxy listen address is
    /// skipped automatically to prevent self-loop noise.
    #[serde(default = "default_true", rename = "ignoreSelfProxy")]
    pub ignore_self_proxy: bool,
    /// When `true`, `onRequest`/`onResponse` run in observation-only mode without applying wire
    /// mutations or copying modified request/response bodies.
    #[serde(default, rename = "observeOnly")]
    pub observe_only: bool,
    /// Optional periodic lifecycle tick interval in seconds (`onTick(tick)` hook; clamped >= 5s).
    #[serde(default, rename = "tickIntervalSecs")]
    pub tick_interval_secs: Option<u64>,
}

fn default_priority() -> i32 {
    DEFAULT_PRIORITY
}

fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

/// Load status of a discovered plugin file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginStatus {
    Loaded,
    Error(String),
}

/// Severity level for plugin logs emitted via `fs.log.*` or runtime errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginLogLevel {
    Info,
    Warn,
    Error,
}

/// Single log line recorded for a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLogEntry {
    #[serde(default)]
    pub seq: u64,
    pub timestamp_ms: i64,
    pub level: PluginLogLevel,
    pub message: String,
}

/// Snapshot of a plugin's state and metrics for UI display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    pub manifest: PluginManifest,
    pub origin: PluginOrigin,
    pub path: PathBuf,
    /// Root `.plugin/` directory when loaded as a directory bundle (`None` for legacy single files).
    pub bundle_dir: Option<PathBuf>,
    /// `true` when this workspace plugin entry is a symlink (e.g. linked from `~/.floatsuite/plugins/`).
    pub is_symlink: bool,
    pub enabled: bool,
    pub status: PluginStatus,
    pub has_request_hook: bool,
    pub has_response_hook: bool,
    pub has_action_hook: bool,
    pub has_render_hook: bool,
    pub has_event_hook: bool,
    pub has_search_hook: bool,
    pub hits: u64,
    pub total_us: u64,
    pub last_error: Option<String>,
}

/// Read-only catalog entry representing a `.plugin/` bundle inside `~/.floatsuite/plugins/`.
///
/// Global plugins do not auto-execute in workspaces; users explicitly opt-in per workspace via a
/// symlink in `<workspace>/.floatsuite/plugins/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalPluginCatalogItem {
    /// Directory name (e.g. `"shiro-detect.plugin"`).
    pub dir_name: String,
    /// Full path to `~/.floatsuite/plugins/<dir_name>`.
    pub bundle_dir: PathBuf,
    /// Path to `<bundle_dir>/index.js`.
    pub entry_path: PathBuf,
    /// Whether `index.js` exists inside the bundle.
    pub has_entry: bool,
    /// Best-effort statically extracted display name (no JS execution).
    pub display_name: String,
    /// Best-effort statically extracted description (no JS execution).
    pub description: String,
    /// Whether this global bundle is currently symlinked into the active workspace's
    /// `.floatsuite/plugins/` directory.
    pub linked_in_workspace: bool,
}

/// Query parameters passed to a plugin's optional `export function onSearch(query, ctx)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSearchQuery {
    pub query: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub limit: usize,
}

/// Raw JSON item returned by a plugin's `onSearch(query, ctx)` export.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawPluginSearchHit {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub history_id: Option<i64>,
    #[serde(default)]
    pub file_path: Option<String>,
}

/// Unified search hit returned by [`crate::PluginManager::search_plugins`] (covers plugin
/// metadata/logs AND custom `onSearch` results).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSearchHit {
    pub plugin_id: String,
    pub plugin_name: String,
    pub bundle_dir: Option<PathBuf>,
    pub plugin_path: PathBuf,
    pub title: String,
    pub subtitle: Option<String>,
    pub snippet: String,
    pub highlight: std::ops::Range<usize>,
    pub event_id: Option<String>,
    pub payload: serde_json::Value,
    pub history_id: Option<i64>,
    pub file_path: Option<String>,
}

/// Summary of a reload pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReloadReport {
    pub loaded: usize,
    pub errors: usize,
}

/// Header mutation semantics returned by a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderEdit {
    /// Complete replacement list produced when a plugin mutates and returns the input `req`/`resp`.
    FullReplace(Vec<(String, String)>),
    /// Case-insensitive partial patch (`None` deletes matching header; `Some(vals)` sets/replaces).
    Patch(Vec<(String, Option<Vec<String>>)>),
}

/// Lightweight metadata checked on the Rust fast path before entering QuickJS for `onRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHookMeta {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub content_type: Option<String>,
    pub body_len: usize,
}

/// Full input handed to `onRequest` (with `Arc<[u8]>` body lazily read only if accessed in JS).
#[derive(Debug, Clone)]
pub struct RequestHookInput {
    pub meta: RequestHookMeta,
    pub headers: Vec<(String, String)>,
    pub body: Arc<[u8]>,
}

/// Concrete request modifications requested by `onRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestMutation {
    pub method: Option<String>,
    pub path: Option<String>,
    pub query: Option<String>,
    pub headers: Option<HeaderEdit>,
    pub body: Option<Vec<u8>>,
    pub auto_content_length: bool,
}

/// Outcome of running the `onRequest` plugin chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestPatch {
    Pass,
    Drop,
    Modify(RequestMutation),
}

/// Lightweight metadata checked on the Rust fast path before buffering/entering JS for `onResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHookMeta {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<usize>,
}

/// Full input handed to `onResponse` (body bytes shared via `Arc<[u8]>` and lazily decoded in JS).
#[derive(Debug, Clone)]
pub struct ResponseHookInput {
    pub req_meta: RequestHookMeta,
    pub req_headers: Vec<(String, String)>,
    pub req_body: Arc<[u8]>,
    pub status: u16,
    pub reason: String,
    pub resp_headers: Vec<(String, String)>,
    pub resp_body: Arc<[u8]>,
    pub content_encoding: Option<String>,
}

/// Outcome of running the `onResponse` plugin chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponsePatch {
    pub status: Option<u16>,
    pub reason: Option<String>,
    pub headers: Option<HeaderEdit>,
    pub body: Option<Vec<u8>>,
    pub auto_content_length: bool,
    pub tags: Vec<String>,
    pub note: Option<String>,
}

impl ResponsePatch {
    /// Returns whether any wire-level response field (status, reason, headers, body) was altered.
    pub fn modifies_wire(&self) -> bool {
        self.status.is_some()
            || self.reason.is_some()
            || self.headers.is_some()
            || self.body.is_some()
    }
}

/// Request payload passed to `onAction(actionId, ctx)`.
#[derive(Debug, Clone)]
pub struct ActionRequestData {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Arc<[u8]>,
}

/// Response payload passed to `onAction(actionId, ctx)`.
#[derive(Debug, Clone)]
pub struct ActionResponseData {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Arc<[u8]>,
    pub content_encoding: Option<String>,
}

/// Workspace file payload passed to `onAction(actionId, ctx)` for `ActionTarget::File` / `Editor`.
#[derive(Debug, Clone)]
pub struct ActionFileData {
    pub path: PathBuf,
    pub relative_path: String,
    pub name: String,
    pub bytes: Arc<[u8]>,
}

/// Workspace folder payload passed to `onAction(actionId, ctx)` for `ActionTarget::Folder`.
#[derive(Debug, Clone)]
pub struct ActionFolderData {
    pub path: PathBuf,
    pub relative_path: String,
    pub name: String,
}

/// History row metadata passed to `onAction(actionId, ctx)` when invoked from History.
#[derive(Debug, Clone)]
pub struct ActionHistoryData {
    pub id: i64,
    pub note: String,
    pub tags: Vec<String>,
}

/// Context passed into `onAction(actionId, ctx)`.
#[derive(Debug, Clone)]
pub struct ActionContext {
    pub target: ActionTarget,
    pub history: Option<ActionHistoryData>,
    pub request: Option<ActionRequestData>,
    pub response: Option<ActionResponseData>,
    pub file: Option<ActionFileData>,
    pub folder: Option<ActionFolderData>,
    pub selection: Option<String>,
}

/// In-place mutation applied to the active Repeater tab or Proxy Intercept editor when
/// `ActionEffects.replace_repeater` / `ActionEffects.replace_proxy` is set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepeaterMutation {
    pub raw: Option<String>,
    pub scheme: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub query: Option<String>,
    pub headers: Option<HeaderEdit>,
    pub body: Option<Vec<u8>>,
    pub auto_content_length: Option<bool>,
}

/// Spec for opening a new Repeater tab from a plugin action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRepeaterSpec {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub name: Option<String>,
}

/// Spec for opening a new `.ws` WebSocket Repeater tab from a plugin (`floatsuite.repeater.openWs`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewWsRepeaterSpec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub subprotocols: Vec<String>,
    pub name: Option<String>,
}

/// Spec for opening FloatSuite's side-by-side / unified text Diff viewer (`floatsuite.diff.open`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenDiffSpec {
    pub title: Option<String>,
    pub left_title: Option<String>,
    pub right_title: Option<String>,
    pub left: String,
    pub right: String,
}

/// Kind of native OS file/folder dialog requested via `floatsuite.dialog.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginDialogKind {
    OpenFile,
    OpenFiles,
    OpenFolder,
    SaveFile,
}

/// File extension filter group for `floatsuite.dialog.*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDialogFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

/// Parameters passed to [`crate::DialogProvider::pick`] when a plugin opens a native file dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDialogRequest {
    pub kind: PluginDialogKind,
    pub title: Option<String>,
    pub default_dir: Option<PathBuf>,
    pub default_name: Option<String>,
    pub filters: Vec<PluginDialogFilter>,
}

/// Metadata passed to `onWsMessage(conn, msg)` describing the WebSocket connection & frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsMessageHookInput {
    pub connection_id: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: String,
    pub direction: floatsuite_core::ws_wire::WsDirection,
    pub opcode: floatsuite_core::ws_wire::WsOpcode,
    pub payload: Vec<u8>,
    pub truncated: bool,
}

/// Optional mutations returned by `onWsMessage(conn, msg)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WsMessagePatch {
    pub drop: bool,
    pub payload: Option<Vec<u8>>,
    pub opcode: Option<floatsuite_core::ws_wire::WsOpcode>,
    pub note: Option<String>,
}

/// Payload passed to `onWorkspaceOpen(info)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleWorkspaceInfo {
    pub root: String,
    pub name: String,
}

/// Payload passed to `onProxyState(state)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleProxyState {
    pub running: bool,
    pub listen_addr: String,
    pub intercept_enabled: bool,
}

/// Payload passed to `onTick(tick)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleTickInfo {
    pub count: u64,
    pub now_ms: i64,
    pub interval_secs: u64,
}

/// Spec for saving a workspace-relative file from a plugin action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFileSpec {
    pub relative_path: String,
    pub bytes: Vec<u8>,
    pub overwrite: bool,
    pub open: bool,
}

/// Spec for sending a prompt and/or contextual payload to the built-in AI assistant sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendToAiSpec {
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default, rename = "contextLabel")]
    pub context_label: Option<String>,
    #[serde(default, rename = "autoSend")]
    pub auto_send: bool,
}

/// Spec for sending a command to the workspace floating terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendToTerminalSpec {
    pub command: String,
    #[serde(default)]
    pub run: bool,
    #[serde(default, rename = "newTab")]
    pub new_tab: bool,
}

/// Spec for switching to the History tab and optionally filtering its rows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpenHistorySpec {
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default, rename = "statusClass")]
    pub status_class: Option<String>,
}

/// Spec for opening a workspace-relative file inside a workbench tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFileSpec {
    #[serde(rename = "relativePath")]
    pub relative_path: String,
}

/// Spec for opening `.floatsuite/data.db` in the read-only SQLite viewer and optionally focusing a table.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpenDatabaseSpec {
    #[serde(default)]
    pub table: Option<String>,
}

/// Spec for opening another plugin's tab and optionally dispatching an `onEvent` handoff payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenPluginSpec {
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    #[serde(default, rename = "eventId")]
    pub event_id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

fn default_true_notice() -> bool {
    true
}

/// Navigation or callback target triggered when clicking a notification card or action button.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PluginNoticeTarget {
    /// Explicitly disables click navigation on the notice card (`onClick: false` / `"none"`).
    None,
    /// Opens a plugin's UI page (defaults to the owning plugin when `plugin_id` is omitted)
    /// and optionally dispatches `onEvent(event, payload, ctx)` so the plugin can focus an item.
    Plugin {
        #[serde(default, rename = "pluginId")]
        plugin_id: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
    },
    /// Opens `history.flow`, optionally filtering rows and/or selecting a specific flow `id`.
    History {
        #[serde(default)]
        id: Option<i64>,
        #[serde(default)]
        search: Option<String>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default, rename = "statusClass")]
        status_class: Option<String>,
    },
    /// Opens `stream.proxy`.
    Proxy,
    /// Opens the Plugins manager tab (optionally focusing `plugin_id`).
    Plugins {
        #[serde(default, rename = "pluginId")]
        plugin_id: Option<String>,
    },
    /// Opens `.floatsuite/site` (or a safe workspace-relative subdirectory/file inside it).
    Site {
        #[serde(default)]
        path: Option<String>,
    },
    /// Opens a workspace-relative file inside a workbench tab.
    File {
        path: String,
    },
    /// Opens a SQLite database under `.floatsuite/data/` (optionally focusing `table`).
    Database {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        table: Option<String>,
    },
    /// Opens the Settings tab (optionally focusing `section`: `ai` / `proxy` / `workbench` / `plugins`).
    Settings {
        #[serde(default)]
        section: Option<String>,
    },
    /// Dispatches `onEvent("notice:<action_id>", { noticeId, key, actionId, payload }, ctx)` on the
    /// owning plugin (optionally opening the plugin page first when `open_page` is `true`).
    Event {
        #[serde(rename = "actionId")]
        action_id: String,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default, rename = "openPage")]
        open_page: bool,
    },
}

/// Interactive button attached to a plugin notice popup / Notice Center item.
///
/// Clicking the button either navigates directly to `target` (when set) or dispatches
/// `onEvent("notice:" + action.id, { noticeId, key, actionId, payload }, ctx)` to the owning plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginNoticeAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub variant: PluginUiButtonVariant,
    #[serde(default)]
    pub payload: serde_json::Value,
    /// When `true` (default), clicking this button also dismisses the floating popup card
    /// (the notice remains in history unless `remove` is `true`).
    #[serde(default = "default_true_notice")]
    pub dismiss: bool,
    /// When `true`, clicking this button removes the notice from the Notice Center completely.
    #[serde(default)]
    pub remove: bool,
    /// Optional direct navigation target (`target` / `onClick` / `navigate`) executed instead of
    /// only firing `onEvent("notice:<id>")`.
    #[serde(default)]
    pub target: Option<PluginNoticeTarget>,
}

/// Rich interactive notification pushed by a plugin via `fs.notice.push(...)` or returned via
/// `ActionEffects.notice`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginNoticeSpec {
    /// Optional stable key scoped to the plugin for in-place upsert / progress updates.
    #[serde(default)]
    pub key: Option<String>,
    /// Optional short heading (defaults to plugin name when omitted).
    #[serde(default)]
    pub title: Option<String>,
    /// Primary notification body text.
    pub message: String,
    #[serde(default)]
    pub tone: PluginUiTone,
    /// When `true`, the bottom-right floating popup stays open until explicitly dismissed.
    #[serde(default)]
    pub sticky: bool,
    /// Optional auto-hide timeout in milliseconds for the floating popup (default 5000 ms).
    #[serde(default, rename = "durationMs")]
    pub duration_ms: Option<u64>,
    /// Optional progress ratio (`0.0..=1.0`) rendered as a progress bar inside the notice card.
    #[serde(default)]
    pub progress: Option<f64>,
    /// Optional short counter/badge label rendered on the notice card (e.g. `"3"`, `"高危"`).
    #[serde(default)]
    pub badge: Option<String>,
    /// Whether this notice increments the bottom-right unread badge (defaults to `true`).
    #[serde(default = "default_true_notice", rename = "countUnread")]
    pub count_unread: bool,
    /// Up to 3 interactive action buttons rendered on the notice card.
    #[serde(default)]
    pub actions: Vec<PluginNoticeAction>,
    /// Optional navigation / callback target executed when the user clicks the notification card.
    /// When omitted (`None`), clicking a plugin-sourced notification defaults to opening the
    /// owning plugin's page; set to `Some(PluginNoticeTarget::None)` (`onClick: false`) to disable.
    #[serde(default, rename = "onClick")]
    pub on_click: Option<PluginNoticeTarget>,
}

/// Partial in-place update emitted by `fs.notice.update(key, patch)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginNoticePatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub tone: Option<PluginUiTone>,
    #[serde(default)]
    pub sticky: Option<bool>,
    #[serde(default, rename = "durationMs")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub progress: Option<f64>,
    #[serde(default, rename = "clearProgress")]
    pub clear_progress: bool,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default, rename = "clearBadge")]
    pub clear_badge: bool,
    #[serde(default)]
    pub actions: Option<Vec<PluginNoticeAction>>,
    #[serde(default, rename = "onClick")]
    pub on_click: Option<PluginNoticeTarget>,
    #[serde(default, rename = "clearOnClick")]
    pub clear_on_click: bool,
    /// When `true`, re-opens the floating popup card if it was previously auto-hidden/closed.
    #[serde(default, rename = "reopenPopup")]
    pub reopen_popup: bool,
}

/// Compact trailing badge shown on a plugin's sidebar item via `floatsuite.badge.set(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBadgeSpec {
    pub text: String,
    #[serde(default)]
    pub tone: PluginUiTone,
}

/// Structured effects returned by `onAction(actionId, ctx)` or `onEvent(eventId, payload, ctx)`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionEffects {
    pub notify: Option<String>,
    pub notice: Option<PluginNoticeSpec>,
    pub copy: Option<String>,
    pub replace_selection: Option<String>,
    pub replace_repeater: Option<RepeaterMutation>,
    pub replace_proxy: Option<RepeaterMutation>,
    pub open_repeater: Option<NewRepeaterSpec>,
    pub save_file: Option<SaveFileSpec>,
    pub send_to_ai: Option<SendToAiSpec>,
    pub send_to_terminal: Option<SendToTerminalSpec>,
    pub open_history: Option<OpenHistorySpec>,
    pub open_file: Option<OpenFileSpec>,
    pub open_database: Option<OpenDatabaseSpec>,
    pub open_plugin: Option<OpenPluginSpec>,
}

/// Hard node-count ceiling for a single declarative plugin UI page.
pub const MAX_PLUGIN_UI_NODES: usize = 4000;
/// Hard nesting depth ceiling for declarative plugin UI trees.
pub const MAX_PLUGIN_UI_DEPTH: usize = 16;
/// Maximum number of table rows rendered per declarative table node.
pub const MAX_PLUGIN_TABLE_ROWS: usize = 500;
/// Maximum nesting depth for declarative plugin page right-click context submenus.
pub const MAX_PLUGIN_UI_MENU_DEPTH: usize = 4;

/// Top-level layout mode for a declarative plugin page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiPageLayout {
    /// Classic centered scrollable dashboard (max-width 980px).
    #[default]
    Centered,
    /// Full-bleed workbench viewport (ideal for split panes, master-detail tables, and inspectors).
    Full,
}

/// Split orientation for declarative `split` containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiSplitDirection {
    #[default]
    Horizontal,
    Vertical,
}

/// Flex direction for declarative `box` containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiBoxDirection {
    #[default]
    Column,
    Row,
}

/// Display mode for declarative `httpView` nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiHttpMode {
    #[default]
    Raw,
    Pretty,
    Headers,
}

/// Single entry (or nested submenu) inside a declarative right-click `contextMenu`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiMenuItem {
    #[serde(default)]
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_string_lenient")]
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub danger: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, rename = "separatorBefore", alias = "separator")]
    pub separator_before: bool,
    #[serde(default)]
    pub children: Vec<PluginUiMenuItem>,
}

/// Lightweight HTTP request descriptor attached to a plugin UI row/node so right-clicking it
/// automatically unlocks built-in module actions (Repeater / AI / Terminal / History / cURL) and
/// other plugins' `onAction` menus.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiRequestRef {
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
    pub headers: std::collections::HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// Lightweight HTTP response descriptor attached alongside [`PluginUiRequestRef`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiResponseRef {
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub body: Option<String>,
}

/// Structured cross-module context attached to a table row or declarative UI node.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiItemContext {
    #[serde(default)]
    pub request: Option<PluginUiRequestRef>,
    #[serde(default)]
    pub response: Option<PluginUiResponseRef>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

impl PluginUiItemContext {
    pub fn is_empty(&self) -> bool {
        self.request.is_none()
            && self.response.is_none()
            && self.text.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.host.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.url.as_deref().is_none_or(|s| s.trim().is_empty())
    }
}

/// Single tab definition inside a declarative `tabs` container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiTabItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub children: Vec<PluginUiNode>,
}

/// Compact tag/chip item inside a declarative `tags` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiTagItem {
    pub text: String,
    #[serde(default)]
    pub tone: PluginUiTone,
}

/// Semantic tone for plugin UI badges, stats, text, alerts, and table rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiTone {
    #[default]
    Default,
    Neutral,
    Accent,
    Info,
    Success,
    Warning,
    Danger,
}

/// Visual button variant for plugin UI buttons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiButtonVariant {
    Primary,
    #[default]
    Outline,
    Ghost,
    Danger,
}

/// Horizontal distribution mode for declarative `row` / `box` nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiJustify {
    #[default]
    Start,
    Between,
    End,
}

/// Cross-axis or column alignment for declarative containers and table columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiAlign {
    #[default]
    Start,
    Center,
    End,
    Stretch,
}

/// Side edge used by declarative `drawer` / `popover` / `hoverCard` overlays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiOverlaySide {
    #[default]
    Right,
    Left,
    Top,
    Bottom,
}

/// Single collapsible panel inside a declarative `accordion` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiAccordionItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub children: Vec<PluginUiNode>,
}

/// Single path item inside a declarative `breadcrumb` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiBreadcrumbItem {
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default, alias = "onClick")]
    pub event: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Single step item inside a declarative `steps` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiStepItem {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub failed: bool,
}

/// Option inside a declarative `toggleGroup` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiToggleOption {
    #[serde(default, deserialize_with = "deserialize_string_lenient")]
    pub value: String,
    #[serde(default, deserialize_with = "deserialize_string_lenient")]
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default, rename = "iconOnly")]
    pub icon_only: bool,
}

/// Draggable item inside a declarative `reorderable` list node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiReorderItem {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub children: Vec<PluginUiNode>,
}

/// Row selection mode for declarative `table` nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiTableSelectionMode {
    #[default]
    Single,
    Multi,
}

/// Tree item rendered by a declarative `tree` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiTreeItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: PluginUiTone,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub expanded: bool,
    #[serde(default)]
    pub children: Vec<PluginUiTreeItem>,
}

/// Data point rendered by a declarative `barChart` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiBarChartItem {
    pub label: String,
    pub value: f64,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub tone: PluginUiTone,
    #[serde(default, alias = "onClick")]
    pub event: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Cell or KV value that accepts either a scalar (`string | number | boolean | null`)
/// or rich declarative UI node(s) (`Node | Node[]`) strictly validated against [`PluginUiNode`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PluginUiCellValue {
    Text(String),
    Nodes(Vec<PluginUiNode>),
}

impl Default for PluginUiCellValue {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl From<String> for PluginUiCellValue {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<&str> for PluginUiCellValue {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

impl PluginUiCellValue {
    /// Extracts a concise plain-text representation for sorting, search, and event payloads.
    pub fn plain_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Nodes(nodes) => {
                let mut parts = Vec::new();
                for n in nodes {
                    collect_node_plain_text(n, &mut parts);
                }
                parts.join(" ")
            }
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            Self::Nodes(_) => None,
        }
    }
}

fn collect_node_plain_text(node: &PluginUiNode, out: &mut Vec<String>) {
    match node {
        PluginUiNode::Text { text, .. }
        | PluginUiNode::Badge { text, .. }
        | PluginUiNode::Heading { text, .. }
        | PluginUiNode::Alert { text, .. } => {
            if !text.is_empty() {
                out.push(text.clone());
            }
        }
        PluginUiNode::Link { label, .. } | PluginUiNode::Button { label, .. } => {
            if !label.is_empty() {
                out.push(label.clone());
            }
        }
        PluginUiNode::Stat { label, value, .. } => {
            out.push(format!("{label}: {value}"));
        }
        PluginUiNode::Tags { items } => {
            for it in items {
                if !it.text.is_empty() {
                    out.push(it.text.clone());
                }
            }
        }
        PluginUiNode::Progress { value, label, .. } => {
            if let Some(l) = label {
                out.push(format!("{l} {value:.0}%"));
            } else {
                out.push(format!("{value:.0}%"));
            }
        }
        PluginUiNode::Row { children, .. }
        | PluginUiNode::Column { children, .. }
        | PluginUiNode::Flow { children, .. }
        | PluginUiNode::Grid { children, .. }
        | PluginUiNode::Card { children, .. }
        | PluginUiNode::Container { children, .. } => {
            for c in children {
                collect_node_plain_text(c, out);
            }
        }
        PluginUiNode::StateBound { node, .. } => collect_node_plain_text(node, out),
        _ => {}
    }
}

impl<'de> Deserialize<'de> for PluginUiCellValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let val = serde_json::Value::deserialize(deserializer)?;
        parse_cell_value_from_json(val).map_err(serde::de::Error::custom)
    }
}

fn parse_cell_value_from_json(val: serde_json::Value) -> Result<PluginUiCellValue, String> {
    match val {
        serde_json::Value::Null => Ok(PluginUiCellValue::Text(String::new())),
        serde_json::Value::String(s) => Ok(PluginUiCellValue::Text(s)),
        serde_json::Value::Bool(b) => Ok(PluginUiCellValue::Text(b.to_string())),
        serde_json::Value::Number(n) => Ok(PluginUiCellValue::Text(n.to_string())),
        serde_json::Value::Object(map) => {
            let node: PluginUiNode = serde_json::from_value(serde_json::Value::Object(map))
                .map_err(|e| format!("invalid UI node in cell/kv value: {e}"))?;
            Ok(PluginUiCellValue::Nodes(vec![node]))
        }
        serde_json::Value::Array(items) => {
            let mut nodes = Vec::with_capacity(items.len());
            flatten_cell_array(items, &mut nodes)?;
            Ok(PluginUiCellValue::Nodes(nodes))
        }
    }
}

fn flatten_cell_array(
    items: Vec<serde_json::Value>,
    out: &mut Vec<PluginUiNode>,
) -> Result<(), String> {
    for item in items {
        match item {
            serde_json::Value::Null | serde_json::Value::Bool(false) => {}
            serde_json::Value::String(s) => out.push(PluginUiNode::Text {
                text: s,
                muted: false,
                mono: false,
                tone: PluginUiTone::Default,
                size: None,
                bold: false,
                truncate: false,
                copyable: false,
                tooltip: None,
            }),
            serde_json::Value::Number(n) => out.push(PluginUiNode::Text {
                text: n.to_string(),
                muted: false,
                mono: false,
                tone: PluginUiTone::Default,
                size: None,
                bold: false,
                truncate: false,
                copyable: false,
                tooltip: None,
            }),
            serde_json::Value::Bool(true) => out.push(PluginUiNode::Text {
                text: "true".to_owned(),
                muted: false,
                mono: false,
                tone: PluginUiTone::Default,
                size: None,
                bold: false,
                truncate: false,
                copyable: false,
                tooltip: None,
            }),
            serde_json::Value::Object(map) => {
                let node: PluginUiNode = serde_json::from_value(serde_json::Value::Object(map))
                    .map_err(|e| format!("invalid UI node inside cell/kv array: {e}"))?;
                out.push(node);
            }
            serde_json::Value::Array(nested) => {
                flatten_cell_array(nested, out)?;
            }
        }
    }
    Ok(())
}

/// Option item shared by `select`, `segmented`, `radioGroup`, and `combobox` plugin UI controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiOption {
    #[serde(default, deserialize_with = "deserialize_string_lenient")]
    pub value: String,
    #[serde(default, deserialize_with = "deserialize_string_lenient")]
    pub label: String,
}

pub(crate) fn json_value_to_lenient_string(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s,
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn deserialize_string_lenient<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    Ok(json_value_to_lenient_string(val))
}

fn deserialize_opt_f64_lenient<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => Ok(n.as_f64().filter(|f| f.is_finite())),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(trimmed.parse::<f64>().ok().filter(|f| f.is_finite()))
            }
        }
        _ => Ok(None),
    }
}

fn deserialize_vec_string_lenient<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(arr) => Ok(arr
            .into_iter()
            .filter(|v| !v.is_null())
            .map(json_value_to_lenient_string)
            .collect()),
        other => {
            let s = json_value_to_lenient_string(other);
            if s.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![s])
            }
        }
    }
}

fn deserialize_opt_vec_string_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(arr) => Ok(Some(
            arr.into_iter()
                .filter(|v| !v.is_null())
                .map(json_value_to_lenient_string)
                .collect(),
        )),
        other => {
            let s = json_value_to_lenient_string(other);
            if s.is_empty() {
                Ok(Some(Vec::new()))
            } else {
                Ok(Some(vec![s]))
            }
        }
    }
}

fn deserialize_opt_string_lenient<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(serde_json::Value::Null) => None,
        Some(other) => Some(json_value_to_lenient_string(other)),
    })
}

fn deserialize_cell_map<'de, D>(
    deserializer: D,
) -> Result<std::collections::HashMap<String, PluginUiCellValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = std::collections::HashMap::<String, serde_json::Value>::deserialize(deserializer)?;
    let mut out = std::collections::HashMap::with_capacity(raw.len());
    for (k, v) in raw {
        let cell = parse_cell_value_from_json(v)
            .map_err(|e| serde::de::Error::custom(format!("table cell '{k}': {e}")))?;
        out.insert(k, cell);
    }
    Ok(out)
}

/// Key-value row rendered by a declarative `kv` node (supports scalar text or rich UI nodes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiKvItem {
    pub key: String,
    pub value: PluginUiCellValue,
    #[serde(default)]
    pub mono: bool,
    #[serde(default)]
    pub copyable: bool,
}

/// Column header definition for a declarative `table` node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiTableColumn {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub width: Option<f32>,
    #[serde(default)]
    pub mono: bool,
    #[serde(default)]
    pub align: PluginUiAlign,
    #[serde(default)]
    pub sortable: bool,
    #[serde(default, rename = "noWrap", alias = "no_wrap")]
    pub no_wrap: bool,
}

/// Optional edge offsets (`{ top?, right?, bottom?, left? }`) for non-modal / scoped `ui.drawer`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiInset {
    #[serde(default)]
    pub top: Option<f32>,
    #[serde(default)]
    pub right: Option<f32>,
    #[serde(default)]
    pub bottom: Option<f32>,
    #[serde(default)]
    pub left: Option<f32>,
}

/// Visual attachment style for non-modal (`mask: false`) `ui.drawer`:
/// - `Edge` (default): flush-docked to its edge with crisp 1px inner border.
/// - `Floating`: floating card with rounded corners and outer breathing margin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginUiDrawerAttach {
    #[default]
    Edge,
    Floating,
}

/// Inline action button placed at the trailing edge of a declarative `table` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginUiRowAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub variant: PluginUiButtonVariant,
    #[serde(default)]
    pub confirm: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tooltip: Option<String>,
    /// Additional inline row actions deserialized from `table.rows[].actions` while keeping
    /// `PluginUiTableRow`'s public struct field set 100% backwards-compatible.
    #[serde(default, skip_serializing)]
    pub extra: Vec<PluginUiRowAction>,
}

/// Single row in a declarative `table` node.
///
/// Accepts lenient scalar values (string/number/bool/null) OR rich declarative UI nodes
/// (`Node` or `Node[]`, strictly validated) inside `cells`, plus single `action` or `actions[]`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginUiTableRow {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub cells: std::collections::HashMap<String, PluginUiCellValue>,
    #[serde(default)]
    pub tone: PluginUiTone,
    #[serde(default)]
    pub action: Option<PluginUiRowAction>,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, rename = "contextMenu")]
    pub context_menu: Vec<PluginUiMenuItem>,
    #[serde(default)]
    pub context: Option<PluginUiItemContext>,
}

impl PluginUiTableRow {
    /// Returns the number of inline action buttons configured on this row without allocating.
    #[inline]
    pub fn action_count(&self) -> usize {
        self.action.as_ref().map_or(0, |a| 1 + a.extra.len())
    }

    /// Returns all inline action buttons configured on this row (`action` and/or `actions[]`) in
    /// display order.
    pub fn all_actions(&self) -> Vec<&PluginUiRowAction> {
        let mut out = Vec::new();
        if let Some(first) = self.action.as_ref() {
            out.push(first);
            for extra in &first.extra {
                out.push(extra);
            }
        }
        out
    }
}

impl<'de> Deserialize<'de> for PluginUiTableRow {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawRow {
            #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
            id: Option<String>,
            #[serde(default, deserialize_with = "deserialize_cell_map")]
            cells: std::collections::HashMap<String, PluginUiCellValue>,
            #[serde(default)]
            tone: PluginUiTone,
            #[serde(default)]
            action: Option<PluginUiRowAction>,
            #[serde(default)]
            actions: Vec<PluginUiRowAction>,
            #[serde(default)]
            payload: serde_json::Value,
            #[serde(default, rename = "contextMenu")]
            context_menu: Vec<PluginUiMenuItem>,
            #[serde(default)]
            context: Option<PluginUiItemContext>,
        }

        let raw = RawRow::deserialize(deserializer)?;
        let mut combined = Vec::new();
        if let Some(mut a) = raw.action {
            let mut nested = std::mem::take(&mut a.extra);
            combined.push(a);
            combined.append(&mut nested);
        }
        for mut a in raw.actions {
            let mut nested = std::mem::take(&mut a.extra);
            combined.push(a);
            combined.append(&mut nested);
        }
        let action = if combined.is_empty() {
            None
        } else {
            let mut iter = combined.into_iter();
            let mut head = iter.next().expect("non-empty");
            head.extra = iter.collect();
            Some(head)
        };

        Ok(Self {
            id: raw.id,
            cells: raw.cells,
            tone: raw.tone,
            action,
            payload: raw.payload,
            context_menu: raw.context_menu,
            context: raw.context,
        })
    }
}

/// Declarative Winc UI component node returned from a plugin's `render(ctx)` hook.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PluginUiNode {
    Column {
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        align: PluginUiAlign,
        #[serde(default)]
        padding: Option<f32>,
        #[serde(default)]
        fill: bool,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    Row {
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        justify: PluginUiJustify,
        #[serde(default)]
        align: Option<PluginUiAlign>,
        #[serde(default)]
        wrap: bool,
        #[serde(default)]
        fill: bool,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    Flow {
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    Spacer,
    Grid {
        #[serde(default = "default_grid_cols")]
        cols: usize,
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    Card {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        selected: bool,
        #[serde(default)]
        hoverable: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
        #[serde(default, rename = "contextMenu")]
        context_menu: Vec<PluginUiMenuItem>,
        #[serde(default)]
        context: Option<PluginUiItemContext>,
    },
    Split {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        direction: PluginUiSplitDirection,
        #[serde(default)]
        size: Option<f32>,
        #[serde(default)]
        min: Option<f32>,
        #[serde(default)]
        max: Option<f32>,
        #[serde(default)]
        first: Vec<PluginUiNode>,
        #[serde(default)]
        second: Vec<PluginUiNode>,
    },
    Tabs {
        id: String,
        #[serde(default)]
        active: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        items: Vec<PluginUiTabItem>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    Scroll {
        #[serde(default)]
        height: Option<f32>,
        #[serde(default, rename = "maxHeight", alias = "max_height")]
        max_height: Option<f32>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    #[serde(rename = "box")]
    Container {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        direction: PluginUiBoxDirection,
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        padding: Option<f32>,
        #[serde(default)]
        align: Option<PluginUiAlign>,
        #[serde(default)]
        justify: PluginUiJustify,
        #[serde(default)]
        wrap: bool,
        #[serde(default)]
        bordered: bool,
        #[serde(default)]
        surface: bool,
        #[serde(default)]
        fill: bool,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default, rename = "minWidth")]
        min_width: Option<f32>,
        #[serde(default, rename = "maxWidth")]
        max_width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
        #[serde(default, rename = "minHeight")]
        min_height: Option<f32>,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
        #[serde(default)]
        radius: Option<f32>,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        selected: bool,
        #[serde(default)]
        hoverable: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
        #[serde(default, rename = "contextMenu")]
        context_menu: Vec<PluginUiMenuItem>,
        #[serde(default)]
        context: Option<PluginUiItemContext>,
    },
    Collapse {
        id: String,
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default, rename = "defaultOpen")]
        default_open: bool,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    Divider,
    Heading {
        text: String,
        #[serde(default = "default_heading_level")]
        level: u8,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tone: PluginUiTone,
    },
    Text {
        text: String,
        #[serde(default)]
        muted: bool,
        #[serde(default)]
        mono: bool,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        size: Option<f32>,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        truncate: bool,
        #[serde(default)]
        copyable: bool,
        #[serde(default)]
        tooltip: Option<String>,
    },
    Icon {
        name: String,
        #[serde(default)]
        size: Option<f32>,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        tooltip: Option<String>,
    },
    Link {
        label: String,
        #[serde(default)]
        href: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        muted: bool,
    },
    Badge {
        text: String,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tooltip: Option<String>,
    },
    Stat {
        label: String,
        value: String,
        #[serde(default)]
        hint: Option<String>,
        #[serde(default)]
        tone: PluginUiTone,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        selected: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        tooltip: Option<String>,
    },
    Alert {
        #[serde(default)]
        title: Option<String>,
        text: String,
        #[serde(default)]
        tone: PluginUiTone,
    },
    Code {
        code: String,
        #[serde(default)]
        lang: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default = "default_true")]
        copyable: bool,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
        #[serde(default, rename = "contextMenu")]
        context_menu: Vec<PluginUiMenuItem>,
        #[serde(default)]
        context: Option<PluginUiItemContext>,
    },
    #[serde(rename = "httpView")]
    HttpView {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        raw: Option<String>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        status: Option<u16>,
        #[serde(default)]
        headers: std::collections::HashMap<String, serde_json::Value>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        mode: PluginUiHttpMode,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
        #[serde(default, rename = "contextMenu")]
        context_menu: Vec<PluginUiMenuItem>,
        #[serde(default)]
        context: Option<PluginUiItemContext>,
    },
    Progress {
        value: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        hint: Option<String>,
        #[serde(default)]
        tone: PluginUiTone,
    },
    Tags {
        #[serde(default)]
        items: Vec<PluginUiTagItem>,
    },
    Markdown {
        content: String,
    },
    Kv {
        #[serde(default)]
        items: Vec<PluginUiKvItem>,
    },
    Table {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        columns: Vec<PluginUiTableColumn>,
        #[serde(default)]
        rows: Vec<PluginUiTableRow>,
        #[serde(default, rename = "emptyText")]
        empty_text: Option<String>,
        #[serde(default, rename = "selectedId")]
        selected_id: Option<String>,
        #[serde(default, rename = "selectEvent")]
        select_event: Option<String>,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
        #[serde(default)]
        compact: bool,
        #[serde(default)]
        selectable: PluginUiTableSelectionMode,
        #[serde(
            default,
            rename = "selectedIds",
            deserialize_with = "deserialize_opt_vec_string_lenient"
        )]
        selected_ids: Option<Vec<String>>,
        #[serde(default, rename = "doubleClickEvent")]
        double_click_event: Option<String>,
        #[serde(default, rename = "sortEvent")]
        sort_event: Option<String>,
    },
    Empty {
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
    },
    Button {
        id: String,
        label: String,
        #[serde(default)]
        variant: PluginUiButtonVariant,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        confirm: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default, rename = "iconOnly")]
        icon_only: bool,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        loading: bool,
    },
    Input {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        multiline: Option<u32>,
        #[serde(default)]
        mono: bool,
        #[serde(default, rename = "submitEvent")]
        submit_event: Option<String>,
        #[serde(default, rename = "changeEvent")]
        change_event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    #[serde(rename = "taskList")]
    TaskList {
        #[serde(default)]
        title: Option<String>,
        #[serde(default, rename = "emptyText")]
        empty_text: Option<String>,
        #[serde(default, rename = "showFinished")]
        show_finished: Option<bool>,
        #[serde(default, rename = "maxItems")]
        max_items: Option<usize>,
    },
    Switch {
        id: String,
        label: String,
        #[serde(default)]
        checked: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    Checkbox {
        id: String,
        label: String,
        #[serde(default)]
        checked: bool,
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    Slider {
        id: String,
        #[serde(default)]
        label: Option<String>,
        value: f64,
        min: f64,
        max: f64,
        #[serde(default)]
        step: Option<f64>,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    #[serde(rename = "radioGroup")]
    RadioGroup {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        options: Vec<PluginUiOption>,
        #[serde(default)]
        direction: PluginUiBoxDirection,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    Select {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        options: Vec<PluginUiOption>,
        #[serde(default)]
        event: Option<String>,
    },
    Segmented {
        id: String,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        options: Vec<PluginUiOption>,
        #[serde(default)]
        event: Option<String>,
    },
    Dialog {
        id: String,
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        open: bool,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default, rename = "closeEvent")]
        close_event: Option<String>,
        #[serde(default)]
        body: Vec<PluginUiNode>,
        #[serde(default)]
        footer: Vec<PluginUiNode>,
    },
    Diff {
        #[serde(default)]
        title: Option<String>,
        #[serde(default, rename = "leftTitle")]
        left_title: Option<String>,
        #[serde(default, rename = "rightTitle")]
        right_title: Option<String>,
        left: String,
        right: String,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
    },
    Tree {
        id: String,
        #[serde(default)]
        items: Vec<PluginUiTreeItem>,
        #[serde(default, rename = "selectedId")]
        selected_id: Option<String>,
        #[serde(default, rename = "selectEvent")]
        select_event: Option<String>,
        #[serde(default, rename = "maxHeight")]
        max_height: Option<f32>,
    },
    #[serde(rename = "barChart")]
    BarChart {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        items: Vec<PluginUiBarChartItem>,
        #[serde(default)]
        max: Option<f64>,
        #[serde(default = "default_true", rename = "showValues")]
        show_values: bool,
    },
    /// Slide-over drawer / sheet panel (`side`: right/left/top/bottom, default right).
    Drawer {
        id: String,
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        open: bool,
        #[serde(default)]
        side: PluginUiOverlaySide,
        #[serde(default)]
        size: Option<f32>,
        #[serde(default = "default_true")]
        mask: bool,
        #[serde(default, rename = "topOffset")]
        top_offset: Option<f32>,
        #[serde(default, rename = "belowTabs")]
        below_tabs: bool,
        #[serde(default)]
        inset: Option<PluginUiInset>,
        #[serde(default)]
        attach: PluginUiDrawerAttach,
        #[serde(default, rename = "closeOnOutsideClick")]
        close_on_outside_click: bool,
        #[serde(default, rename = "closeEvent")]
        close_event: Option<String>,
        #[serde(default)]
        body: Vec<PluginUiNode>,
        #[serde(default)]
        footer: Vec<PluginUiNode>,
    },
    /// Button that opens a native dropdown action menu.
    Dropdown {
        id: String,
        label: String,
        #[serde(default)]
        variant: PluginUiButtonVariant,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default, rename = "iconOnly")]
        icon_only: bool,
        #[serde(default)]
        disabled: bool,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        items: Vec<PluginUiMenuItem>,
    },
    /// Button that toggles an anchored floating popover container.
    Popover {
        id: String,
        label: String,
        #[serde(default)]
        variant: PluginUiButtonVariant,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default, rename = "iconOnly")]
        icon_only: bool,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        side: Option<PluginUiOverlaySide>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    /// Hover preview card anchored to trigger child nodes.
    #[serde(rename = "hoverCard")]
    HoverCard {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        trigger: Vec<PluginUiNode>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        side: Option<PluginUiOverlaySide>,
        #[serde(default)]
        children: Vec<PluginUiNode>,
    },
    /// Collapsible multi-section accordion group.
    Accordion {
        id: String,
        #[serde(default)]
        multiple: bool,
        #[serde(default)]
        active: Option<String>,
        #[serde(default)]
        items: Vec<PluginUiAccordionItem>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Clickable breadcrumb trail.
    Breadcrumb {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        items: Vec<PluginUiBreadcrumbItem>,
        #[serde(default)]
        event: Option<String>,
    },
    /// Native pagination control (1-based `page`, total `pages`).
    Pagination {
        id: String,
        page: usize,
        pages: usize,
        #[serde(default)]
        siblings: Option<usize>,
        #[serde(default)]
        simple: bool,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Multi-step progress indicator.
    Steps {
        current: usize,
        #[serde(default)]
        vertical: bool,
        #[serde(default)]
        items: Vec<PluginUiStepItem>,
    },
    /// Numeric input with native steppers and range clamping.
    #[serde(rename = "numberInput")]
    NumberInput {
        id: String,
        #[serde(default)]
        label: Option<String>,
        value: f64,
        min: f64,
        max: f64,
        #[serde(default)]
        step: Option<f64>,
        #[serde(default)]
        decimals: Option<usize>,
        #[serde(default, rename = "noSteppers")]
        no_steppers: bool,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Searchable single- or multi-select combobox.
    Combobox {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        values: Vec<String>,
        #[serde(default)]
        multiple: bool,
        #[serde(default)]
        options: Vec<PluginUiOption>,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Single- or multi-select toggle button group.
    #[serde(rename = "toggleGroup")]
    ToggleGroup {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        values: Vec<String>,
        #[serde(default)]
        multiple: bool,
        #[serde(default)]
        outline: bool,
        #[serde(default)]
        options: Vec<PluginUiToggleOption>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Dual-thumb numeric range slider (`low..=high`).
    #[serde(rename = "rangeSlider")]
    RangeSlider {
        id: String,
        #[serde(default)]
        label: Option<String>,
        low: f64,
        high: f64,
        min: f64,
        max: f64,
        #[serde(default)]
        step: Option<f64>,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Native calendar date picker (`YYYY-MM-DD`).
    #[serde(rename = "datePicker")]
    DatePicker {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        min: Option<String>,
        #[serde(default)]
        max: Option<String>,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Native time-of-day input (`HH:MM`).
    #[serde(rename = "timeInput")]
    TimeInput {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        min: Option<String>,
        #[serde(default)]
        max: Option<String>,
        #[serde(default)]
        step: Option<u8>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Native color picker (`#RRGGBB` or `#RRGGBBAA`).
    #[serde(rename = "colorPicker")]
    ColorPicker {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        value: String,
        #[serde(default)]
        alpha: bool,
        #[serde(default)]
        presets: Vec<String>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Image preview (`data:image/{png,jpeg,webp};base64,...` or workspace-relative path).
    Image {
        src: String,
        #[serde(default)]
        alt: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
        #[serde(default)]
        radius: Option<f32>,
    },
    /// Animated loading spinner with optional label.
    Spinner {
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        size: Option<f32>,
    },
    /// Animated loading skeleton placeholder.
    Skeleton {
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
        #[serde(default)]
        radius: Option<f32>,
        #[serde(default)]
        lines: Option<usize>,
    },
    /// Keyboard shortcut keycap badges (`["⌘", "K"]`).
    Kbd {
        #[serde(default)]
        keys: Vec<String>,
    },
    /// User/entity avatar circle (initials or optional image).
    Avatar {
        name: String,
        #[serde(default)]
        src: Option<String>,
        #[serde(default)]
        size: Option<f32>,
        #[serde(default)]
        tone: PluginUiTone,
    },
    /// Drag-to-reorder list emitting reordered item IDs via `event`.
    Reorderable {
        id: String,
        #[serde(default)]
        direction: PluginUiBoxDirection,
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        items: Vec<PluginUiReorderItem>,
        #[serde(default)]
        event: Option<String>,
        #[serde(default, rename = "stateKey")]
        state_key: Option<String>,
    },
    /// Internal wrapper binding `stateKey` to `Select`/`Segmented` without breaking external
    /// struct-literal compatibility on those variants.
    #[serde(rename = "stateBound")]
    StateBound {
        #[serde(rename = "stateKey")]
        state_key: String,
        node: Box<PluginUiNode>,
    },
}

fn deserialize_optional_multiline<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null | serde_json::Value::Bool(false) => Ok(None),
        serde_json::Value::Bool(true) => Ok(Some(4)),
        serde_json::Value::Number(n) => {
            let rows = n
                .as_u64()
                .or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
                .ok_or_else(|| serde::de::Error::custom("invalid multiline rows number"))?;
            Ok((rows > 0).then_some(rows.clamp(1, 40) as u32))
        }
        other => Err(serde::de::Error::custom(format!(
            "invalid multiline: expected boolean or positive integer, got {other}"
        ))),
    }
}

fn deserialize_optional_font_size<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => {
            let f = n.as_f64().ok_or_else(|| serde::de::Error::custom("invalid font size number"))?;
            Ok(Some(f as f32))
        }
        serde_json::Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            let px = match t.as_str() {
                "xs" => 11.0,
                "sm" | "small" => 12.0,
                "md" | "base" | "default" => 13.0,
                "lg" | "large" => 15.0,
                "xl" => 17.0,
                other => other
                    .trim_end_matches("px")
                    .parse::<f32>()
                    .map_err(|_| serde::de::Error::custom(format!("invalid text size '{s}'")))?,
            };
            Ok(Some(px))
        }
        other => Err(serde::de::Error::custom(format!(
            "invalid text size: expected number or 'xs'|'sm'|'md'|'lg'|'xl', got {other}"
        ))),
    }
}

impl<'de> Deserialize<'de> for PluginUiNode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "lowercase")]
        enum RawNode {
            Column {
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                align: PluginUiAlign,
                #[serde(default)]
                padding: Option<f32>,
                #[serde(default)]
                fill: bool,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Row {
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                justify: PluginUiJustify,
                #[serde(default)]
                align: Option<PluginUiAlign>,
                #[serde(default)]
                wrap: bool,
                #[serde(default)]
                fill: bool,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Flow {
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Spacer,
            Grid {
                #[serde(default = "default_grid_cols")]
                cols: usize,
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Card {
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                subtitle: Option<String>,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default)]
                selected: bool,
                #[serde(default)]
                hoverable: bool,
                #[serde(default, alias = "onClick")]
                event: Option<String>,
                #[serde(default)]
                payload: serde_json::Value,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
                #[serde(default, rename = "contextMenu")]
                context_menu: Vec<PluginUiMenuItem>,
                #[serde(default)]
                context: Option<PluginUiItemContext>,
            },
            Split {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                direction: PluginUiSplitDirection,
                #[serde(default)]
                size: Option<f32>,
                #[serde(default)]
                min: Option<f32>,
                #[serde(default)]
                max: Option<f32>,
                #[serde(default)]
                first: Vec<PluginUiNode>,
                #[serde(default)]
                second: Vec<PluginUiNode>,
            },
            Tabs {
                id: String,
                #[serde(default)]
                active: Option<String>,
                #[serde(
                    default,
                    alias = "changeEvent",
                    alias = "onChange",
                    alias = "onClick",
                    alias = "submitEvent",
                    alias = "onSubmit"
                )]
                event: Option<String>,
                #[serde(default)]
                items: Vec<PluginUiTabItem>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Scroll {
                #[serde(default)]
                height: Option<f32>,
                #[serde(default, rename = "maxHeight", alias = "max_height")]
                max_height: Option<f32>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            #[serde(rename = "box")]
            Container {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                direction: PluginUiBoxDirection,
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                padding: Option<f32>,
                #[serde(default)]
                align: Option<PluginUiAlign>,
                #[serde(default)]
                justify: PluginUiJustify,
                #[serde(default)]
                wrap: bool,
                #[serde(default)]
                bordered: bool,
                #[serde(default)]
                surface: bool,
                #[serde(default)]
                fill: bool,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, rename = "minWidth")]
                min_width: Option<f32>,
                #[serde(default, rename = "maxWidth")]
                max_width: Option<f32>,
                #[serde(default)]
                height: Option<f32>,
                #[serde(default, rename = "minHeight")]
                min_height: Option<f32>,
                #[serde(default, rename = "maxHeight")]
                max_height: Option<f32>,
                #[serde(default)]
                radius: Option<f32>,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default)]
                selected: bool,
                #[serde(default)]
                hoverable: bool,
                #[serde(default, alias = "onClick")]
                event: Option<String>,
                #[serde(default)]
                payload: serde_json::Value,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
                #[serde(default, rename = "contextMenu")]
                context_menu: Vec<PluginUiMenuItem>,
                #[serde(default)]
                context: Option<PluginUiItemContext>,
            },
            Collapse {
                id: String,
                title: String,
                #[serde(default)]
                subtitle: Option<String>,
                #[serde(default, rename = "defaultOpen")]
                default_open: bool,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Divider,
            Heading {
                text: String,
                #[serde(default = "default_heading_level")]
                level: u8,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default)]
                tone: PluginUiTone,
            },
            Text {
                #[serde(deserialize_with = "deserialize_string_lenient")]
                text: String,
                #[serde(default)]
                muted: bool,
                #[serde(default)]
                mono: bool,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default, deserialize_with = "deserialize_optional_font_size")]
                size: Option<f32>,
                #[serde(default)]
                bold: bool,
                #[serde(default)]
                truncate: bool,
                #[serde(default)]
                copyable: bool,
                #[serde(default)]
                tooltip: Option<String>,
            },
            Icon {
                name: String,
                #[serde(default, deserialize_with = "deserialize_optional_font_size")]
                size: Option<f32>,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default)]
                tooltip: Option<String>,
            },
            Link {
                label: String,
                #[serde(default)]
                href: Option<String>,
                #[serde(default, alias = "onClick")]
                event: Option<String>,
                #[serde(default)]
                payload: serde_json::Value,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                muted: bool,
            },
            Badge {
                #[serde(deserialize_with = "deserialize_string_lenient")]
                text: String,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default)]
                tooltip: Option<String>,
            },
            Stat {
                label: String,
                #[serde(deserialize_with = "deserialize_string_lenient")]
                value: String,
                #[serde(default)]
                hint: Option<String>,
                #[serde(default)]
                tone: PluginUiTone,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default)]
                selected: bool,
                #[serde(default, alias = "onClick")]
                event: Option<String>,
                #[serde(default)]
                payload: serde_json::Value,
                #[serde(default)]
                tooltip: Option<String>,
            },
            Alert {
                #[serde(default)]
                title: Option<String>,
                text: String,
                #[serde(default)]
                tone: PluginUiTone,
            },
            Code {
                code: String,
                #[serde(default, alias = "language")]
                lang: Option<String>,
                #[serde(default)]
                title: Option<String>,
                #[serde(default = "default_true")]
                copyable: bool,
                #[serde(default, rename = "maxHeight", alias = "max_height")]
                max_height: Option<f32>,
                #[serde(default, rename = "contextMenu")]
                context_menu: Vec<PluginUiMenuItem>,
                #[serde(default)]
                context: Option<PluginUiItemContext>,
            },
            #[serde(rename = "httpView")]
            HttpView {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                raw: Option<String>,
                #[serde(default)]
                method: Option<String>,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                status: Option<u16>,
                #[serde(default)]
                headers: std::collections::HashMap<String, serde_json::Value>,
                #[serde(default)]
                body: Option<String>,
                #[serde(default)]
                mode: PluginUiHttpMode,
                #[serde(default, rename = "maxHeight")]
                max_height: Option<f32>,
                #[serde(default, rename = "contextMenu")]
                context_menu: Vec<PluginUiMenuItem>,
                #[serde(default)]
                context: Option<PluginUiItemContext>,
            },
            Progress {
                value: f32,
                #[serde(default)]
                label: Option<String>,
                #[serde(default)]
                hint: Option<String>,
                #[serde(default)]
                tone: PluginUiTone,
            },
            Tags {
                #[serde(default)]
                items: Vec<PluginUiTagItem>,
            },
            Markdown {
                content: String,
            },
            Kv {
                #[serde(default)]
                items: Vec<PluginUiKvItem>,
            },
            Table {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                columns: Vec<PluginUiTableColumn>,
                #[serde(default)]
                rows: Vec<PluginUiTableRow>,
                #[serde(default, rename = "emptyText")]
                empty_text: Option<String>,
                #[serde(default, rename = "selectedId")]
                selected_id: Option<String>,
                #[serde(default, rename = "selectEvent", alias = "onSelect", alias = "onClick")]
                select_event: Option<String>,
                #[serde(default, rename = "maxHeight")]
                max_height: Option<f32>,
                #[serde(default)]
                compact: bool,
                #[serde(default)]
                selectable: PluginUiTableSelectionMode,
                #[serde(
                    default,
                    rename = "selectedIds",
                    deserialize_with = "deserialize_opt_vec_string_lenient"
                )]
                selected_ids: Option<Vec<String>>,
                #[serde(default, rename = "doubleClickEvent", alias = "onDoubleClick")]
                double_click_event: Option<String>,
                #[serde(default, rename = "sortEvent", alias = "onSort")]
                sort_event: Option<String>,
            },
            Empty {
                title: String,
                #[serde(default)]
                subtitle: Option<String>,
            },
            Button {
                id: String,
                label: String,
                #[serde(default)]
                variant: PluginUiButtonVariant,
                #[serde(default)]
                payload: serde_json::Value,
                #[serde(default)]
                disabled: bool,
                #[serde(default)]
                confirm: Option<String>,
                #[serde(
                    default,
                    alias = "onClick",
                    alias = "submitEvent",
                    alias = "onSubmit",
                    alias = "changeEvent",
                    alias = "onChange"
                )]
                event: Option<String>,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default, rename = "iconOnly")]
                icon_only: bool,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                loading: bool,
            },
            Input {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                placeholder: Option<String>,
                #[serde(default, deserialize_with = "deserialize_optional_multiline")]
                multiline: Option<u32>,
                #[serde(default)]
                rows: Option<u32>,
                #[serde(default)]
                mono: bool,
                #[serde(default, rename = "submitEvent", alias = "onSubmit")]
                submit_event: Option<String>,
                #[serde(
                    default,
                    rename = "changeEvent",
                    alias = "onChange",
                    alias = "event",
                    alias = "onClick"
                )]
                change_event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "taskList")]
            TaskList {
                #[serde(default)]
                title: Option<String>,
                #[serde(default, rename = "emptyText")]
                empty_text: Option<String>,
                #[serde(default, rename = "showFinished")]
                show_finished: Option<bool>,
                #[serde(default, rename = "maxItems")]
                max_items: Option<usize>,
            },
            Switch {
                id: String,
                label: String,
                #[serde(default)]
                checked: bool,
                #[serde(
                    default,
                    alias = "changeEvent",
                    alias = "onChange",
                    alias = "onClick",
                    alias = "submitEvent",
                    alias = "onSubmit"
                )]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Checkbox {
                id: String,
                label: String,
                #[serde(default)]
                checked: bool,
                #[serde(default)]
                disabled: bool,
                #[serde(
                    default,
                    alias = "changeEvent",
                    alias = "onChange",
                    alias = "onClick"
                )]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Slider {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                value: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                min: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                max: Option<f64>,
                #[serde(default)]
                step: Option<f64>,
                #[serde(default)]
                suffix: Option<String>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "radioGroup")]
            RadioGroup {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                options: Vec<PluginUiOption>,
                #[serde(default)]
                direction: PluginUiBoxDirection,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Select {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                options: Vec<PluginUiOption>,
                #[serde(
                    default,
                    alias = "changeEvent",
                    alias = "onChange",
                    alias = "onClick",
                    alias = "submitEvent",
                    alias = "onSubmit"
                )]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Segmented {
                id: String,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                options: Vec<PluginUiOption>,
                #[serde(
                    default,
                    alias = "changeEvent",
                    alias = "onChange",
                    alias = "onClick",
                    alias = "submitEvent",
                    alias = "onSubmit"
                )]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Dialog {
                id: String,
                title: String,
                #[serde(default)]
                subtitle: Option<String>,
                #[serde(default)]
                open: bool,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, rename = "closeEvent", alias = "onClose")]
                close_event: Option<String>,
                #[serde(default)]
                body: Vec<PluginUiNode>,
                #[serde(default)]
                footer: Vec<PluginUiNode>,
            },
            Diff {
                #[serde(default)]
                title: Option<String>,
                #[serde(default, rename = "leftTitle")]
                left_title: Option<String>,
                #[serde(default, rename = "rightTitle")]
                right_title: Option<String>,
                #[serde(default)]
                left: String,
                #[serde(default)]
                right: String,
                #[serde(default, rename = "maxHeight")]
                max_height: Option<f32>,
            },
            Tree {
                id: String,
                #[serde(default)]
                items: Vec<PluginUiTreeItem>,
                #[serde(default, rename = "selectedId")]
                selected_id: Option<String>,
                #[serde(default, rename = "selectEvent", alias = "onSelect", alias = "onClick")]
                select_event: Option<String>,
                #[serde(default, rename = "maxHeight")]
                max_height: Option<f32>,
            },
            #[serde(rename = "barChart")]
            BarChart {
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                items: Vec<PluginUiBarChartItem>,
                #[serde(default)]
                max: Option<f64>,
                #[serde(default = "default_true", rename = "showValues")]
                show_values: bool,
            },
            #[serde(rename = "drawer", alias = "sheet")]
            Drawer {
                id: String,
                title: String,
                #[serde(default)]
                subtitle: Option<String>,
                #[serde(default)]
                open: bool,
                #[serde(default)]
                side: PluginUiOverlaySide,
                #[serde(default, alias = "width")]
                size: Option<f32>,
                #[serde(default = "default_true")]
                mask: bool,
                #[serde(default, rename = "topOffset", alias = "top_offset")]
                top_offset: Option<f32>,
                #[serde(default, rename = "belowTabs", alias = "below_tabs")]
                below_tabs: bool,
                #[serde(default)]
                inset: Option<PluginUiInset>,
                #[serde(default)]
                attach: PluginUiDrawerAttach,
                #[serde(
                    default,
                    rename = "closeOnOutsideClick",
                    alias = "close_on_outside_click"
                )]
                close_on_outside_click: bool,
                #[serde(default, rename = "closeEvent", alias = "onClose")]
                close_event: Option<String>,
                #[serde(default)]
                body: Vec<PluginUiNode>,
                #[serde(default)]
                footer: Vec<PluginUiNode>,
            },
            Dropdown {
                id: String,
                label: String,
                #[serde(default)]
                variant: PluginUiButtonVariant,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default, rename = "iconOnly")]
                icon_only: bool,
                #[serde(default)]
                disabled: bool,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                items: Vec<PluginUiMenuItem>,
            },
            Popover {
                id: String,
                label: String,
                #[serde(default)]
                variant: PluginUiButtonVariant,
                #[serde(default)]
                icon: Option<String>,
                #[serde(default, rename = "iconOnly")]
                icon_only: bool,
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default)]
                side: Option<PluginUiOverlaySide>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            #[serde(rename = "hoverCard")]
            HoverCard {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                trigger: Vec<PluginUiNode>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default)]
                side: Option<PluginUiOverlaySide>,
                #[serde(default)]
                children: Vec<PluginUiNode>,
            },
            Accordion {
                id: String,
                #[serde(default)]
                multiple: bool,
                #[serde(default)]
                active: Option<String>,
                #[serde(default)]
                items: Vec<PluginUiAccordionItem>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Breadcrumb {
                #[serde(default)]
                id: Option<String>,
                #[serde(default)]
                items: Vec<PluginUiBreadcrumbItem>,
                #[serde(default, alias = "onClick")]
                event: Option<String>,
            },
            Pagination {
                id: String,
                page: usize,
                pages: usize,
                #[serde(default)]
                siblings: Option<usize>,
                #[serde(default)]
                simple: bool,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Steps {
                current: usize,
                #[serde(default)]
                vertical: bool,
                #[serde(default)]
                items: Vec<PluginUiStepItem>,
            },
            #[serde(rename = "numberInput")]
            NumberInput {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                value: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                min: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                max: Option<f64>,
                #[serde(default)]
                step: Option<f64>,
                #[serde(default)]
                decimals: Option<usize>,
                #[serde(default, rename = "noSteppers")]
                no_steppers: bool,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Combobox {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default, deserialize_with = "deserialize_vec_string_lenient")]
                values: Vec<String>,
                #[serde(default)]
                multiple: bool,
                #[serde(default)]
                options: Vec<PluginUiOption>,
                #[serde(default)]
                placeholder: Option<String>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "toggleGroup")]
            ToggleGroup {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default, deserialize_with = "deserialize_vec_string_lenient")]
                values: Vec<String>,
                #[serde(default)]
                multiple: bool,
                #[serde(default)]
                outline: bool,
                #[serde(default)]
                options: Vec<PluginUiToggleOption>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "rangeSlider")]
            RangeSlider {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                low: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                high: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                min: Option<f64>,
                #[serde(default, deserialize_with = "deserialize_opt_f64_lenient")]
                max: Option<f64>,
                #[serde(default)]
                step: Option<f64>,
                #[serde(default)]
                suffix: Option<String>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "datePicker")]
            DatePicker {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                min: Option<String>,
                #[serde(default)]
                max: Option<String>,
                #[serde(default)]
                placeholder: Option<String>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "timeInput")]
            TimeInput {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_opt_string_lenient")]
                value: Option<String>,
                #[serde(default)]
                min: Option<String>,
                #[serde(default)]
                max: Option<String>,
                #[serde(default)]
                step: Option<u8>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            #[serde(rename = "colorPicker")]
            ColorPicker {
                id: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_string_lenient")]
                value: String,
                #[serde(default)]
                alpha: bool,
                #[serde(default, deserialize_with = "deserialize_vec_string_lenient")]
                presets: Vec<String>,
                #[serde(default, alias = "changeEvent", alias = "onChange")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
            Image {
                src: String,
                #[serde(default)]
                alt: Option<String>,
                #[serde(default)]
                width: Option<f32>,
                #[serde(default)]
                height: Option<f32>,
                #[serde(default)]
                radius: Option<f32>,
            },
            Spinner {
                #[serde(default)]
                label: Option<String>,
                #[serde(default, deserialize_with = "deserialize_optional_font_size")]
                size: Option<f32>,
            },
            Skeleton {
                #[serde(default)]
                width: Option<f32>,
                #[serde(default)]
                height: Option<f32>,
                #[serde(default)]
                radius: Option<f32>,
                #[serde(default)]
                lines: Option<usize>,
            },
            Kbd {
                #[serde(default)]
                keys: Vec<String>,
            },
            Avatar {
                name: String,
                #[serde(default)]
                src: Option<String>,
                #[serde(default, deserialize_with = "deserialize_optional_font_size")]
                size: Option<f32>,
                #[serde(default)]
                tone: PluginUiTone,
            },
            Reorderable {
                id: String,
                #[serde(default)]
                direction: PluginUiBoxDirection,
                #[serde(default)]
                gap: Option<f32>,
                #[serde(default)]
                items: Vec<PluginUiReorderItem>,
                #[serde(default, alias = "changeEvent", alias = "onChange", alias = "onReorder")]
                event: Option<String>,
                #[serde(default, rename = "stateKey")]
                state_key: Option<String>,
            },
        }

        let raw = RawNode::deserialize(deserializer)?;
        Ok(match raw {
            RawNode::Column {
                gap,
                align,
                padding,
                fill,
                children,
            } => Self::Column {
                gap,
                align,
                padding,
                fill,
                children,
            },
            RawNode::Row {
                gap,
                justify,
                align,
                wrap,
                fill,
                children,
            } => Self::Row {
                gap,
                justify,
                align,
                wrap,
                fill,
                children,
            },
            RawNode::Flow { gap, children } => Self::Flow { gap, children },
            RawNode::Spacer => Self::Spacer,
            RawNode::Grid {
                cols,
                gap,
                children,
            } => Self::Grid {
                cols,
                gap,
                children,
            },
            RawNode::Card {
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
            } => Self::Card {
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
            },
            RawNode::Split {
                id,
                direction,
                size,
                min,
                max,
                first,
                second,
            } => Self::Split {
                id,
                direction,
                size,
                min,
                max,
                first,
                second,
            },
            RawNode::Tabs {
                id,
                active,
                event,
                items,
                state_key,
            } => Self::Tabs {
                id,
                active,
                event,
                items,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Scroll {
                height,
                max_height,
                children,
            } => Self::Scroll {
                height,
                max_height,
                children,
            },
            RawNode::Container {
                id,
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
            } => Self::Container {
                id,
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
            },
            RawNode::Collapse {
                id,
                title,
                subtitle,
                default_open,
                children,
            } => Self::Collapse {
                id,
                title,
                subtitle,
                default_open,
                children,
            },
            RawNode::Divider => Self::Divider,
            RawNode::Heading {
                text,
                level,
                icon,
                tone,
            } => Self::Heading {
                text,
                level,
                icon,
                tone,
            },
            RawNode::Text {
                text,
                muted,
                mono,
                tone,
                size,
                bold,
                truncate,
                copyable,
                tooltip,
            } => Self::Text {
                text,
                muted,
                mono,
                tone,
                size,
                bold,
                truncate,
                copyable,
                tooltip,
            },
            RawNode::Icon {
                name,
                size,
                tone,
                tooltip,
            } => Self::Icon {
                name,
                size,
                tone,
                tooltip,
            },
            RawNode::Link {
                label,
                href,
                event,
                payload,
                icon,
                tooltip,
                muted,
            } => Self::Link {
                label,
                href,
                event,
                payload,
                icon,
                tooltip,
                muted,
            },
            RawNode::Badge {
                text,
                tone,
                icon,
                tooltip,
            } => Self::Badge {
                text,
                tone,
                icon,
                tooltip,
            },
            RawNode::Stat {
                label,
                value,
                hint,
                tone,
                icon,
                selected,
                event,
                payload,
                tooltip,
            } => Self::Stat {
                label,
                value,
                hint,
                tone,
                icon,
                selected,
                event,
                payload,
                tooltip,
            },
            RawNode::Alert { title, text, tone } => Self::Alert { title, text, tone },
            RawNode::Code {
                code,
                lang,
                title,
                copyable,
                max_height,
                context_menu,
                context,
            } => Self::Code {
                code,
                lang,
                title,
                copyable,
                max_height,
                context_menu,
                context,
            },
            RawNode::HttpView {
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
            } => Self::HttpView {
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
            },
            RawNode::Progress {
                value,
                label,
                hint,
                tone,
            } => Self::Progress {
                value,
                label,
                hint,
                tone,
            },
            RawNode::Tags { items } => Self::Tags { items },
            RawNode::Markdown { content } => Self::Markdown { content },
            RawNode::Kv { items } => Self::Kv { items },
            RawNode::Table {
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
            } => Self::Table {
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
            },
            RawNode::Empty { title, subtitle } => Self::Empty { title, subtitle },
            RawNode::Button {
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
            } => Self::Button {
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
            },
            RawNode::Input {
                id,
                label,
                value,
                placeholder,
                multiline,
                rows,
                mono,
                submit_event,
                change_event,
                state_key,
            } => Self::Input {
                id,
                label,
                value,
                placeholder,
                multiline: match (multiline, rows) {
                    (Some(_), Some(r)) if r > 0 => Some(r.clamp(1, 40)),
                    (Some(m), None) => Some(m),
                    (None, Some(r)) if r > 1 => Some(r.clamp(1, 40)),
                    _ => None,
                },
                mono,
                submit_event,
                change_event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::TaskList {
                title,
                empty_text,
                show_finished,
                max_items,
            } => Self::TaskList {
                title,
                empty_text,
                show_finished,
                max_items,
            },
            RawNode::Switch {
                id,
                label,
                checked,
                event,
                state_key,
            } => Self::Switch {
                id,
                label,
                checked,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Checkbox {
                id,
                label,
                checked,
                disabled,
                event,
                state_key,
            } => Self::Checkbox {
                id,
                label,
                checked,
                disabled,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Slider {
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
                let min_v = min.unwrap_or(0.0);
                let max_v = max.unwrap_or(100.0);
                let val_v = value.unwrap_or(min_v);
                Self::Slider {
                    id,
                    label,
                    value: val_v,
                    min: min_v,
                    max: max_v,
                    step,
                    suffix,
                    event,
                    state_key: state_key.filter(|s| !s.trim().is_empty()),
                }
            }
            RawNode::RadioGroup {
                id,
                label,
                value,
                options,
                direction,
                event,
                state_key,
            } => Self::RadioGroup {
                id,
                label,
                value,
                options,
                direction,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Select {
                id,
                label,
                value,
                options,
                event,
                state_key,
            } => {
                let inner = Self::Select {
                    id,
                    label,
                    value,
                    options,
                    event,
                };
                if let Some(sk) = state_key.filter(|s| !s.trim().is_empty()) {
                    Self::StateBound {
                        state_key: sk,
                        node: Box::new(inner),
                    }
                } else {
                    inner
                }
            }
            RawNode::Segmented {
                id,
                value,
                options,
                event,
                state_key,
            } => {
                let inner = Self::Segmented {
                    id,
                    value,
                    options,
                    event,
                };
                if let Some(sk) = state_key.filter(|s| !s.trim().is_empty()) {
                    Self::StateBound {
                        state_key: sk,
                        node: Box::new(inner),
                    }
                } else {
                    inner
                }
            }
            RawNode::Dialog {
                id,
                title,
                subtitle,
                open,
                width,
                close_event,
                body,
                footer,
            } => Self::Dialog {
                id,
                title,
                subtitle,
                open,
                width,
                close_event,
                body,
                footer,
            },
            RawNode::Diff {
                title,
                left_title,
                right_title,
                left,
                right,
                max_height,
            } => Self::Diff {
                title,
                left_title,
                right_title,
                left,
                right,
                max_height,
            },
            RawNode::Tree {
                id,
                items,
                selected_id,
                select_event,
                max_height,
            } => Self::Tree {
                id,
                items,
                selected_id,
                select_event,
                max_height,
            },
            RawNode::BarChart {
                title,
                items,
                max,
                show_values,
            } => Self::BarChart {
                title,
                items,
                max,
                show_values,
            },
            RawNode::Drawer {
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
            } => Self::Drawer {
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
            },
            RawNode::Dropdown {
                id,
                label,
                variant,
                icon,
                icon_only,
                disabled,
                tooltip,
                items,
            } => Self::Dropdown {
                id,
                label,
                variant,
                icon,
                icon_only,
                disabled,
                tooltip,
                items,
            },
            RawNode::Popover {
                id,
                label,
                variant,
                icon,
                icon_only,
                tooltip,
                width,
                side,
                children,
            } => Self::Popover {
                id,
                label,
                variant,
                icon,
                icon_only,
                tooltip,
                width,
                side,
                children,
            },
            RawNode::HoverCard {
                id,
                trigger,
                width,
                side,
                children,
            } => Self::HoverCard {
                id,
                trigger,
                width,
                side,
                children,
            },
            RawNode::Accordion {
                id,
                multiple,
                active,
                items,
                event,
                state_key,
            } => Self::Accordion {
                id,
                multiple,
                active,
                items,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Breadcrumb { id, items, event } => Self::Breadcrumb { id, items, event },
            RawNode::Pagination {
                id,
                page,
                pages,
                siblings,
                simple,
                event,
                state_key,
            } => Self::Pagination {
                id,
                page: page.max(1),
                pages: pages.max(1),
                siblings,
                simple,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Steps {
                current,
                vertical,
                items,
            } => Self::Steps {
                current,
                vertical,
                items,
            },
            RawNode::NumberInput {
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
                let min_v = min.unwrap_or(0.0);
                let max_v = max.unwrap_or(100_000.0);
                let val_v = value.unwrap_or(min_v);
                Self::NumberInput {
                    id,
                    label,
                    value: val_v,
                    min: min_v,
                    max: max_v,
                    step,
                    decimals,
                    no_steppers,
                    width,
                    event,
                    state_key: state_key.filter(|s| !s.trim().is_empty()),
                }
            }
            RawNode::Combobox {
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
            } => Self::Combobox {
                id,
                label,
                value,
                values,
                multiple,
                options,
                placeholder,
                width,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::ToggleGroup {
                id,
                label,
                value,
                values,
                multiple,
                outline,
                options,
                event,
                state_key,
            } => Self::ToggleGroup {
                id,
                label,
                value,
                values,
                multiple,
                outline,
                options,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::RangeSlider {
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
                let min_v = min.unwrap_or(0.0);
                let max_v = max.unwrap_or(100.0);
                let low_v = low.unwrap_or(min_v);
                let high_v = high.unwrap_or(max_v);
                Self::RangeSlider {
                    id,
                    label,
                    low: low_v,
                    high: high_v,
                    min: min_v,
                    max: max_v,
                    step,
                    suffix,
                    event,
                    state_key: state_key.filter(|s| !s.trim().is_empty()),
                }
            }
            RawNode::DatePicker {
                id,
                label,
                value,
                min,
                max,
                placeholder,
                width,
                event,
                state_key,
            } => Self::DatePicker {
                id,
                label,
                value,
                min,
                max,
                placeholder,
                width,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::TimeInput {
                id,
                label,
                value,
                min,
                max,
                step,
                width,
                event,
                state_key,
            } => Self::TimeInput {
                id,
                label,
                value,
                min,
                max,
                step,
                width,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::ColorPicker {
                id,
                label,
                value,
                alpha,
                presets,
                event,
                state_key,
            } => Self::ColorPicker {
                id,
                label,
                value,
                alpha,
                presets,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
            RawNode::Image {
                src,
                alt,
                width,
                height,
                radius,
            } => Self::Image {
                src,
                alt,
                width,
                height,
                radius,
            },
            RawNode::Spinner { label, size } => Self::Spinner { label, size },
            RawNode::Skeleton {
                width,
                height,
                radius,
                lines,
            } => Self::Skeleton {
                width,
                height,
                radius,
                lines,
            },
            RawNode::Kbd { keys } => Self::Kbd { keys },
            RawNode::Avatar {
                name,
                src,
                size,
                tone,
            } => Self::Avatar {
                name,
                src,
                size,
                tone,
            },
            RawNode::Reorderable {
                id,
                direction,
                gap,
                items,
                event,
                state_key,
            } => Self::Reorderable {
                id,
                direction,
                gap,
                items,
                event,
                state_key: state_key.filter(|s| !s.trim().is_empty()),
            },
        })
    }
}

fn default_grid_cols() -> usize {
    2
}

fn default_heading_level() -> u8 {
    2
}

fn default_true() -> bool {
    true
}

/// Top-level page description returned by `export function render(ctx)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUiPage {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub layout: PluginUiPageLayout,
    #[serde(default)]
    pub padding: Option<f32>,
    #[serde(default)]
    pub body: Vec<PluginUiNode>,
}

impl PluginUiPage {
    /// Enforces [`MAX_PLUGIN_UI_NODES`] and [`MAX_PLUGIN_UI_DEPTH`] so a buggy plugin cannot
    /// lock up or blow out the `cpui` widget tree.
    pub fn validate(&self) -> Result<(), String> {
        let mut count = 0usize;
        for node in &self.body {
            validate_node(node, 1, &mut count)?;
        }
        Ok(())
    }
}

fn validate_menu_items(items: &[PluginUiMenuItem], depth: usize) -> Result<(), String> {
    if depth > MAX_PLUGIN_UI_MENU_DEPTH {
        return Err(format!(
            "插件右键菜单嵌套深度超过上限 ({MAX_PLUGIN_UI_MENU_DEPTH})"
        ));
    }
    for item in items {
        if item.label.trim().is_empty() {
            return Err("插件右键菜单项 label 不能为空".to_owned());
        }
        if item.children.is_empty() && item.id.trim().is_empty() {
            return Err(format!(
                "插件右键菜单叶子项「{}」缺少非空 id",
                item.label
            ));
        }
        if !item.children.is_empty() {
            validate_menu_items(&item.children, depth + 1)?;
        }
    }
    Ok(())
}

fn validate_node(node: &PluginUiNode, depth: usize, count: &mut usize) -> Result<(), String> {
    if depth > MAX_PLUGIN_UI_DEPTH {
        return Err(format!(
            "插件页面嵌套深度超过上限 ({MAX_PLUGIN_UI_DEPTH})"
        ));
    }
    *count += 1;
    if *count > MAX_PLUGIN_UI_NODES {
        return Err(format!(
            "插件页面组件节点数超过上限 ({MAX_PLUGIN_UI_NODES})"
        ));
    }
    match node {
        PluginUiNode::Column { children, .. }
        | PluginUiNode::Row { children, .. }
        | PluginUiNode::Flow { children, .. }
        | PluginUiNode::Grid { children, .. }
        | PluginUiNode::Scroll { children, .. }
        | PluginUiNode::Collapse { children, .. } => {
            for child in children {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::Card {
            children,
            context_menu,
            ..
        }
        | PluginUiNode::Container {
            children,
            context_menu,
            ..
        } => {
            validate_menu_items(context_menu, 1)?;
            for child in children {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::Split { first, second, .. } => {
            for child in first {
                validate_node(child, depth + 1, count)?;
            }
            for child in second {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::Dialog { body, footer, .. }
        | PluginUiNode::Drawer { body, footer, .. } => {
            for child in body {
                validate_node(child, depth + 1, count)?;
            }
            for child in footer {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::Dropdown { items, .. } => {
            validate_menu_items(items, 1)?;
        }
        PluginUiNode::Popover { children, .. } => {
            for child in children {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::HoverCard {
            trigger, children, ..
        } => {
            for child in trigger {
                validate_node(child, depth + 1, count)?;
            }
            for child in children {
                validate_node(child, depth + 1, count)?;
            }
        }
        PluginUiNode::Accordion { items, .. } => {
            for item in items {
                for child in &item.children {
                    validate_node(child, depth + 1, count)?;
                }
            }
        }
        PluginUiNode::Reorderable { items, .. } => {
            for item in items {
                for child in &item.children {
                    validate_node(child, depth + 1, count)?;
                }
            }
        }
        PluginUiNode::Tabs { items, .. } => {
            for tab in items {
                for child in &tab.children {
                    validate_node(child, depth + 1, count)?;
                }
            }
        }
        PluginUiNode::Kv { items } => {
            for item in items {
                if let PluginUiCellValue::Nodes(nodes) = &item.value {
                    for child in nodes {
                        validate_node(child, depth + 1, count)?;
                    }
                }
            }
        }
        PluginUiNode::Table { rows, .. } => {
            for row in rows.iter().take(MAX_PLUGIN_TABLE_ROWS) {
                validate_menu_items(&row.context_menu, 1)?;
                for cell in row.cells.values() {
                    if let PluginUiCellValue::Nodes(nodes) = cell {
                        for child in nodes {
                            validate_node(child, depth + 1, count)?;
                        }
                    }
                }
            }
        }
        PluginUiNode::Tree { items, .. } => {
            fn validate_tree_items(
                items: &[PluginUiTreeItem],
                depth: usize,
                count: &mut usize,
            ) -> Result<(), String> {
                if depth > MAX_PLUGIN_UI_DEPTH {
                    return Err(format!(
                        "插件树节点嵌套深度超过上限 ({MAX_PLUGIN_UI_DEPTH})"
                    ));
                }
                for item in items {
                    *count += 1;
                    if *count > MAX_PLUGIN_UI_NODES {
                        return Err(format!(
                            "插件页面组件节点数超过上限 ({MAX_PLUGIN_UI_NODES})"
                        ));
                    }
                    validate_tree_items(&item.children, depth + 1, count)?;
                }
                Ok(())
            }
            validate_tree_items(items, depth + 1, count)?;
        }
        PluginUiNode::Code { context_menu, .. } | PluginUiNode::HttpView { context_menu, .. } => {
            validate_menu_items(context_menu, 1)?;
        }
        PluginUiNode::StateBound { node, .. } => {
            *count -= 1;
            validate_node(node, depth, count)?;
        }
        _ => {}
    }
    Ok(())
}

/// Lifecycle status of a background plugin task spawned via `fs.task.spawn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginTaskStatus {
    Queued,
    Running,
    Done,
    Error,
    Cancelled,
}

/// Snapshot of a background plugin task exposed via `fs.task.list()` and `render(ctx).tasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginTaskSummary {
    pub id: String,
    pub plugin_id: String,
    pub name: String,
    pub title: String,
    #[serde(default, rename = "ref")]
    pub task_ref: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
    pub status: PluginTaskStatus,
    pub progress: u64,
    pub total: u64,
    pub message: String,
    #[serde(default)]
    pub logs: Vec<String>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub error: Option<String>,
    pub result: Option<serde_json::Value>,
}

/// Page mount metadata exposed to `render(ctx)` as `ctx.page = { id, mountId, isFirstRender }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiPageMeta {
    pub id: String,
    pub mount_id: u64,
    pub is_first_render: bool,
}

/// Context passed into `render(ctx)` and `onEvent(eventId, payload, ctx)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginUiContext {
    pub workspace_name: Option<String>,
    pub values: std::collections::HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub tasks: Vec<PluginTaskSummary>,
    #[serde(default)]
    pub page: PluginUiPageMeta,
}

/// Outcome returned from executing a plugin UI event (`onEvent`) plus the freshly rendered page.
#[derive(Debug, Clone, Default)]
pub struct PluginEventOutcome {
    pub effects: ActionEffects,
    pub set_values: std::collections::HashMap<String, serde_json::Value>,
    pub page: Option<PluginUiPage>,
}

/// Combines bare `path` and optional `query` into an HTTP request-target (`path?query`).
pub fn combine_path_and_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// Applies spec §4.1 `path`/`query` update rules to an existing `(orig_path, orig_query)` pair.
pub fn resolve_updated_target(
    orig_path: &str,
    orig_query: &str,
    new_path: Option<&str>,
    new_query: Option<&str>,
) -> (String, String) {
    let (base_path, derived_query) = match new_path {
        Some(p) => match p.split_once('?') {
            Some((bp, q)) => (bp.to_string(), Some(q.to_string())),
            None => (p.to_string(), None),
        },
        None => (orig_path.to_string(), None),
    };
    let final_query = match new_query {
        Some(q) => q.strip_prefix('?').unwrap_or(q).to_string(),
        None => derived_query.unwrap_or_else(|| orig_query.to_string()),
    };
    (base_path, final_query)
}

/// Default entry file names recognized inside a `.plugin/` directory bundle.
pub const PLUGIN_BUNDLE_ENTRY_FILES: &[&str] = &["index.js", "plugin.js", "index.mjs"];

/// Returns `true` when `path` is a `.plugin/` directory bundle on disk.
pub fn is_plugin_bundle_dir(path: &std::path::Path) -> bool {
    path.is_dir()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("plugin"))
}

/// Resolves a candidate relative entry path (e.g. from `package.json` `"module"` / `"main"`)
/// strictly inside `bundle_dir`, preventing `..` or symlink escapes.
fn resolve_package_json_entry(bundle_dir: &std::path::Path) -> Option<PathBuf> {
    let pkg_path = bundle_dir.join("package.json");
    let raw = std::fs::read_to_string(&pkg_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let obj = json.as_object()?;
    let canon_root = std::fs::canonicalize(bundle_dir).ok()?;

    // Prefer ESM `"module"`, then `"main"`.
    for field in ["module", "main"] {
        let Some(rel) = obj.get(field).and_then(|v| v.as_str()) else {
            continue;
        };
        let trimmed = rel.trim().trim_start_matches("./");
        if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\0') {
            continue;
        }
        let base = bundle_dir.join(trimmed);
        let candidates = [
            base.clone(),
            base.with_extension("js"),
            base.with_extension("mjs"),
            base.with_extension("cjs"),
            base.join("index.js"),
            base.join("index.mjs"),
        ];
        for cand in candidates {
            if !cand.is_file() {
                continue;
            }
            if let Ok(canon) = std::fs::canonicalize(&cand)
                && canon.starts_with(&canon_root)
            {
                return Some(cand);
            }
        }
    }
    None
}

/// Resolves the entry script inside a `.plugin/` bundle.
///
/// Resolution order:
/// 1. `package.json` `"module"` / `"main"` (strictly inside `bundle_dir`)
/// 2. `index.js`, `plugin.js`, `index.mjs`
pub fn resolve_plugin_bundle_entry(bundle_dir: &std::path::Path) -> Option<PathBuf> {
    if !is_plugin_bundle_dir(bundle_dir) {
        return None;
    }
    if let Some(pkg_entry) = resolve_package_json_entry(bundle_dir) {
        return Some(pkg_entry);
    }
    for name in PLUGIN_BUNDLE_ENTRY_FILES {
        let candidate = bundle_dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Returns the nearest enclosing `<dir>.plugin` bundle root for any path inside a `.plugin/` bundle.
pub fn bundle_dir_for_path(path: &std::path::Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        let is_dot_plugin_dir = dir
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("plugin"));
        if is_dot_plugin_dir {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// Returns the enclosing `.plugin/` bundle root when `entry_path` is a bundle entry script
/// (`<dir>.plugin/index.js`, `plugin.js`, `index.mjs`, or the target of `package.json` `"module"`/`"main"`).
pub fn bundle_dir_for_entry(entry_path: &std::path::Path) -> Option<PathBuf> {
    if let Some(fname) = entry_path.file_name().and_then(|n| n.to_str())
        && PLUGIN_BUNDLE_ENTRY_FILES
            .iter()
            .any(|n| n.eq_ignore_ascii_case(fname))
        && let Some(parent) = entry_path.parent()
        && parent
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("plugin"))
    {
        return Some(parent.to_path_buf());
    }
    let bundle = bundle_dir_for_path(entry_path)?;
    let resolved = resolve_plugin_bundle_entry(&bundle)?;
    if resolved == entry_path {
        return Some(bundle);
    }
    if let (Ok(a), Ok(b)) = (
        std::fs::canonicalize(&resolved),
        std::fs::canonicalize(entry_path),
    ) && a == b
    {
        return Some(bundle);
    }
    None
}

/// Builds a full URL string (`scheme://host[:port]/path[?query]`) for JS `req.url`.
pub fn format_request_url(
    scheme: &str,
    host: &str,
    port: u16,
    path: &str,
    query: &str,
) -> String {
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let target = combine_path_and_query(path, query);
    if port == default_port {
        format!("{scheme}://{host}{target}")
    } else {
        format!("{scheme}://{host}:{port}{target}")
    }
}
