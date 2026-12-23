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

/// UI context where a plugin right-click action can appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionTarget {
    History,
    Repeater,
    File,
}

/// Single context-menu action declared by a plugin's `manifest.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActionSpec {
    pub id: String,
    pub title: String,
    pub targets: Vec<ActionTarget>,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLogLevel {
    Info,
    Warn,
    Error,
}

/// Single log line recorded for a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLogEntry {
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
    pub enabled: bool,
    pub status: PluginStatus,
    pub has_request_hook: bool,
    pub has_response_hook: bool,
    pub has_action_hook: bool,
    pub hits: u64,
    pub total_us: u64,
    pub last_error: Option<String>,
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

/// Workspace file payload passed to `onAction(actionId, ctx)` for `ActionTarget::File`.
#[derive(Debug, Clone)]
pub struct ActionFileData {
    pub path: PathBuf,
    pub relative_path: String,
    pub name: String,
    pub bytes: Arc<[u8]>,
}

/// Context passed into `onAction(actionId, ctx)`.
#[derive(Debug, Clone)]
pub struct ActionContext {
    pub target: ActionTarget,
    pub request: Option<ActionRequestData>,
    pub response: Option<ActionResponseData>,
    pub file: Option<ActionFileData>,
}

/// In-place mutation applied to the active Repeater tab when `ActionEffects.replace_repeater` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeaterMutation {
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

/// Spec for saving a workspace-relative file from a plugin action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFileSpec {
    pub relative_path: String,
    pub bytes: Vec<u8>,
    pub overwrite: bool,
    pub open: bool,
}

/// Structured effects returned by `onAction(actionId, ctx)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionEffects {
    pub notify: Option<String>,
    pub copy: Option<String>,
    pub replace_repeater: Option<RepeaterMutation>,
    pub open_repeater: Option<NewRepeaterSpec>,
    pub save_file: Option<SaveFileSpec>,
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
