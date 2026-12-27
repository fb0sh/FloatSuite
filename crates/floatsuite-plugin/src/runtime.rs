//! Clean runtime trait seam separating plugin orchestration from the underlying engine
//! (QuickJS-NG in v1; future WASM runtime can implement the same trait).

use std::path::PathBuf;

use thiserror::Error;

use crate::types::{
    ActionContext, ActionEffects, PluginEventOutcome, PluginInfo, PluginLogEntry, PluginManifest,
    PluginOrigin, PluginSearchQuery, PluginUiContext, PluginUiPage, RawPluginSearchHit,
    RequestHookInput, RequestPatch, ResponseHookInput, ResponsePatch,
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
    pub has_action_hook: bool,
    pub has_render_hook: bool,
    pub has_event_hook: bool,
    pub has_task_hook: bool,
    pub has_search_hook: bool,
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

    /// Applies updated runtime pool/timeout/memory configuration dynamically without restart.
    fn apply_runtime_config(&self, _config: &floatsuite_core::workspace::PluginRuntimeConfig) {}
}
