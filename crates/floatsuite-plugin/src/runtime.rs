//! Clean runtime trait seam separating plugin orchestration from the underlying engine
//! (QuickJS-NG in v1; future WASM runtime can implement the same trait).

use std::path::PathBuf;
use std::sync::Arc;

use thiserror::Error;

use crate::types::{
    ActionContext, ActionEffects, PluginEventOutcome, PluginInfo, PluginLogEntry, PluginManifest,
    PluginOrigin, PluginSearchQuery, PluginUiContext, PluginUiPage, RawPluginSearchHit,
    RequestHookInput, RequestPatch, ResponseHookInput, ResponsePatch, WsMessageHookInput,
    WsMessagePatch,
};

/// Errors returned while loading, compiling, or executing plugins.
#[derive(Debug, Error)]
pub enum PluginError {
    #[error("I/O error reading plugin {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("plugin compile/eval error: {0}")]
    Compile(String),
    #[error("invalid plugin manifest: {0}")]
    InvalidManifest(String),
    #[error("plugin execution timed out after {0}ms")]
    Timeout(u64),
    #[error("plugin execution error: {0}")]
    Runtime(String),
    #[error("plugin not found: {0}")]
    NotFound(String),
}

/// Validated plugin source ready to be instantiated inside each worker thread's VM.
#[derive(Debug, Clone)]
pub struct CompiledPlugin {
    pub manifest: PluginManifest,
    pub origin: PluginOrigin,
    pub path: PathBuf,
    pub bundle_dir: Option<PathBuf>,
    pub source: String,
    pub has_request_hook: bool,
    pub has_response_hook: bool,
    pub has_ws_message_hook: bool,
    pub has_action_hook: bool,
    pub has_render_hook: bool,
    pub has_event_hook: bool,
    pub has_task_hook: bool,
    pub has_search_hook: bool,
    pub has_workspace_open_hook: bool,
    pub has_proxy_state_hook: bool,
    pub has_tick_hook: bool,
}

/// Callback sink invoked when a plugin calls `fs.log.{info,warn,error}`.
pub type LogSink = std::sync::Arc<dyn Fn(&str, crate::types::PluginLogLevel, String) + Send + Sync>;

/// Abstract plugin runtime interface implemented by the QuickJS worker pool (and future WASM).
pub trait PluginRuntime: Send + Sync {
    /// Parses & validates a single plugin source file, extracting its manifest and exported hooks.
    fn inspect_plugin(
        &self,
        path: PathBuf,
        origin: PluginOrigin,
        source: String,
    ) -> Result<CompiledPlugin, PluginError>;

    /// Executes `onRequest(req)` on the given plugin.
    fn invoke_request(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &RequestHookInput,
    ) -> Result<RequestPatch, PluginError>;

    /// Executes `onResponse(req, resp)` on the given plugin.
    fn invoke_response(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &ResponseHookInput,
    ) -> Result<ResponsePatch, PluginError>;

    /// Executes `onAction(actionId, ctx)` on the given plugin.
    fn invoke_action(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        action_id: &str,
        ctx: &ActionContext,
    ) -> Result<ActionEffects, PluginError>;

    /// Executes `render(ctx)` on the given plugin and returns its validated declarative UI page.
    fn invoke_render(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        ctx: &PluginUiContext,
    ) -> Result<PluginUiPage, PluginError>;

    /// Executes `onEvent(eventId, payload, ctx)` (when exported) and immediately re-renders
    /// `render(ctx)` (when exported) in the same worker turn.
    #[allow(clippy::too_many_arguments)]
    fn invoke_event(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        event_id: &str,
        payload: &serde_json::Value,
        ctx: &PluginUiContext,
    ) -> Result<PluginEventOutcome, PluginError>;

    /// Executes optional read-only `onSearch(query, ctx)` on the fast worker lane.
    fn invoke_search(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &PluginSearchQuery,
    ) -> Result<Vec<RawPluginSearchHit>, PluginError>;

    /// Executes optional read-only `onSearch(query, ctx)` with cooperative cancellation.
    fn invoke_search_cancellable(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &PluginSearchQuery,
        _cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<RawPluginSearchHit>, PluginError> {
        self.invoke_search(generation, plugin, query)
    }

    /// Executes `onRequest(req)` sharing an `Arc<CompiledPlugin>` and `Arc<RequestHookInput>`
    /// to avoid cloning JS source, manifests, and request headers across worker threads.
    fn invoke_request_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        input: Arc<RequestHookInput>,
    ) -> Result<RequestPatch, PluginError> {
        self.invoke_request(generation, plugin, &input)
    }

    /// Executes `onResponse(req, resp)` sharing an `Arc<CompiledPlugin>` and `Arc<ResponseHookInput>`.
    fn invoke_response_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        input: Arc<ResponseHookInput>,
    ) -> Result<ResponsePatch, PluginError> {
        self.invoke_response(generation, plugin, &input)
    }

    /// Executes `onAction(actionId, ctx)` sharing an `Arc<CompiledPlugin>` and moving `ctx`.
    fn invoke_action_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        action_id: &str,
        ctx: ActionContext,
    ) -> Result<ActionEffects, PluginError> {
        self.invoke_action(generation, plugin, action_id, &ctx)
    }

    /// Executes `render(ctx)` sharing an `Arc<CompiledPlugin>` and taking ownership of `info`,
    /// capped `logs`, and `ctx`.
    fn invoke_render_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        ctx: PluginUiContext,
    ) -> Result<PluginUiPage, PluginError> {
        self.invoke_render(generation, plugin, &info, &logs, &ctx)
    }

    /// Executes `onEvent(eventId, payload, ctx)` sharing an `Arc<CompiledPlugin>` and taking
    /// ownership of `info`, capped `logs`, `payload`, and `ctx`.
    #[allow(clippy::too_many_arguments)]
    fn invoke_event_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        event_id: &str,
        payload: serde_json::Value,
        ctx: PluginUiContext,
    ) -> Result<PluginEventOutcome, PluginError> {
        self.invoke_event(generation, plugin, &info, &logs, event_id, &payload, &ctx)
    }

    /// Executes optional read-only `onSearch(query, ctx)` with cooperative cancellation while
    /// sharing an `Arc<CompiledPlugin>`.
    fn invoke_search_cancellable_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        query: &PluginSearchQuery,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<RawPluginSearchHit>, PluginError> {
        self.invoke_search_cancellable(generation, plugin, query, cancel)
    }

    /// Executes optional `onWsMessage(conn, msg)` proxy WebSocket frame hook on the fast lane.
    fn invoke_ws_message_shared(
        &self,
        _generation: u64,
        _plugin: &Arc<CompiledPlugin>,
        _input: Arc<WsMessageHookInput>,
    ) -> Result<WsMessagePatch, PluginError> {
        Ok(WsMessagePatch::default())
    }

    /// Executes an optional plugin lifecycle hook (`onWorkspaceOpen`, `onProxyState`, `onTick`)
    /// with a JSON payload on the interactive lane.
    fn invoke_lifecycle_shared(
        &self,
        _generation: u64,
        _plugin: &Arc<CompiledPlugin>,
        _hook_name: &str,
        _payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    /// Applies updated runtime pool/timeout/memory configuration dynamically without restart.
    fn apply_runtime_config(&self, _config: &floatsuite_core::workspace::PluginRuntimeConfig) {}
}
