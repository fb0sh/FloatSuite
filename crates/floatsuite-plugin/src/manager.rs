//! Hot-reloadable plugin registry, fast-path atomic dispatch, per-plugin metrics & bounded logs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::host_api::{
    ClipboardProvider, HostEventSink, PluginHostEvent, PluginStateStore, StateChangeSink,
};
use crate::pool::QuickJsWorkerPool;
use crate::runtime::{CompiledPlugin, LogSink, PluginError, PluginRuntime};
use crate::scope::ScopeMatcher;
use crate::tasks::{PluginLookup, PluginTaskManager};
use crate::types::{
    ActionContext, ActionEffects, ActionTarget, DEFAULT_MAX_BODY_BYTES, DEFAULT_PRIORITY,
    GlobalPluginCatalogItem, HeaderEdit, PluginEventOutcome, PluginInfo, PluginLogEntry,
    PluginLogLevel, PluginManifest, PluginOrigin, PluginStatus, PluginUiContext, PluginUiPage,
    ReloadReport, RequestHookInput, RequestHookMeta, RequestMutation, RequestPatch,
    ResolvedPluginMenuAction, ResponseHookInput, ResponseHookMeta, ResponsePatch,
    is_plugin_bundle_dir, resolve_plugin_bundle_entry, resolve_updated_target,
};

const MAX_LOGS_PER_PLUGIN: usize = 200;
const UI_CONTEXT_MAX_LOGS: usize = 50;

struct PluginMetrics {
    hits: AtomicU64,
    total_us: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl Default for PluginMetrics {
    fn default() -> Self {
        Self {
            hits: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }
}

struct RegisteredPlugin {
    compiled: Option<Arc<CompiledPlugin>>,
    manifest: PluginManifest,
    origin: PluginOrigin,
    path: PathBuf,
    bundle_dir: Option<PathBuf>,
    is_symlink: bool,
    enabled: bool,
    status: PluginStatus,
    matcher: ScopeMatcher,
    metrics: Arc<PluginMetrics>,
}

struct DiscoveredPlugin {
    entry_path: PathBuf,
    bundle_dir: Option<PathBuf>,
    origin: PluginOrigin,
    is_symlink: bool,
    missing_entry: bool,
}

const ALL_ACTION_TARGETS: [ActionTarget; 11] = [
    ActionTarget::History,
    ActionTarget::HistoryRequest,
    ActionTarget::HistoryResponse,
    ActionTarget::Proxy,
    ActionTarget::ProxyRequest,
    ActionTarget::ProxyResponse,
    ActionTarget::Repeater,
    ActionTarget::RepeaterResponse,
    ActionTarget::File,
    ActionTarget::Folder,
    ActionTarget::Editor,
];

const fn action_target_index(target: ActionTarget) -> usize {
    match target {
        ActionTarget::History => 0,
        ActionTarget::HistoryRequest => 1,
        ActionTarget::HistoryResponse => 2,
        ActionTarget::Proxy => 3,
        ActionTarget::ProxyRequest => 4,
        ActionTarget::ProxyResponse => 5,
        ActionTarget::Repeater => 6,
        ActionTarget::RepeaterResponse => 7,
        ActionTarget::File => 8,
        ActionTarget::Folder => 9,
        ActionTarget::Editor => 10,
    }
}

struct CompiledRegistry {
    generation: u64,
    plugins: Vec<RegisteredPlugin>,
    /// Pre-filtered indices of enabled plugins exporting `onRequest` with non-empty scopes.
    request_hook_indices: Vec<usize>,
    /// Pre-filtered indices of enabled plugins exporting `onResponse` with non-empty scopes.
    response_hook_indices: Vec<usize>,
    /// Pre-filtered indices of enabled plugins exporting `onWsMessage` with non-empty scopes.
    ws_hook_indices: Vec<usize>,
    actions_by_target: [Arc<[ResolvedPluginMenuAction]>; 11],
}

impl CompiledRegistry {
    fn new(generation: u64, plugins: Vec<RegisteredPlugin>) -> Self {
        let mut request_hook_indices = Vec::new();
        let mut response_hook_indices = Vec::new();
        let mut ws_hook_indices = Vec::new();
        for (idx, p) in plugins.iter().enumerate() {
            if !p.enabled || !p.matcher.has_any_scope() {
                continue;
            }
            if let Some(c) = &p.compiled {
                if c.has_request_hook {
                    request_hook_indices.push(idx);
                }
                if c.has_response_hook {
                    response_hook_indices.push(idx);
                }
                if c.has_ws_message_hook {
                    ws_hook_indices.push(idx);
                }
            }
        }
        let actions_by_target = std::array::from_fn(|idx| {
            let target = ALL_ACTION_TARGETS[idx];
            let supports_sel = target.supports_selection();
            let mut out = Vec::new();
            for p in &plugins {
                if !p.enabled || !p.compiled.as_ref().is_some_and(|c| c.has_action_hook) {
                    continue;
                }
                for act in &p.manifest.actions {
                    if let Some(resolved) =
                        act.resolve_for_target(&p.manifest.id, &p.manifest.name, target)
                    {
                        if resolved.requires_selection && !supports_sel {
                            continue;
                        }
                        out.push(resolved);
                    }
                }
            }
            Arc::<[ResolvedPluginMenuAction]>::from(out)
        });
        Self {
            generation,
            plugins,
            request_hook_indices,
            response_hook_indices,
            ws_hook_indices,
            actions_by_target,
        }
    }
}

/// Central thread-safe plugin host owning discovery, hot-reload, fast-path filtering,
/// metrics/logs, and the underlying [`PluginRuntime`] (QuickJS worker pool).
pub struct PluginManager {
    global_dir: PathBuf,
    runtime: Arc<dyn PluginRuntime>,
    registry: Arc<RwLock<Arc<CompiledRegistry>>>,
    reload_lock: Mutex<()>,
    disabled_ids: Mutex<HashSet<String>>,
    has_request_hooks: AtomicBool,
    has_response_hooks: AtomicBool,
    has_ws_message_hooks: AtomicBool,
    generation_seq: AtomicU64,
    registry_rev: AtomicU64,
    latest_reload_seq: AtomicU64,
    logs: Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>>,
    logs_rev: Arc<AtomicU64>,
    log_seq: Arc<AtomicU64>,
    tasks_rev: Arc<AtomicU64>,
    state_store: PluginStateStore,
    task_manager: Arc<PluginTaskManager>,
    last_fingerprint: Mutex<Vec<(PathBuf, u64, u64)>>,
    tick_state: Mutex<HashMap<String, (Option<Instant>, u64)>>,
}

impl PluginManager {
    /// Creates a new `PluginManager` backed by a multi-core QuickJS worker pool and a dedicated
    /// 4-thread background task pool.
    pub fn new(global_dir: PathBuf) -> Self {
        let logs: Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let logs_rev = Arc::new(AtomicU64::new(0));
        let log_seq = Arc::new(AtomicU64::new(0));
        let logs_ref = Arc::clone(&logs);
        let logs_rev_ref = Arc::clone(&logs_rev);
        let log_seq_ref = Arc::clone(&log_seq);
        let sink: LogSink = Arc::new(move |plugin_id, level, message| {
            push_log(
                &logs_ref,
                &logs_rev_ref,
                &log_seq_ref,
                plugin_id,
                level,
                message,
            );
        });
        let state_store = PluginStateStore::new();
        let runtime: Arc<dyn PluginRuntime> =
            Arc::new(QuickJsWorkerPool::new(None, Arc::clone(&sink), state_store.clone()));
        Self::with_runtime_and_sink(
            global_dir,
            runtime,
            logs,
            logs_rev,
            log_seq,
            sink,
            state_store,
        )
    }

    /// Creates a `PluginManager` with a custom [`PluginRuntime`] (useful for tests or future WASM).
    pub fn with_runtime(
        global_dir: PathBuf,
        runtime: Arc<dyn PluginRuntime>,
        logs: Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>>,
        state_store: PluginStateStore,
    ) -> Self {
        let logs_rev = Arc::new(AtomicU64::new(0));
        let log_seq = Arc::new(AtomicU64::new(0));
        let logs_ref = Arc::clone(&logs);
        let logs_rev_ref = Arc::clone(&logs_rev);
        let log_seq_ref = Arc::clone(&log_seq);
        let sink: LogSink = Arc::new(move |plugin_id, level, message| {
            push_log(
                &logs_ref,
                &logs_rev_ref,
                &log_seq_ref,
                plugin_id,
                level,
                message,
            );
        });
        Self::with_runtime_and_sink(
            global_dir,
            runtime,
            logs,
            logs_rev,
            log_seq,
            sink,
            state_store,
        )
    }

    fn with_runtime_and_sink(
        global_dir: PathBuf,
        runtime: Arc<dyn PluginRuntime>,
        logs: Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>>,
        logs_rev: Arc<AtomicU64>,
        log_seq: Arc<AtomicU64>,
        sink: LogSink,
        state_store: PluginStateStore,
    ) -> Self {
        let registry = Arc::new(RwLock::new(Arc::new(CompiledRegistry::new(0, Vec::new()))));
        let reg_ref = Arc::clone(&registry);
        let lookup: PluginLookup = Arc::new(move |plugin_id: &str| {
            let snap = reg_ref
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            snap.plugins
                .iter()
                .find(|p| p.manifest.id == plugin_id)
                .and_then(|p| p.compiled.as_ref().map(|c| (snap.generation, (**c).clone())))
        });
        let tasks_rev = Arc::new(AtomicU64::new(0));
        let tasks_rev_sink = Arc::clone(&tasks_rev);
        state_store.set_change_sink(Some(Arc::new(move |_pid, _rev| {
            tasks_rev_sink.fetch_add(1, Ordering::AcqRel);
        })));
        let task_manager = PluginTaskManager::new(lookup, sink, state_store.clone());
        state_store.attach_task_manager(Some(&task_manager));

        Self {
            global_dir,
            runtime,
            registry,
            reload_lock: Mutex::new(()),
            disabled_ids: Mutex::new(HashSet::new()),
            has_request_hooks: AtomicBool::new(false),
            has_response_hooks: AtomicBool::new(false),
            has_ws_message_hooks: AtomicBool::new(false),
            generation_seq: AtomicU64::new(0),
            registry_rev: AtomicU64::new(0),
            latest_reload_seq: AtomicU64::new(0),
            logs,
            logs_rev,
            log_seq,
            tasks_rev,
            state_store,
            task_manager,
            last_fingerprint: Mutex::new(Vec::new()),
            tick_state: Mutex::new(HashMap::new()),
        }
    }

    /// Monotonic revision counter bumped whenever any plugin log is appended or cleared.
    #[inline]
    pub fn logs_rev(&self) -> u64 {
        self.logs_rev.load(Ordering::Acquire)
    }

    /// Monotonic revision counter bumped whenever plugin background tasks change.
    #[inline]
    pub fn tasks_rev(&self) -> u64 {
        self.tasks_rev.load(Ordering::Acquire)
    }

    /// Monotonic revision counter bumped whenever the compiled plugin registry changes
    /// (reload or enable/disable toggle).
    #[inline]
    pub fn registry_rev(&self) -> u64 {
        self.registry_rev.load(Ordering::Acquire)
    }

    /// Attaches (or detaches) the current workspace plugin data root (`<workspace>/.floatsuite/data`)
    /// so `floatsuite.data.*` (files, JSON/JSONL, and per-plugin SQLite `.db`) isolates per project.
    pub fn set_workspace_data_dir(&self, data_dir: Option<PathBuf>) {
        self.state_store.attach_workspace_data_dir(data_dir);
    }

    /// Installs a callback notified whenever any plugin mutates its `.floatsuite/data/<plugin-id>/` storage.
    pub fn set_state_change_sink(&self, sink: Option<StateChangeSink>) {
        let tasks_rev_sink = Arc::clone(&self.tasks_rev);
        let wrapped: StateChangeSink = match sink {
            Some(user_sink) => Arc::new(move |pid, rev| {
                tasks_rev_sink.fetch_add(1, Ordering::AcqRel);
                user_sink(pid, rev);
            }),
            None => Arc::new(move |_pid, _rev| {
                tasks_rev_sink.fetch_add(1, Ordering::AcqRel);
            }),
        };
        self.state_store.set_change_sink(Some(wrapped));
    }

    /// Attaches (or detaches) the current workspace `HistoryStore` so plugins can query/tag history.
    pub fn set_history_store(&self, store: Option<Arc<floatsuite_core::storage::HistoryStore>>) {
        self.state_store.attach_history_store(store);
    }

    /// Sets (or clears) the current workspace root directory for `fs.file` / `fs.env` / `fs.exec`.
    pub fn set_workspace_root(&self, root: Option<PathBuf>) {
        self.state_store.set_workspace_root(root);
    }

    /// Sets (or clears) the cross-workspace persistent plugin home root (`~/.floatsuite/plugin-home`)
    /// exposed to plugins via `floatsuite.home.*` and `floatsuite.env.pluginHomeDir()`.
    pub fn set_plugin_home_dir(&self, root: Option<PathBuf>) {
        self.state_store.attach_plugin_home_dir(root);
    }

    /// Installs the cross-platform native dialog provider used by `floatsuite.dialog.*`.
    pub fn set_dialog_provider(&self, provider: Arc<dyn crate::host_api::DialogProvider>) {
        self.state_store.set_dialog_provider(provider);
    }

    /// Sets (or clears) the active local proxy listen address (e.g. `"http://127.0.0.1:8080"`).
    pub fn set_proxy_addr(&self, addr: Option<String>) {
        self.state_store.set_proxy_addr(addr);
    }

    /// Sets (or clears) the per-session CSPRNG token attached to plugin internal proxy requests.
    pub fn set_plugin_internal_token(&self, token: Option<String>) {
        self.state_store.set_plugin_internal_token(token);
    }

    /// Returns the currently configured per-session plugin internal proxy token, if any.
    pub fn plugin_internal_token(&self) -> Option<String> {
        self.state_store.plugin_internal_token()
    }

    /// Updates FloatSuite-wide upstream proxy & hostname resolution rules from `proxy.toml` so
    /// plugin `fs.http.*` / `fetch()` / `fs.net.tcp*` calls route through the same global upstream.
    pub fn set_network_rules(&self, rules: floatsuite_core::proxy_rules::ProxyRuntimeRules) {
        self.state_store.set_network_rules(rules);
    }

    /// Updates the host AI settings snapshot borrowed by plugins via `floatsuite.ai.*`.
    pub fn set_ai_config(&self, cfg: crate::host_api::PluginAiHostConfig) {
        self.state_store.set_ai_config(cfg);
    }

    /// Updates the detected browser & Moli snapshot exposed via `floatsuite.browser.*`.
    pub fn set_browser_config(&self, cfg: crate::host_api::PluginBrowserHostConfig) {
        self.state_store.set_browser_config(cfg);
    }

    /// Returns the current detected browser & Moli snapshot.
    pub fn browser_config(&self) -> crate::host_api::PluginBrowserHostConfig {
        self.state_store.browser_config()
    }

    /// Returns the active FloatSuite proxy listen URL if running.
    pub fn proxy_addr(&self) -> Option<String> {
        self.state_store.proxy_addr()
    }

    /// Requests the workbench host to open a system GUI browser window pre-wired to FloatSuite proxy.
    pub fn emit_open_browser(
        &self,
        url: Option<String>,
        browser: Option<String>,
        use_proxy: bool,
    ) {
        self.state_store
            .emit_host_event(PluginHostEvent::OpenBrowser {
                url,
                browser,
                use_proxy,
            });
    }

    /// Mirrors an AI Agent or plugin Browser Console action into the workbench `console.browser` stream.
    pub fn emit_browser_console_log(
        &self,
        source_label: String,
        target_title: String,
        code: String,
        result_text: String,
        ok: bool,
        elapsed_ms: u64,
    ) {
        self.state_store
            .emit_host_event(PluginHostEvent::BrowserConsoleLog {
                source_label,
                target_title,
                code,
                result_text,
                ok,
                elapsed_ms,
            });
    }

    /// Updates live plugin worker-pool thread counts, task concurrency caps, hook timeouts,
    /// batch concurrency, and QuickJS VM memory ceiling without requiring a restart.
    pub fn apply_runtime_config(&self, config: floatsuite_core::workspace::PluginRuntimeConfig) {
        let norm = config.normalized();
        self.state_store.set_runtime_config(norm.clone());
        self.runtime.apply_runtime_config(&norm);
        self.task_manager.apply_runtime_config(&norm);
    }

    /// Returns a snapshot of the active normalized plugin runtime limits.
    pub fn runtime_config(&self) -> floatsuite_core::workspace::PluginRuntimeConfig {
        self.state_store.runtime_config()
    }

    /// Returns the configured target worker thread count of the background `onTask` pool.
    pub fn task_worker_target_count(&self) -> usize {
        self.task_manager.target_worker_count()
    }

    /// Installs a callback invoked when any plugin triggers live host actions (`fs.notify`, etc.).
    pub fn set_host_event_sink(&self, sink: Option<HostEventSink>) {
        self.state_store.set_host_event_sink(sink);
    }

    /// Installs the clipboard backend powering synchronous `fs.clipboard.{read,write}`.
    pub fn set_clipboard_provider(&self, provider: Arc<dyn ClipboardProvider>) {
        self.state_store.set_clipboard_provider(provider);
    }

    /// Clears `.floatsuite/data/<plugin_id>/` storage for one plugin.
    pub fn clear_plugin_state(&self, plugin_id: &str) {
        let _ = self.state_store.data_clear(plugin_id);
    }

    /// Clears `fs.state`, background task records, logs, badges, and notices for all plugins
    /// (used on workspace switch/close so data never leaks across workspaces).
    pub fn clear_all_plugin_states(&self) {
        let prev_pids: Vec<String> = self
            .snapshot()
            .plugins
            .iter()
            .map(|p| p.manifest.id.clone())
            .collect();
        self.task_manager.clear_all();
        self.tasks_rev.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.logs.lock()
            && !map.is_empty()
        {
            map.clear();
            self.logs_rev.fetch_add(1, Ordering::AcqRel);
        }
        self.state_store.clear_all();
        for pid in prev_pids {
            self.state_store.emit_host_event(PluginHostEvent::SetBadge {
                plugin_id: pid.clone(),
                badge: None,
            });
            self.state_store
                .emit_host_event(PluginHostEvent::NoticeClear { plugin_id: pid });
        }
    }

    /// Returns a snapshot of recent/running background tasks for `plugin_id`.
    pub fn tasks_for_plugin(&self, plugin_id: &str) -> Vec<crate::types::PluginTaskSummary> {
        self.task_manager.list_for_plugin(plugin_id)
    }

    /// Cancels a single in-flight background task belonging to `plugin_id`.
    pub fn cancel_task(&self, plugin_id: &str, task_id: &str) -> bool {
        let ok = self.task_manager.cancel(plugin_id, task_id);
        if ok {
            self.tasks_rev.fetch_add(1, Ordering::AcqRel);
        }
        ok
    }

    /// Removes finished (`Done`/`Error`/`Cancelled`) task records for `plugin_id`.
    pub fn clear_finished_tasks(&self, plugin_id: &str) -> usize {
        let removed = self.task_manager.clear_finished(plugin_id);
        if removed > 0 {
            self.tasks_rev.fetch_add(1, Ordering::AcqRel);
        }
        removed
    }

    /// Cancels all in-flight background tasks across all plugins.
    pub fn cancel_all_tasks(&self) -> usize {
        let cancelled = self.task_manager.cancel_all();
        if cancelled > 0 {
            self.tasks_rev.fetch_add(1, Ordering::AcqRel);
        }
        cancelled
    }

    /// Returns the current `fs.state` revision counter for `plugin_id`.
    pub fn plugin_state_revision(&self, plugin_id: &str) -> u64 {
        self.state_store.revision(plugin_id)
    }

    /// Returns the global plugin directory (`~/.floatsuite/plugins`).
    pub fn global_dir(&self) -> &Path {
        &self.global_dir
    }

    /// Scans the global plugin catalog (`~/.floatsuite/plugins/*.plugin`) WITHOUT executing any JS,
    /// marking each entry with whether it is currently symlinked inside `workspace_dir`.
    pub fn list_global_catalog(&self, workspace_dir: Option<&Path>) -> Vec<GlobalPluginCatalogItem> {
        let Ok(entries) = fs::read_dir(&self.global_dir) else {
            return Vec::new();
        };
        let mut linked_targets: Vec<PathBuf> = Vec::new();
        if let Some(ws_dir) = workspace_dir
            && let Ok(ws_entries) = fs::read_dir(ws_dir)
        {
            for e in ws_entries.filter_map(Result::ok) {
                let p = e.path();
                if floatsuite_core::workspace::is_path_symlink(&p)
                    && let Ok(canon) = fs::canonicalize(&p)
                {
                    linked_targets.push(canon);
                }
            }
        }

        let mut items = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let bundle_dir = entry.path();
            if !is_plugin_bundle_dir(&bundle_dir) {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            let stem = dir_name
                .strip_suffix(".plugin")
                .or_else(|| {
                    dir_name
                        .rsplit_once('.')
                        .map(|(s, _)| s)
                })
                .unwrap_or(&dir_name)
                .to_owned();
            let resolved_entry = resolve_plugin_bundle_entry(&bundle_dir);
            let has_entry = resolved_entry.is_some();
            let entry_path = resolved_entry.unwrap_or_else(|| bundle_dir.join("index.js"));
            let (static_name, description) = if has_entry {
                extract_static_manifest_preview(&entry_path)
            } else {
                (None, String::new())
            };
            let display_name = static_name.unwrap_or(stem);
            let canon_bundle =
                fs::canonicalize(&bundle_dir).unwrap_or_else(|_| bundle_dir.clone());
            let linked_in_workspace = linked_targets.iter().any(|t| t == &canon_bundle);

            items.push(GlobalPluginCatalogItem {
                dir_name,
                bundle_dir,
                entry_path,
                has_entry,
                display_name,
                description,
                linked_in_workspace,
            });
        }
        items.sort_by(|a, b| {
            a.dir_name
                .to_ascii_lowercase()
                .cmp(&b.dir_name.to_ascii_lowercase())
        });
        items
    }

    /// Scans the trusted workspace plugin directory (`<ws>/.floatsuite/plugins`), compiles every
    /// `.plugin/` bundle (including symlinks pointing into `~/.floatsuite/plugins`), and atomically
    /// publishes a new immutable registry snapshot.
    ///
    /// When `workspace_dir` is `None` (no workspace open or workspace is untrusted), loads ZERO
    /// plugins so untrusted directories and unlinked global plugins never execute.
    ///
    /// Serialized with [`Self::set_disabled`] via `reload_lock` so concurrent reloads or toggles
    /// can never overwrite each other out of order.
    pub fn reload(&self, workspace_dir: Option<&Path>, disabled_ids: &[String]) -> ReloadReport {
        let seq = self.next_auto_reload_seq();
        self.reload_inner(seq, workspace_dir, Some(disabled_ids))
    }

    /// Reloads plugins while preserving the manager's latest authoritative `disabled_ids` set
    /// (used for background hot-reloads so an in-flight reload never reverts a user's UI toggle).
    pub fn reload_preserving_disabled(&self, workspace_dir: Option<&Path>) -> ReloadReport {
        let seq = self.next_auto_reload_seq();
        self.reload_inner(seq, workspace_dir, None)
    }

    /// Reloads plugins tagged with a monotonic caller-assigned `reload_id`.
    ///
    /// If a newer `reload_id` has already started or completed (either before acquiring
    /// `reload_lock` or while this reload was compiling plugins), this call aborts without
    /// mutating `disabled_ids`, `last_fingerprint`, task state, or publishing a stale registry
    /// snapshot — preventing out-of-order workspace plugin leaks.
    pub fn reload_with_seq(
        &self,
        reload_id: u64,
        workspace_dir: Option<&Path>,
        disabled_ids: &[String],
    ) -> ReloadReport {
        let prev = self.latest_reload_seq.fetch_max(reload_id, Ordering::AcqRel);
        if reload_id < prev {
            return ReloadReport::default();
        }
        self.reload_inner(reload_id, workspace_dir, Some(disabled_ids))
    }

    /// Hot-reload counterpart to [`Self::reload_with_seq`] that preserves `disabled_ids`.
    pub fn reload_preserving_disabled_with_seq(
        &self,
        reload_id: u64,
        workspace_dir: Option<&Path>,
    ) -> ReloadReport {
        let prev = self.latest_reload_seq.fetch_max(reload_id, Ordering::AcqRel);
        if reload_id < prev {
            return ReloadReport::default();
        }
        self.reload_inner(reload_id, workspace_dir, None)
    }

    fn next_auto_reload_seq(&self) -> u64 {
        let mut cur = self.latest_reload_seq.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(1);
            match self.latest_reload_seq.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    fn reload_inner(
        &self,
        reload_seq: u64,
        workspace_dir: Option<&Path>,
        replace_disabled: Option<&[String]>,
    ) -> ReloadReport {
        if reload_seq < self.latest_reload_seq.load(Ordering::Acquire) {
            return ReloadReport::default();
        }
        let _guard = self
            .reload_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if reload_seq < self.latest_reload_seq.load(Ordering::Acquire) {
            return ReloadReport::default();
        }

        let disabled: HashSet<String> = match replace_disabled {
            Some(new_ids) => new_ids.iter().cloned().collect(),
            None => self
                .disabled_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        };

        let mut candidates: Vec<DiscoveredPlugin> = Vec::new();

        if let Some(ws_dir) = workspace_dir {
            collect_workspace_plugin_entries(ws_dir, &self.global_dir, &mut candidates);
        }

        let fingerprint = compute_fingerprint(&candidates);

        // Preserve existing metrics for unchanged plugin IDs across reloads if desired, or fresh.
        let mut by_id: HashMap<String, RegisteredPlugin> = HashMap::new();
        let mut ordered_ids: Vec<String> = Vec::new();
        let mut report = ReloadReport::default();

        for cand in candidates {
            let path = cand.entry_path;
            let bundle_dir = cand.bundle_dir;
            let origin = cand.origin;
            let is_symlink = cand.is_symlink;
            let loaded = if cand.missing_entry {
                Err(PluginError::Compile(format!(
                    "插件目录 '{}' 缺少入口文件 index.js",
                    bundle_dir
                        .as_deref()
                        .and_then(|d| d.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string())
                )))
            } else {
                match fs::read_to_string(&path) {
                    Ok(source) => self.runtime.inspect_plugin(path.clone(), origin, source),
                    Err(source) => Err(PluginError::Io {
                        path: path.clone(),
                        source,
                    }),
                }
            };

            let entry = match loaded {
                Ok(compiled) => {
                    report.loaded += 1;
                    let matcher = ScopeMatcher::from_manifest(&compiled.manifest);
                    let enabled = !disabled.contains(compiled.manifest.id.as_str());
                    let manifest = compiled.manifest.clone();
                    let resolved_bundle = compiled.bundle_dir.clone().or(bundle_dir);
                    RegisteredPlugin {
                        compiled: Some(Arc::new(compiled)),
                        manifest,
                        origin,
                        path,
                        bundle_dir: resolved_bundle,
                        is_symlink,
                        enabled,
                        status: PluginStatus::Loaded,
                        matcher,
                        metrics: Arc::new(PluginMetrics::default()),
                    }
                }
                Err(err) => {
                    report.errors += 1;
                    let id_source = bundle_dir.as_deref().unwrap_or(path.as_path());
                    let fallback_id = id_source
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("invalid-plugin")
                        .to_ascii_lowercase();
                    let err_msg = err.to_string();
                    push_log(
                        &self.logs,
                        &self.logs_rev,
                        &self.log_seq,
                        &fallback_id,
                        PluginLogLevel::Error,
                        err_msg.clone(),
                    );
                    let manifest = PluginManifest {
                        id: fallback_id.clone(),
                        name: id_source
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or(fallback_id),
                        version: String::new(),
                        description: String::new(),
                        priority: DEFAULT_PRIORITY,
                        scopes: Vec::new(),
                        methods: Vec::new(),
                        content_types: Vec::new(),
                        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
                        actions: Vec::new(),
                        ignore_self_proxy: true,
                        observe_only: false,
                        tick_interval_secs: None,
                    };
                    let enabled = !disabled.contains(manifest.id.as_str());
                    let metrics = Arc::new(PluginMetrics::default());
                    if let Ok(mut g) = metrics.last_error.lock() {
                        *g = Some(err_msg.clone());
                    }
                    RegisteredPlugin {
                        compiled: None,
                        manifest,
                        origin,
                        path,
                        bundle_dir,
                        is_symlink,
                        enabled,
                        status: PluginStatus::Error(err_msg),
                        matcher: ScopeMatcher::from_manifest(&PluginManifest {
                            id: String::new(),
                            name: String::new(),
                            version: String::new(),
                            description: String::new(),
                            priority: DEFAULT_PRIORITY,
                            scopes: Vec::new(),
                            methods: Vec::new(),
                            content_types: Vec::new(),
                            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
                            actions: Vec::new(),
                            ignore_self_proxy: true,
                            observe_only: false,
                            tick_interval_secs: None,
                        }),
                        metrics,
                    }
                }
            };

            let id = entry.manifest.id.clone();
            if !by_id.contains_key(&id) {
                ordered_ids.push(id.clone());
            }
            // Workspace entries come after Global entries, so inserting overwrites global on ID collision.
            by_id.insert(id, entry);
        }

        let mut plugins: Vec<RegisteredPlugin> = ordered_ids
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect();
        plugins.sort_by(|a, b| {
            a.manifest
                .priority
                .cmp(&b.manifest.priority)
                .then_with(|| a.manifest.id.cmp(&b.manifest.id))
        });

        // Abort before committing side effects or publishing if a newer reload superseded us.
        if reload_seq < self.latest_reload_seq.load(Ordering::Acquire) {
            return ReloadReport::default();
        }
        if replace_disabled.is_some() {
            let mut dguard = self
                .disabled_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *dguard = disabled;
        }
        if let Ok(mut fp) = self.last_fingerprint.lock() {
            *fp = fingerprint;
        }

        let prev_snapshot = self.snapshot();
        let next_ids: HashSet<&str> = plugins.iter().map(|p| p.manifest.id.as_str()).collect();
        let removed_pids: Vec<String> = prev_snapshot
            .plugins
            .iter()
            .filter(|p| !next_ids.contains(p.manifest.id.as_str()))
            .map(|p| p.manifest.id.clone())
            .collect();
        let disabled_pids: Vec<String> = plugins
            .iter()
            .filter(|p| !p.enabled)
            .map(|p| p.manifest.id.clone())
            .collect();

        let mut bundle_map = HashMap::new();
        for p in &plugins {
            if let Some(dir) = p.bundle_dir.as_ref() {
                bundle_map.insert(p.manifest.id.clone(), dir.clone());
            }
        }
        self.state_store.set_bundle_roots(bundle_map);
        let _ = self.task_manager.cancel_all();
        self.tasks_rev.fetch_add(1, Ordering::AcqRel);
        for pid in removed_pids {
            self.task_manager.remove_plugin(&pid);
            self.clear_logs(&pid);
            self.state_store.emit_host_event(PluginHostEvent::SetBadge {
                plugin_id: pid.clone(),
                badge: None,
            });
            self.state_store
                .emit_host_event(PluginHostEvent::NoticeClear { plugin_id: pid });
        }
        for pid in disabled_pids {
            self.state_store.emit_host_event(PluginHostEvent::SetBadge {
                plugin_id: pid,
                badge: None,
            });
        }

        let generation = self.generation_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let snapshot = Arc::new(CompiledRegistry::new(generation, plugins));
        self.publish_snapshot(snapshot);
        report
    }

    /// Updates enabled/disabled state without recompiling plugins from disk.
    pub fn set_disabled(&self, disabled_ids: &[String]) {
        let _guard = self
            .reload_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let disabled: HashSet<String> = disabled_ids.iter().cloned().collect();
        let newly_disabled: Vec<String> = {
            let mut dguard = self
                .disabled_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let newly: Vec<String> = disabled.difference(&*dguard).cloned().collect();
            *dguard = disabled.clone();
            newly
        };
        for pid in &newly_disabled {
            if self.task_manager.cancel_plugin(pid) > 0 {
                self.tasks_rev.fetch_add(1, Ordering::AcqRel);
            }
            self.state_store.emit_host_event(PluginHostEvent::SetBadge {
                plugin_id: pid.clone(),
                badge: None,
            });
        }
        let current = self.snapshot();
        let plugins: Vec<RegisteredPlugin> = current
            .plugins
            .iter()
            .map(|p| RegisteredPlugin {
                compiled: p.compiled.clone(),
                manifest: p.manifest.clone(),
                origin: p.origin,
                path: p.path.clone(),
                bundle_dir: p.bundle_dir.clone(),
                is_symlink: p.is_symlink,
                enabled: !disabled.contains(p.manifest.id.as_str()),
                status: p.status.clone(),
                matcher: p.matcher.clone(),
                metrics: Arc::clone(&p.metrics),
            })
            .collect();
        let snapshot = Arc::new(CompiledRegistry::new(current.generation, plugins));
        self.publish_snapshot(snapshot);
    }

    /// Lightweight `mtime` + size check over active workspace plugin files and `.plugin/` bundle
    /// resources (following symlinks into `~/.floatsuite/plugins` so edits to linked global plugins
    /// still trigger hot-reload).
    pub fn check_mtime_changed(&self, workspace_dir: Option<&Path>) -> bool {
        let mut candidates = Vec::new();
        if let Some(ws_dir) = workspace_dir {
            collect_workspace_plugin_entries(ws_dir, &self.global_dir, &mut candidates);
        }
        let current = compute_fingerprint(&candidates);
        self.last_fingerprint
            .lock()
            .map(|prev| *prev != current)
            .unwrap_or(false)
    }

    /// L0 atomic fast-path flag for `onRequest`.
    #[inline]
    pub fn has_request_hooks(&self) -> bool {
        self.has_request_hooks.load(Ordering::Acquire)
    }

    /// L0 atomic fast-path flag for `onResponse`.
    #[inline]
    pub fn has_response_hooks(&self) -> bool {
        self.has_response_hooks.load(Ordering::Acquire)
    }

    /// L1 Rust pre-compiled fast-path check before invoking `onRequest`.
    pub fn matches_request(&self, meta: &RequestHookMeta) -> bool {
        if !self.has_request_hooks() {
            return false;
        }
        let is_self_proxy = self.state_store.is_self_proxy_target(&meta.host, meta.port);
        let reg = self.snapshot();
        reg.request_hook_indices.iter().any(|&idx| {
            let p = &reg.plugins[idx];
            !(is_self_proxy && p.manifest.ignore_self_proxy) && p.matcher.matches_request(meta)
        })
    }

    /// L1 Rust pre-compiled fast-path check before buffering/invoking `onResponse`.
    pub fn matches_response(&self, meta: &ResponseHookMeta) -> bool {
        if !self.has_response_hooks() {
            return false;
        }
        let is_self_proxy = self.state_store.is_self_proxy_target(&meta.host, meta.port);
        let reg = self.snapshot();
        reg.response_hook_indices.iter().any(|&idx| {
            let p = &reg.plugins[idx];
            !(is_self_proxy && p.manifest.ignore_self_proxy) && p.matcher.matches_response(meta)
        })
    }

    /// L1 Rust pre-compiled fast-path check before copying payload / invoking `onWsMessage`.
    pub fn matches_ws_message(
        &self,
        scheme: &str,
        host: &str,
        port: u16,
        path: &str,
        payload_len: usize,
    ) -> bool {
        if !self.has_ws_message_hooks() {
            return false;
        }
        let is_self_proxy = self.state_store.is_self_proxy_target(host, port);
        let reg = self.snapshot();
        reg.ws_hook_indices.iter().any(|&idx| {
            let p = &reg.plugins[idx];
            !(is_self_proxy && p.manifest.ignore_self_proxy)
                && p.matcher.matches_ws(scheme, host, port, path, payload_len)
        })
    }

    /// Runs every matching `onRequest` plugin in ascending priority order.
    pub fn run_request_hooks(&self, input: RequestHookInput) -> RequestPatch {
        if !self.has_request_hooks() {
            return RequestPatch::Pass;
        }
        let is_self_proxy = self
            .state_store
            .is_self_proxy_target(&input.meta.host, input.meta.port);
        let reg = self.snapshot();
        let mut shared_input = Arc::new(input);
        let mut modified = false;
        let mut body_modified = false;
        let mut final_auto_cl = true;

        for &idx in &reg.request_hook_indices {
            let p = &reg.plugins[idx];
            let Some(compiled) = &p.compiled else {
                continue;
            };
            if (is_self_proxy && p.manifest.ignore_self_proxy)
                || !p.matcher.matches_request(&shared_input.meta)
            {
                continue;
            }
            let started = Instant::now();
            let res = self.runtime.invoke_request_shared(
                reg.generation,
                compiled,
                Arc::clone(&shared_input),
            );
            let elapsed_us = started.elapsed().as_micros() as u64;
            p.metrics.hits.fetch_add(1, Ordering::Relaxed);
            p.metrics.total_us.fetch_add(elapsed_us, Ordering::Relaxed);

            match res {
                Ok(RequestPatch::Pass) => {}
                Ok(RequestPatch::Drop) => {
                    if !p.manifest.observe_only {
                        return RequestPatch::Drop;
                    }
                }
                Ok(RequestPatch::Modify(m)) => {
                    if p.manifest.observe_only {
                        continue;
                    }
                    let input_mut = Arc::make_mut(&mut shared_input);
                    modified = true;
                    final_auto_cl &= m.auto_content_length;
                    if let Some(method) = m.method {
                        input_mut.meta.method = method;
                    }
                    let (new_path, new_query) = resolve_updated_target(
                        &input_mut.meta.path,
                        &input_mut.meta.query,
                        m.path.as_deref(),
                        m.query.as_deref(),
                    );
                    input_mut.meta.path = new_path;
                    input_mut.meta.query = new_query;
                    if let Some(hdr_edit) = m.headers {
                        apply_header_edit(&mut input_mut.headers, hdr_edit);
                        input_mut.meta.content_type =
                            header_value_ci(&input_mut.headers, "content-type");
                    }
                    if let Some(body) = m.body {
                        input_mut.meta.body_len = body.len();
                        input_mut.body = Arc::from(body.into_boxed_slice());
                        body_modified = true;
                    }
                }
                Err(err) => {
                    let msg = format!("onRequest error: {err}");
                    if let Ok(mut g) = p.metrics.last_error.lock() {
                        *g = Some(msg.clone());
                    }
                    push_log(
                        &self.logs,
                        &self.logs_rev,
                        &self.log_seq,
                        &p.manifest.id,
                        PluginLogLevel::Error,
                        msg,
                    );
                }
            }
        }

        if !modified {
            RequestPatch::Pass
        } else {
            let input = Arc::try_unwrap(shared_input).unwrap_or_else(|a| (*a).clone());
            RequestPatch::Modify(RequestMutation {
                method: Some(input.meta.method),
                path: Some(input.meta.path),
                query: Some(input.meta.query),
                headers: Some(HeaderEdit::FullReplace(input.headers)),
                body: body_modified.then(|| input.body.to_vec()),
                auto_content_length: final_auto_cl,
            })
        }
    }

    /// Runs every matching `onResponse` plugin in ascending priority order, merging tags/notes and
    /// chaining wire-level modifications safely.
    pub fn run_response_hooks(&self, input: ResponseHookInput) -> ResponsePatch {
        if !self.has_response_hooks() {
            return ResponsePatch::default();
        }
        let is_self_proxy = self
            .state_store
            .is_self_proxy_target(&input.req_meta.host, input.req_meta.port);
        let reg = self.snapshot();
        let mut wire_modified = false;
        let mut body_modified = false;
        let mut final_auto_cl = true;
        let mut merged_tags: Vec<String> = Vec::new();
        let mut merged_notes: Vec<String> = Vec::new();

        let mut meta = ResponseHookMeta {
            scheme: input.req_meta.scheme.clone(),
            host: input.req_meta.host.clone(),
            port: input.req_meta.port,
            method: input.req_meta.method.clone(),
            path: input.req_meta.path.clone(),
            query: input.req_meta.query.clone(),
            status: input.status,
            content_type: header_value_ci(&input.resp_headers, "content-type"),
            content_length: Some(input.resp_body.len()),
        };
        let mut shared_input = Arc::new(input);

        for &idx in &reg.response_hook_indices {
            let p = &reg.plugins[idx];
            let Some(compiled) = &p.compiled else {
                continue;
            };
            if (is_self_proxy && p.manifest.ignore_self_proxy)
                || !p.matcher.matches_response(&meta)
            {
                continue;
            }
            let started = Instant::now();
            let res = self.runtime.invoke_response_shared(
                reg.generation,
                compiled,
                Arc::clone(&shared_input),
            );
            let elapsed_us = started.elapsed().as_micros() as u64;
            p.metrics.hits.fetch_add(1, Ordering::Relaxed);
            p.metrics.total_us.fetch_add(elapsed_us, Ordering::Relaxed);

            match res {
                Ok(patch) => {
                    let modifies_wire = !p.manifest.observe_only && patch.modifies_wire();
                    for tag in patch.tags {
                        let trimmed = tag.trim();
                        if !trimmed.is_empty() && !merged_tags.iter().any(|t| t == trimmed) {
                            merged_tags.push(trimmed.to_string());
                        }
                    }
                    if let Some(note) = patch.note {
                        let trimmed = note.trim();
                        if !trimmed.is_empty() {
                            merged_notes.push(trimmed.to_string());
                        }
                    }
                    if modifies_wire {
                        let input_mut = Arc::make_mut(&mut shared_input);
                        wire_modified = true;
                        final_auto_cl &= patch.auto_content_length;
                        if let Some(status) = patch.status {
                            input_mut.status = status;
                            meta.status = status;
                        }
                        if let Some(reason) = patch.reason {
                            input_mut.reason = reason;
                        }
                        let prev_ce = header_value_ci(&input_mut.resp_headers, "content-encoding");
                        let patch_explicitly_set_ce = match &patch.headers {
                            Some(HeaderEdit::Patch(ops)) => ops.iter().any(|(k, v)| {
                                k.eq_ignore_ascii_case("content-encoding")
                                    && v.as_ref().is_some_and(|vals| !vals.is_empty())
                            }),
                            Some(HeaderEdit::FullReplace(list)) => {
                                let next_ce = header_value_ci(list, "content-encoding");
                                next_ce.is_some() && next_ce != prev_ce
                            }
                            None => false,
                        };
                        if let Some(hdr_edit) = patch.headers {
                            apply_header_edit(&mut input_mut.resp_headers, hdr_edit);
                            meta.content_type =
                                header_value_ci(&input_mut.resp_headers, "content-type");
                            input_mut.content_encoding =
                                header_value_ci(&input_mut.resp_headers, "content-encoding");
                        }
                        if let Some(body) = patch.body {
                            body_modified = true;
                            meta.content_length = Some(body.len());
                            input_mut.resp_body = Arc::from(body.into_boxed_slice());
                            if !patch_explicitly_set_ce {
                                input_mut
                                    .resp_headers
                                    .retain(|(k, _)| !k.eq_ignore_ascii_case("content-encoding"));
                                input_mut.content_encoding = None;
                            } else {
                                input_mut.content_encoding =
                                    header_value_ci(&input_mut.resp_headers, "content-encoding");
                            }
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("onResponse error: {err}");
                    if let Ok(mut g) = p.metrics.last_error.lock() {
                        *g = Some(msg.clone());
                    }
                    push_log(
                        &self.logs,
                        &self.logs_rev,
                        &self.log_seq,
                        &p.manifest.id,
                        PluginLogLevel::Error,
                        msg,
                    );
                }
            }
        }

        let note = if merged_notes.is_empty() {
            None
        } else {
            Some(merged_notes.join(" | "))
        };

        if !wire_modified {
            ResponsePatch {
                tags: merged_tags,
                note,
                ..ResponsePatch::default()
            }
        } else {
            let input = Arc::try_unwrap(shared_input).unwrap_or_else(|a| (*a).clone());
            ResponsePatch {
                status: Some(input.status),
                reason: Some(input.reason),
                headers: Some(HeaderEdit::FullReplace(input.resp_headers)),
                body: body_modified.then(|| input.resp_body.to_vec()),
                auto_content_length: final_auto_cl,
                tags: merged_tags,
                note,
            }
        }
    }

    /// Returns `true` when at least one enabled scoped plugin exports `onWsMessage`.
    #[inline]
    pub fn has_ws_message_hooks(&self) -> bool {
        self.has_ws_message_hooks.load(Ordering::Acquire)
    }

    /// Executes matching enabled plugins' `onWsMessage(conn, msg)` hooks in priority order.
    pub fn run_ws_message_hooks(
        &self,
        input: crate::types::WsMessageHookInput,
    ) -> crate::types::WsMessagePatch {
        if !self.has_ws_message_hooks() {
            return crate::types::WsMessagePatch::default();
        }
        let is_self_proxy = self
            .state_store
            .is_self_proxy_target(&input.host, input.port);
        let reg = self.snapshot();
        let mut shared_input = Arc::new(input);
        let mut any_payload_edit = false;
        let mut final_opcode: Option<floatsuite_core::ws_wire::WsOpcode> = None;
        let mut notes: Vec<String> = Vec::new();

        for &idx in &reg.ws_hook_indices {
            let p = &reg.plugins[idx];
            if is_self_proxy && p.manifest.ignore_self_proxy {
                continue;
            }
            let Some(compiled) = &p.compiled else {
                continue;
            };
            if !p.matcher.matches_ws(
                &shared_input.scheme,
                &shared_input.host,
                shared_input.port,
                &shared_input.path,
                shared_input.payload.len(),
            ) {
                continue;
            }
            let started = Instant::now();
            let res = self.runtime.invoke_ws_message_shared(
                reg.generation,
                compiled,
                Arc::clone(&shared_input),
            );
            let elapsed_us = started.elapsed().as_micros() as u64;
            p.metrics.hits.fetch_add(1, Ordering::Relaxed);
            p.metrics.total_us.fetch_add(elapsed_us, Ordering::Relaxed);

            match res {
                Ok(patch) => {
                    if let Some(n) = patch.note
                        && !n.trim().is_empty()
                    {
                        notes.push(n.trim().to_owned());
                    }
                    if !p.manifest.observe_only {
                        if patch.drop {
                            return crate::types::WsMessagePatch {
                                drop: true,
                                payload: None,
                                opcode: None,
                                note: (!notes.is_empty()).then(|| notes.join("; ")),
                            };
                        }
                        if patch.payload.is_some() || patch.opcode.is_some() {
                            let input_mut = Arc::make_mut(&mut shared_input);
                            if let Some(new_payload) = patch.payload {
                                input_mut.payload = new_payload;
                                any_payload_edit = true;
                            }
                            if let Some(new_op) = patch.opcode {
                                input_mut.opcode = new_op;
                                final_opcode = Some(new_op);
                            }
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("onWsMessage error: {err}");
                    if let Ok(mut g) = p.metrics.last_error.lock() {
                        *g = Some(msg.clone());
                    }
                    push_log(
                        &self.logs,
                        &self.logs_rev,
                        &self.log_seq,
                        &p.manifest.id,
                        PluginLogLevel::Error,
                        msg,
                    );
                }
            }
        }

        let final_payload = if any_payload_edit {
            let owned = Arc::try_unwrap(shared_input).unwrap_or_else(|a| (*a).clone());
            Some(owned.payload)
        } else {
            None
        };

        crate::types::WsMessagePatch {
            drop: false,
            payload: final_payload,
            opcode: final_opcode,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
        }
    }

    /// Dispatches `onWorkspaceOpen(info)` to all enabled plugins that export it.
    pub fn dispatch_workspace_open(&self, info: crate::types::LifecycleWorkspaceInfo) {
        let payload = serde_json::json!({ "root": info.root, "name": info.name });
        self.dispatch_lifecycle_hook("onWorkspaceOpen", payload, |c| c.has_workspace_open_hook);
    }

    /// Dispatches `onProxyState(state)` to all enabled plugins that export it.
    pub fn dispatch_proxy_state(&self, state: crate::types::LifecycleProxyState) {
        let payload = serde_json::json!({
            "running": state.running,
            "listenAddr": state.listen_addr,
            "interceptEnabled": state.intercept_enabled,
        });
        self.dispatch_lifecycle_hook("onProxyState", payload, |c| c.has_proxy_state_hook);
    }

    /// Polls enabled plugins declaring `manifest.tickIntervalSecs` + `export function onTick(tick)`
    /// and invokes any whose interval has elapsed. Returns how many ticks fired.
    pub fn dispatch_due_ticks(&self) -> usize {
        let reg = self.snapshot();
        let now = Instant::now();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut due: Vec<(Arc<CompiledPlugin>, u64, u64)> = Vec::new();
        {
            let mut guard = self.tick_state.lock().unwrap_or_else(|e| e.into_inner());
            for p in &reg.plugins {
                if !p.enabled {
                    continue;
                }
                let Some(compiled) = &p.compiled else {
                    continue;
                };
                if !compiled.has_tick_hook {
                    continue;
                }
                let Some(interval_secs) = p.manifest.tick_interval_secs.filter(|&s| s >= 5) else {
                    continue;
                };
                let entry = guard
                    .entry(p.manifest.id.clone())
                    .or_insert((None, 0));
                let is_due = match entry.0 {
                    None => true,
                    Some(last) => {
                        now.saturating_duration_since(last)
                            >= std::time::Duration::from_secs(interval_secs)
                    }
                };
                if is_due {
                    entry.0 = Some(now);
                    entry.1 = entry.1.saturating_add(1);
                    due.push((Arc::clone(compiled), entry.1, interval_secs));
                }
            }
        }
        let fired = due.len();
        for (compiled, count, interval_secs) in due {
            let payload = serde_json::json!({
                "count": count,
                "nowMs": now_ms,
                "intervalSecs": interval_secs,
            });
            if let Err(err) = self.runtime.invoke_lifecycle_shared(
                reg.generation,
                &compiled,
                "onTick",
                payload,
            ) {
                push_log(
                    &self.logs,
                    &self.logs_rev,
                    &self.log_seq,
                    &compiled.manifest.id,
                    PluginLogLevel::Error,
                    format!("onTick error: {err}"),
                );
            }
        }
        fired
    }

    fn dispatch_lifecycle_hook(
        &self,
        hook_name: &str,
        payload: serde_json::Value,
        predicate: impl Fn(&CompiledPlugin) -> bool,
    ) {
        let reg = self.snapshot();
        for p in &reg.plugins {
            if !p.enabled {
                continue;
            }
            let Some(compiled) = &p.compiled else {
                continue;
            };
            if !predicate(compiled) {
                continue;
            }
            if let Err(err) = self.runtime.invoke_lifecycle_shared(
                reg.generation,
                compiled,
                hook_name,
                payload.clone(),
            ) {
                push_log(
                    &self.logs,
                    &self.logs_rev,
                    &self.log_seq,
                    &p.manifest.id,
                    PluginLogLevel::Error,
                    format!("{hook_name} error: {err}"),
                );
            }
        }
    }

    /// Executes a right-click `onAction(actionId, ctx)` on a specific enabled plugin.
    pub fn run_action(
        &self,
        plugin_id: &str,
        action_id: &str,
        ctx: ActionContext,
    ) -> Result<ActionEffects, String> {
        let reg = self.snapshot();
        let Some(p) = reg.plugins.iter().find(|p| p.manifest.id == plugin_id) else {
            return Err(format!("未找到插件: {plugin_id}"));
        };
        if !p.enabled {
            return Err(format!("插件已禁用: {}", p.manifest.name));
        }
        let Some(compiled) = &p.compiled else {
            return Err(format!("插件加载失败，无法执行: {}", p.manifest.name));
        };
        if !compiled.has_action_hook {
            return Err(format!("插件未导出 onAction: {}", p.manifest.name));
        }

        let started = Instant::now();
        let res = self
            .runtime
            .invoke_action_shared(reg.generation, compiled, action_id, ctx);
        let elapsed_us = started.elapsed().as_micros() as u64;
        p.metrics.hits.fetch_add(1, Ordering::Relaxed);
        p.metrics.total_us.fetch_add(elapsed_us, Ordering::Relaxed);

        match res {
            Ok(effects) => Ok(effects),
            Err(err) => {
                let msg = format!("onAction({action_id}) error: {err}");
                if let Ok(mut g) = p.metrics.last_error.lock() {
                    *g = Some(msg.clone());
                }
                push_log(
                    &self.logs,
                    &self.logs_rev,
                    &self.log_seq,
                    &p.manifest.id,
                    PluginLogLevel::Error,
                    msg.clone(),
                );
                Err(msg)
            }
        }
    }

    /// Executes `render(ctx)` for a loaded plugin (works even while proxy hooks are disabled).
    /// Returns `Ok(None)` when the plugin does not export `render`.
    pub fn render_plugin(
        &self,
        plugin_id: &str,
        mut ctx: PluginUiContext,
    ) -> Result<Option<PluginUiPage>, String> {
        let reg = self.snapshot();
        let Some(p) = reg.plugins.iter().find(|p| p.manifest.id == plugin_id) else {
            return Err(format!("未找到插件: {plugin_id}"));
        };
        let Some(compiled) = &p.compiled else {
            return Err(match &p.status {
                PluginStatus::Error(msg) => msg.clone(),
                PluginStatus::Loaded => format!("插件未加载: {}", p.manifest.name),
            });
        };
        if !compiled.has_render_hook {
            return Ok(None);
        }
        ctx.tasks = self.task_manager.list_for_plugin(plugin_id);
        let info = plugin_info_from_registered(p);
        let logs = self.recent_logs_for_plugin(plugin_id, UI_CONTEXT_MAX_LOGS);
        match self
            .runtime
            .invoke_render_shared(reg.generation, compiled, info, logs, ctx)
        {
            Ok(page) => Ok(Some(page)),
            Err(err) => {
                let msg = format!("render() error: {err}");
                if let Ok(mut g) = p.metrics.last_error.lock() {
                    *g = Some(msg.clone());
                }
                push_log(
                    &self.logs,
                    &self.logs_rev,
                    &self.log_seq,
                    &p.manifest.id,
                    PluginLogLevel::Error,
                    msg.clone(),
                );
                Err(msg)
            }
        }
    }

    /// Executes `onEvent(eventId, payload, ctx)` (when exported) and re-renders `render(ctx)` in
    /// the same worker turn. Works even when proxy traffic hooks are paused (`enabled == false`).
    pub fn dispatch_plugin_event(
        &self,
        plugin_id: &str,
        event_id: &str,
        payload: serde_json::Value,
        mut ctx: PluginUiContext,
    ) -> Result<PluginEventOutcome, String> {
        let reg = self.snapshot();
        let Some(p) = reg.plugins.iter().find(|p| p.manifest.id == plugin_id) else {
            return Err(format!("未找到插件: {plugin_id}"));
        };
        let Some(compiled) = &p.compiled else {
            return Err(match &p.status {
                PluginStatus::Error(msg) => msg.clone(),
                PluginStatus::Loaded => format!("插件未加载: {}", p.manifest.name),
            });
        };
        ctx.tasks = self.task_manager.list_for_plugin(plugin_id);
        let info = plugin_info_from_registered(p);
        let logs = self.recent_logs_for_plugin(plugin_id, UI_CONTEXT_MAX_LOGS);
        match self.runtime.invoke_event_shared(
            reg.generation,
            compiled,
            info,
            logs,
            event_id,
            payload,
            ctx,
        )
        {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                let msg = format!("onEvent({event_id}) error: {err}");
                if let Ok(mut g) = p.metrics.last_error.lock() {
                    *g = Some(msg.clone());
                }
                push_log(
                    &self.logs,
                    &self.logs_rev,
                    &self.log_seq,
                    &p.manifest.id,
                    PluginLogLevel::Error,
                    msg.clone(),
                );
                Err(msg)
            }
        }
    }

    /// Returns UI snapshot of all discovered plugins.
    pub fn list_plugins(&self) -> Vec<PluginInfo> {
        let reg = self.snapshot();
        reg.plugins.iter().map(plugin_info_from_registered).collect()
    }

    /// Zero-copy `Arc<[ResolvedPluginMenuAction]>` lookup for all enabled loaded plugins
    /// supporting `target`.
    pub fn actions_for_target_arc(
        &self,
        target: ActionTarget,
    ) -> Arc<[ResolvedPluginMenuAction]> {
        let reg = self.snapshot();
        Arc::clone(&reg.actions_by_target[action_target_index(target)])
    }

    /// Returns resolved context-menu actions for all enabled loaded plugins supporting `target`.
    ///
    /// Actions with `requires_selection: true` are automatically omitted on non-selection targets
    /// (`History`, `Proxy`, `File`, `Folder`). Actions targeting `Proxy` also apply to
    /// `ProxyRequest` unless explicitly overridden on `ProxyRequest`.
    pub fn actions_for_target(&self, target: ActionTarget) -> Vec<ResolvedPluginMenuAction> {
        let reg = self.snapshot();
        reg.actions_by_target[action_target_index(target)].to_vec()
    }

    /// Returns recent logs for `plugin_id`.
    pub fn logs_for_plugin(&self, plugin_id: &str) -> Vec<PluginLogEntry> {
        self.logs
            .lock()
            .ok()
            .and_then(|map| map.get(plugin_id).map(|q| q.iter().cloned().collect()))
            .unwrap_or_default()
    }

    /// Returns at most the newest `max_entries` logs for `plugin_id` in chronological order.
    fn recent_logs_for_plugin(&self, plugin_id: &str, max_entries: usize) -> Vec<PluginLogEntry> {
        self.logs
            .lock()
            .ok()
            .and_then(|map| {
                map.get(plugin_id).map(|q| {
                    let start = q.len().saturating_sub(max_entries);
                    q.iter().skip(start).cloned().collect()
                })
            })
            .unwrap_or_default()
    }

    /// Clears recorded logs for `plugin_id`.
    pub fn clear_logs(&self, plugin_id: &str) {
        if let Ok(mut map) = self.logs.lock()
            && map.remove(plugin_id).is_some()
        {
            self.logs_rev.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn snapshot(&self) -> Arc<CompiledRegistry> {
        self.registry
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|e| Arc::clone(&e.into_inner()))
    }

    fn publish_snapshot(&self, snapshot: Arc<CompiledRegistry>) {
        let any_req = snapshot.plugins.iter().any(|p| {
            p.enabled
                && p.matcher.has_any_scope()
                && p.compiled.as_ref().is_some_and(|c| c.has_request_hook)
        });
        let any_resp = snapshot.plugins.iter().any(|p| {
            p.enabled
                && p.matcher.has_any_scope()
                && p.compiled.as_ref().is_some_and(|c| c.has_response_hook)
        });
        let any_ws = snapshot.plugins.iter().any(|p| {
            p.enabled
                && p.matcher.has_any_scope()
                && p.compiled.as_ref().is_some_and(|c| c.has_ws_message_hook)
        });
        let active_tick_ids: HashSet<&str> = snapshot
            .plugins
            .iter()
            .filter(|p| p.compiled.as_ref().is_some_and(|c| c.has_tick_hook))
            .map(|p| p.manifest.id.as_str())
            .collect();
        if let Ok(mut tick_guard) = self.tick_state.lock() {
            tick_guard.retain(|id, _| active_tick_ids.contains(id.as_str()));
        }
        if let Ok(mut guard) = self.registry.write() {
            *guard = snapshot;
        }
        self.has_request_hooks.store(any_req, Ordering::Release);
        self.has_response_hooks.store(any_resp, Ordering::Release);
        self.has_ws_message_hooks.store(any_ws, Ordering::Release);
        self.registry_rev.fetch_add(1, Ordering::AcqRel);
    }

    /// Searches across loaded plugin metadata, recent plugin logs, and any enabled plugin's
    /// optional `export function onSearch(query, ctx)` hook (250ms read-only budget per plugin).
    pub fn search_plugins(
        &self,
        query: &floatsuite_core::search::SearchQuery,
        matcher: &floatsuite_core::search::CompiledMatcher,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Vec<crate::types::PluginSearchHit> {
        if limit == 0 || query.pattern.is_empty() || cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let reg = self.snapshot();
        let mut out = Vec::with_capacity(limit.min(32));

        // 1. Instant metadata & recent log match across loaded plugins (zero JS cost).
        for p in &reg.plugins {
            if cancel.load(Ordering::Relaxed) || out.len() >= limit {
                break;
            }
            let meta_blob = format!(
                "{} {} {}",
                p.manifest.name, p.manifest.id, p.manifest.description
            );
            if let Some((_, snippet, highlight)) =
                floatsuite_core::search::extract_first_snippet(&meta_blob, matcher)
            {
                out.push(crate::types::PluginSearchHit {
                    plugin_id: p.manifest.id.clone(),
                    plugin_name: p.manifest.name.clone(),
                    bundle_dir: p.bundle_dir.clone(),
                    plugin_path: p.path.clone(),
                    title: p.manifest.name.clone(),
                    subtitle: Some(format!("插件 · {}", p.manifest.id)),
                    snippet,
                    highlight,
                    event_id: None,
                    payload: serde_json::Value::Null,
                    history_id: None,
                    file_path: None,
                });
            }

            if out.len() >= limit {
                break;
            }
            let logs = self.recent_logs_for_plugin(&p.manifest.id, 60);
            for entry in logs.iter().rev() {
                if cancel.load(Ordering::Relaxed) || out.len() >= limit {
                    break;
                }
                if let Some((_, snippet, highlight)) =
                    floatsuite_core::search::extract_first_snippet(&entry.message, matcher)
                {
                    out.push(crate::types::PluginSearchHit {
                        plugin_id: p.manifest.id.clone(),
                        plugin_name: p.manifest.name.clone(),
                        bundle_dir: p.bundle_dir.clone(),
                        plugin_path: p.path.clone(),
                        title: format!("{} · 日志", p.manifest.name),
                        subtitle: Some("最近日志".to_owned()),
                        snippet,
                        highlight,
                        event_id: None,
                        payload: serde_json::Value::Null,
                        history_id: None,
                        file_path: None,
                    });
                    break;
                }
            }
        }

        // 2. Custom `onSearch(query, ctx)` hook for enabled plugins that export it —
        //    fanned out in parallel across the Fast worker pool with cooperative cancellation
        //    and error logging.
        if !cancel.load(Ordering::Relaxed) && out.len() < limit {
            let search_targets: Vec<&RegisteredPlugin> = reg
                .plugins
                .iter()
                .filter(|p| {
                    p.enabled && p.compiled.as_ref().is_some_and(|c| c.has_search_hook)
                })
                .collect();
            if !search_targets.is_empty() {
                let per_plugin_limit = limit.saturating_sub(out.len()).min(30);
                let pq = crate::types::PluginSearchQuery {
                    query: query.pattern.clone(),
                    case_sensitive: query.case_sensitive,
                    whole_word: query.whole_word,
                    regex: query.is_regex,
                    limit: per_plugin_limit,
                };
                let local_cancel = Arc::new(AtomicBool::new(cancel.load(Ordering::Relaxed)));
                let bridge_done = Arc::new(AtomicBool::new(false));
                let results: Vec<Result<Vec<crate::types::RawPluginSearchHit>, PluginError>> =
                    std::thread::scope(|s| {
                        let lc_bridge = Arc::clone(&local_cancel);
                        let done_bridge = Arc::clone(&bridge_done);
                        s.spawn(move || {
                            while !done_bridge.load(Ordering::Acquire) {
                                if cancel.load(Ordering::Relaxed) {
                                    lc_bridge.store(true, Ordering::Release);
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        });

                        let handles: Vec<_> = search_targets
                            .iter()
                            .map(|p| {
                                let compiled = p.compiled.as_ref().expect("filtered has_search_hook");
                                let rt = Arc::clone(&self.runtime);
                                let pq_ref = &pq;
                                let lc = Arc::clone(&local_cancel);
                                let generation = reg.generation;
                                s.spawn(move || {
                                    if lc.load(Ordering::Acquire) {
                                        return Ok(Vec::new());
                                    }
                                    rt.invoke_search_cancellable_shared(
                                        generation, compiled, pq_ref, lc,
                                    )
                                })
                            })
                            .collect();

                        let collected: Vec<_> = handles
                            .into_iter()
                            .map(|h| {
                                h.join().unwrap_or_else(|_| {
                                    Err(PluginError::Runtime("onSearch worker panicked".to_owned()))
                                })
                            })
                            .collect();
                        bridge_done.store(true, Ordering::Release);
                        collected
                    });

                for (p, res) in search_targets.into_iter().zip(results) {
                    if cancel.load(Ordering::Relaxed) || out.len() >= limit {
                        break;
                    }
                    match res {
                        Ok(raw_hits) => {
                            for raw in raw_hits {
                                if out.len() >= limit {
                                    break;
                                }
                                let base_snippet = raw
                                    .snippet
                                    .clone()
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| raw.subtitle.clone())
                                    .unwrap_or_else(|| raw.title.clone());
                                let (snippet, highlight) =
                                    floatsuite_core::search::extract_first_snippet(
                                        &base_snippet,
                                        matcher,
                                    )
                                    .map(|(_, s, hl)| (s, hl))
                                    .unwrap_or_else(|| (base_snippet, 0..0));
                                out.push(crate::types::PluginSearchHit {
                                    plugin_id: p.manifest.id.clone(),
                                    plugin_name: p.manifest.name.clone(),
                                    bundle_dir: p.bundle_dir.clone(),
                                    plugin_path: p.path.clone(),
                                    title: raw.title,
                                    subtitle: raw.subtitle,
                                    snippet,
                                    highlight,
                                    event_id: raw.event_id,
                                    payload: raw.payload,
                                    history_id: raw.history_id,
                                    file_path: raw.file_path,
                                });
                            }
                        }
                        Err(err) => {
                            if !cancel.load(Ordering::Relaxed) {
                                let msg = format!("onSearch error: {err}");
                                if let Ok(mut g) = p.metrics.last_error.lock() {
                                    *g = Some(msg.clone());
                                }
                                push_log(
                        &self.logs,
                        &self.logs_rev,
                        &self.log_seq,
                        &p.manifest.id,
                        PluginLogLevel::Error,
                        msg,
                    );
                            }
                        }
                    }
                }
            }
        }

        out
    }
}

fn parse_host_port_addr(addr: &str) -> Option<(String, u16)> {
    let trimmed = addr.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme)
        .rsplit('@')
        .next()
        .unwrap_or(without_scheme)
        .trim();
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket.find(']')?;
        let host = &after_bracket[..end];
        let port_str = after_bracket[end + 1..].strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        Some((host.to_ascii_lowercase(), port))
    } else {
        let (host, port_str) = authority.rsplit_once(':')?;
        let port = port_str.parse::<u16>().ok()?;
        Some((host.to_ascii_lowercase(), port))
    }
}

fn is_loopback_host(host_lower: &str) -> bool {
    if matches!(host_lower, "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    host_lower
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_wildcard_host(host_lower: &str) -> bool {
    matches!(host_lower, "0.0.0.0" | "::" | "0:0:0:0:0:0:0:0")
}

/// Returns `true` when `(target_host, target_port)` points to FloatSuite's own local proxy listen
/// address (`proxy_addr`).
pub(crate) fn is_self_proxy_target(
    proxy_addr: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> bool {
    let Some(addr) = proxy_addr.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let Some((listen_host, listen_port)) = parse_host_port_addr(addr) else {
        return false;
    };
    if target_port != listen_port {
        return false;
    }
    let clean_target = target_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if clean_target == listen_host {
        return true;
    }
    if is_wildcard_host(&listen_host) {
        return is_loopback_host(&clean_target) || is_wildcard_host(&clean_target);
    }
    if is_loopback_host(&listen_host) {
        return is_loopback_host(&clean_target);
    }
    false
}

/// Applies a [`HeaderEdit`] to a mutable header list, preserving original header order and casing
/// for untouched headers and performing case-insensitive replacements/deletions.
pub fn apply_header_edit(headers: &mut Vec<(String, String)>, edit: HeaderEdit) {
    match edit {
        HeaderEdit::FullReplace(new_list) => {
            *headers = new_list;
        }
        HeaderEdit::Patch(ops) => {
            for (name, replacement) in ops {
                let mut first_pos: Option<usize> = None;
                let mut i = 0;
                while i < headers.len() {
                    if headers[i].0.eq_ignore_ascii_case(&name) {
                        if first_pos.is_none() {
                            first_pos = Some(i);
                        }
                        headers.remove(i);
                    } else {
                        i += 1;
                    }
                }
                if let Some(vals) = replacement {
                    let insert_at = first_pos.unwrap_or(headers.len());
                    for (offset, val) in vals.into_iter().enumerate() {
                        headers.insert(insert_at + offset, (name.clone(), val));
                    }
                }
            }
        }
    }
}

fn header_value_ci(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

fn plugin_info_from_registered(p: &RegisteredPlugin) -> PluginInfo {
    PluginInfo {
        manifest: p.manifest.clone(),
        origin: p.origin,
        path: p.path.clone(),
        bundle_dir: p.bundle_dir.clone(),
        is_symlink: p.is_symlink,
        enabled: p.enabled,
        status: p.status.clone(),
        has_request_hook: p.compiled.as_ref().is_some_and(|c| c.has_request_hook),
        has_response_hook: p.compiled.as_ref().is_some_and(|c| c.has_response_hook),
        has_action_hook: p.compiled.as_ref().is_some_and(|c| c.has_action_hook),
        has_render_hook: p.compiled.as_ref().is_some_and(|c| c.has_render_hook),
        has_event_hook: p.compiled.as_ref().is_some_and(|c| c.has_event_hook),
        has_search_hook: p.compiled.as_ref().is_some_and(|c| c.has_search_hook),
        hits: p.metrics.hits.load(Ordering::Relaxed),
        total_us: p.metrics.total_us.load(Ordering::Relaxed),
        last_error: p.metrics.last_error.lock().ok().and_then(|g| g.clone()),
    }
}

fn collect_workspace_plugin_entries(
    ws_dir: &Path,
    global_dir: &Path,
    out: &mut Vec<DiscoveredPlugin>,
) {
    let Ok(entries) = fs::read_dir(ws_dir) else {
        return;
    };
    let mut found: Vec<DiscoveredPlugin> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let p = entry.path();
        if is_plugin_bundle_dir(&p) {
            let is_symlink = floatsuite_core::workspace::is_path_symlink(&p);
            let origin = if floatsuite_core::workspace::is_symlink_pointing_into(&p, global_dir) {
                PluginOrigin::Global
            } else {
                PluginOrigin::Workspace
            };
            let (entry_path, missing_entry) = match resolve_plugin_bundle_entry(&p) {
                Some(ep) => (ep, false),
                None => (p.join("index.js"), true),
            };
            found.push(DiscoveredPlugin {
                entry_path,
                bundle_dir: Some(p),
                origin,
                is_symlink,
                missing_entry,
            });
        }
    }
    // Always order Global (linked) entries before Workspace-local entries so Workspace bundles
    // deterministically win on manifest ID collision regardless of alphabetical folder names.
    found.sort_by(|a, b| {
        (a.origin == PluginOrigin::Workspace)
            .cmp(&(b.origin == PluginOrigin::Workspace))
            .then_with(|| a.entry_path.cmp(&b.entry_path))
    });
    out.extend(found);
}

/// Zero-execution preview of plugin display name and description for the global catalog.
///
/// Prefers `<bundle>/package.json` (`floatsuite.displayName` / `floatsuite.name` / `displayName` /
/// `name` and `floatsuite.description` / `description`), falling back to scanning `export const
/// manifest` in the entry script for legacy plugins without a `package.json` manifest.
fn extract_static_manifest_preview(entry_path: &Path) -> (Option<String>, String) {
    let mut pkg_name: Option<String> = None;
    let mut pkg_has_display_name = false;
    let mut pkg_desc = String::new();
    if let Some(bundle_dir) = crate::types::bundle_dir_for_path(entry_path)
        && let Ok(Some(m)) = crate::quickjs::parse_package_json_manifest(&bundle_dir, "")
    {
        if !m.name.is_empty() {
            pkg_has_display_name = m.name != m.id;
            pkg_name = Some(m.name);
        }
        pkg_desc = m.description;
    }
    if pkg_has_display_name && !pkg_desc.is_empty() {
        return (pkg_name, pkg_desc);
    }

    let Ok(raw) = fs::read_to_string(entry_path) else {
        return (pkg_name, pkg_desc);
    };
    let head: String = raw.chars().take(4096).collect();
    let Some(manifest_pos) = head.find("manifest") else {
        return (pkg_name, pkg_desc);
    };
    let after = &head[manifest_pos..];
    let Some(brace_pos) = after.find('{') else {
        return (pkg_name, pkg_desc);
    };
    let block = &after[brace_pos..];
    let js_name =
        extract_js_string_field(block, "displayName").or_else(|| extract_js_string_field(block, "name"));
    let js_desc = extract_js_string_field(block, "description").unwrap_or_default();

    let final_name = if pkg_has_display_name {
        pkg_name
    } else {
        js_name.or(pkg_name)
    };
    let final_desc = if !pkg_desc.is_empty() {
        pkg_desc
    } else {
        js_desc
    };
    (final_name, final_desc)
}

fn extract_js_string_field(block: &str, key: &str) -> Option<String> {
    let bytes = block.as_bytes();
    let key_bytes = key.as_bytes();
    let mut i = 0;
    while i + key_bytes.len() < bytes.len() {
        if &bytes[i..i + key_bytes.len()] == key_bytes {
            let prev_ok = i == 0 || {
                let c = bytes[i - 1];
                !(c.is_ascii_alphanumeric() || c == b'_' || c == b'$')
            };
            if prev_ok {
                let mut j = i + key_bytes.len();
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    j += 1;
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                        j += 1;
                    }
                    if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                        let quote = bytes[j];
                        j += 1;
                        let mut out = String::new();
                        let chars = block[j..].chars();
                        let mut escaped = false;
                        for ch in chars {
                            if escaped {
                                out.push(ch);
                                escaped = false;
                            } else if ch == '\\' {
                                escaped = true;
                            } else if ch as u32 == u32::from(quote) {
                                let trimmed = out.trim();
                                return if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed.to_owned())
                                };
                            } else {
                                out.push(ch);
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn collect_bundle_fingerprint_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    for p in children {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.starts_with('.') {
                continue;
            }
            if name == "node_modules" {
                // Record a single O(1) mtime entry for `node_modules` without recursing into
                // thousands of dependency files.
                out.push(p);
                continue;
            }
        }
        let Ok(sym_meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            // Skip nested directory symlinks inside a bundle to avoid symlink loops and out-of-tree walks.
            if p.is_file() {
                out.push(p);
            }
            continue;
        }
        if sym_meta.is_dir() {
            collect_bundle_fingerprint_files(&p, depth + 1, out);
        } else if sym_meta.is_file() {
            out.push(p);
        }
    }
}

fn compute_fingerprint(candidates: &[DiscoveredPlugin]) -> Vec<(PathBuf, u64, u64)> {
    let mut files = Vec::new();
    for cand in candidates {
        if let Some(dir) = cand.bundle_dir.as_ref() {
            collect_bundle_fingerprint_files(dir, 0, &mut files);
        } else {
            files.push(cand.entry_path.clone());
        }
    }
    files
        .into_iter()
        .map(|path| {
            let meta = fs::metadata(&path).ok();
            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            (path, len, mtime)
        })
        .collect()
}

fn push_log(
    logs: &Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>>,
    logs_rev: &AtomicU64,
    log_seq: &AtomicU64,
    plugin_id: &str,
    level: PluginLogLevel,
    message: String,
) {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let seq = log_seq.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    if let Ok(mut map) = logs.lock() {
        let queue = if let Some(existing) = map.get_mut(plugin_id) {
            existing
        } else {
            map.entry(plugin_id.to_owned()).or_default()
        };
        if queue.len() >= MAX_LOGS_PER_PLUGIN {
            queue.pop_front();
        }
        queue.push_back(PluginLogEntry {
            seq,
            timestamp_ms,
            level,
            message,
        });
    }
    logs_rev.fetch_add(1, Ordering::AcqRel);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::{builtin_templates, extract_builtin_plugin};
    use crate::types::ActionRequestData;

    fn write_bundle(dir: &Path, name: &str, src: &str) -> PathBuf {
        let bundle = dir.join(name);
        fs::create_dir_all(&bundle).expect("create bundle dir");
        let entry = bundle.join("index.js");
        fs::write(&entry, src).expect("write bundle index.js");
        entry
    }

    #[test]
    fn global_plugins_do_not_auto_inherit_and_symlink_opt_in_loads_as_global_origin() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        write_bundle(
            global.path(),
            "shared.plugin",
            r#"
            export const manifest = { id: "shared", name: "Global Shared", description: "来自全局库", scopes: ["*"] };
            export function onRequest(req) { return { headers: { "X-From": "global" } }; }
            "#,
        );
        write_bundle(
            global.path(),
            "unlinked.plugin",
            r#"
            export const manifest = { id: "unlinked", name: "Global Unlinked", scopes: ["*"] };
            "#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());

        // 1) Reload without a trusted workspace loads ZERO plugins (global does not auto-inherit).
        let untrusted = mgr.reload(None, &[]);
        assert_eq!(untrusted.loaded, 0);
        assert_eq!(untrusted.errors, 0);
        assert!(mgr.list_plugins().is_empty());

        // 2) Reload with empty workspace also loads ZERO plugins, while catalog lists both global bundles.
        let empty_ws = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(empty_ws.loaded, 0);
        let cat_before = mgr.list_global_catalog(Some(ws.path()));
        assert_eq!(cat_before.len(), 2);
        assert!(cat_before.iter().all(|c| !c.linked_in_workspace));
        let shared_cat = cat_before
            .iter()
            .find(|c| c.dir_name == "shared.plugin")
            .expect("shared in catalog");
        assert_eq!(shared_cat.display_name, "Global Shared");
        assert_eq!(shared_cat.description, "来自全局库");

        // 3) Symlink `shared.plugin` into workspace -> loads with origin=Global, is_symlink=true.
        floatsuite_core::workspace::create_dir_link(
            &global.path().join("shared.plugin"),
            &ws.path().join("shared.plugin"),
        )
        .expect("symlink shared.plugin");
        write_bundle(ws.path(), "broken.plugin", "export const manifest = {{{ SYNTAX ERROR");

        // Legacy single-file `.js` and `.plugin` files are strictly ignored.
        fs::write(
            ws.path().join("legacy.js"),
            r#"export const manifest = { id: "legacy-js", name: "Legacy JS", scopes: ["*"] };"#,
        )
        .expect("write legacy js");
        fs::write(
            ws.path().join("legacy-single.plugin"),
            r#"export const manifest = { id: "legacy-single", name: "Legacy Single", scopes: ["*"] };"#,
        )
        .expect("write legacy single plugin");

        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.errors, 1);

        let list = mgr.list_plugins();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|p| p.manifest.id != "unlinked"));
        assert!(list.iter().all(|p| p.manifest.id != "legacy-js" && p.manifest.id != "legacy-single"));
        let shared = list.iter().find(|p| p.manifest.id == "shared").expect("shared");
        assert_eq!(shared.origin, PluginOrigin::Global);
        assert!(shared.is_symlink);
        assert_eq!(shared.manifest.name, "Global Shared");

        let cat_after = mgr.list_global_catalog(Some(ws.path()));
        assert!(
            cat_after
                .iter()
                .find(|c| c.dir_name == "shared.plugin")
                .expect("shared cat")
                .linked_in_workspace
        );
        assert!(
            !cat_after
                .iter()
                .find(|c| c.dir_name == "unlinked.plugin")
                .expect("unlinked cat")
                .linked_in_workspace
        );

        let broken = list.iter().find(|p| p.manifest.id == "broken").expect("broken");
        assert_eq!(broken.origin, PluginOrigin::Workspace);
        assert!(!broken.is_symlink);
        assert!(matches!(broken.status, PluginStatus::Error(_)));

        // Valid symlinked global plugin executes cleanly despite broken sibling plugin
        let req = RequestHookInput {
            meta: RequestHookMeta {
                scheme: "https".to_string(),
                host: "api.example.com".to_string(),
                port: 443,
                method: "GET".to_string(),
                path: "/ping".to_string(),
                query: String::new(),
                content_type: None,
                body_len: 0,
            },
            headers: vec![("Host".to_string(), "api.example.com".to_string())],
            body: Arc::from(&b""[..]),
        };
        match mgr.run_request_hooks(req) {
            RequestPatch::Modify(m) => {
                let Some(HeaderEdit::FullReplace(hdrs)) = m.headers else {
                    panic!("expected headers");
                };
                assert!(hdrs.iter().any(|(k, v)| k == "X-From" && v == "global"));
            }
            other => panic!("expected Modify, got {other:?}"),
        }
    }

    #[test]
    fn concurrent_worker_pool_executes_hooks_in_parallel_without_errors() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        write_bundle(
            ws.path(),
            "signer.plugin",
            r#"
            export const manifest = { id: "signer", name: "Signer", scopes: ["*"] };
            export function onRequest(req) {
                const h = fs.crypto.sha256(req.path + ":" + req.body);
                return { headers: { "X-Hash": h } };
            }
            "#,
        );

        let mgr = Arc::new(PluginManager::new(global.path().to_path_buf()));
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.errors, 0);

        let mut threads = Vec::new();
        for tid in 0..8usize {
            let mgr_c = Arc::clone(&mgr);
            threads.push(std::thread::spawn(move || {
                for i in 0..25usize {
                    let body = format!("payload-{tid}-{i}");
                    let req = RequestHookInput {
                        meta: RequestHookMeta {
                            scheme: "https".to_string(),
                            host: "api.example.com".to_string(),
                            port: 443,
                            method: "POST".to_string(),
                            path: format!("/job/{tid}/{i}"),
                            query: String::new(),
                            content_type: Some("text/plain".to_string()),
                            body_len: body.len(),
                        },
                        headers: vec![("Host".to_string(), "api.example.com".to_string())],
                        body: Arc::from(body.as_bytes()),
                    };
                    match mgr_c.run_request_hooks(req) {
                        RequestPatch::Modify(m) => {
                            let Some(HeaderEdit::FullReplace(hdrs)) = m.headers else {
                                panic!("missing headers");
                            };
                            assert!(hdrs.iter().any(|(k, v)| k == "X-Hash" && v.len() == 64));
                        }
                        other => panic!("unexpected result: {other:?}"),
                    }
                }
            }));
        }
        for t in threads {
            t.join().expect("worker thread join");
        }
        let info = mgr.list_plugins();
        assert_eq!(info[0].hits, 200);
    }

    #[test]
    fn builtin_templates_compile_and_execute_cleanly() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        let templates = builtin_templates();
        assert_eq!(templates.len(), 4);
        for tpl in templates {
            let bundle = ws.path().join(&tpl.bundle_name);
            extract_builtin_plugin(tpl, &bundle, None).expect("extract builtin bundle");
        }
        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.loaded, templates.len());
        assert_eq!(report.errors, 0);

        // 1) Execute `codec` right-click selection action (`decode_base64`) on Repeater selection
        let effects = mgr
            .run_action(
                "codec",
                "decode_base64",
                ActionContext {
                    target: ActionTarget::Repeater,
                    history: None,
                    request: Some(ActionRequestData {
                        scheme: "https".to_string(),
                        host: "api.example.com".to_string(),
                        port: 443,
                        method: "POST".to_string(),
                        path: "/v1/submit".to_string(),
                        query: String::new(),
                        headers: vec![("Host".to_string(), "api.example.com".to_string())],
                        body: Arc::from(b"SGVsbG8gRmxvYXRTdWl0ZQ==".as_slice()),
                    }),
                    response: None,
                    file: None,
                    folder: None,
                    selection: Some("SGVsbG8gRmxvYXRTdWl0ZQ==".to_owned()),
                },
            )
            .expect("run codec decode_base64 action");
        assert_eq!(
            effects.replace_selection.as_deref(),
            Some("Hello FloatSuite"),
            "codec decode_base64 must replace selection in editable Repeater"
        );

        // 2) Verify all 4 built-in plugins render cleanly with zero errors
        for tpl in templates {
            let page = mgr
                .render_plugin(&tpl.id, PluginUiContext::default())
                .unwrap_or_else(|e| panic!("render {} failed: {e}", tpl.id))
                .unwrap_or_else(|| panic!("{} returned empty render page", tpl.id));
            assert!(
                !page.body.is_empty(),
                "built-in plugin {} rendered empty body",
                tpl.id
            );
        }

        // 3) Run full DryRun verification (`check_plugin_source`) on all 4 built-in bundles
        for tpl in templates {
            let bundle = ws.path().join(&tpl.bundle_name);
            let entry = bundle.join("index.js");
            let source = fs::read_to_string(&entry).expect("read entry");
            let report = crate::verify::check_plugin_source(
                entry,
                source,
                crate::verify::PluginCheckOptions::default(),
            );
            assert!(
                report.ok,
                "built-in plugin {} failed DryRun check: errors={:?} warnings={:?}",
                tpl.id, report.errors, report.warnings
            );
            assert!(
                report.warnings.is_empty(),
                "built-in plugin {} has DryRun warnings: {:?}",
                tpl.id, report.warnings
            );
        }
    }

    #[test]
    fn dot_plugin_overrides_js_and_shares_fs_state_between_hooks_render_and_events() {
        let ws = tempfile::tempdir().expect("ws");
        let global = tempfile::tempdir().expect("global");

        // Legacy standalone `.js` is ignored; only `.plugin/` directory bundle is loaded.
        fs::write(
            ws.path().join("demo.js"),
            r#"export const manifest = { id: "demo", name: "Old JS", scopes: ["*"] };"#,
        )
        .expect("write old js");
        write_bundle(
            ws.path(),
            "demo.plugin",
            r#"
            export const manifest = { id: "demo", name: "New Plugin", scopes: ["*"] };
            export function onResponse(req, resp) {
                floatsuite.data.appendJsonl("hits.jsonl", { host: req.host, status: resp.status });
            }
            export function render(ctx) {
                const hits = floatsuite.data.readJsonl("hits.jsonl");
                const filter = ctx.values.filter || "";
                return {
                    title: "Demo Page",
                    body: [
                        { type: "stat", label: "Hits", value: String(hits.length) },
                        { type: "text", text: "filter=" + filter },
                    ],
                };
            }
            export function onEvent(eventId, payload, ctx) {
                if (eventId === "reset") {
                    floatsuite.data.clear();
                    return { notify: "cleared", setValues: { filter: "" } };
                }
                if (eventId === "copy_count") {
                    return { copy: String(floatsuite.data.readJsonl("hits.jsonl").length) };
                }
            }
            "#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.errors, 0);
        let plugins = mgr.list_plugins();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].manifest.name, "New Plugin");
        assert!(plugins[0].has_render_hook);
        assert!(plugins[0].has_event_hook);

        // Proxy onResponse updates fs.state -> visible in render() across worker pool.
        let _ = mgr.run_response_hooks(ResponseHookInput {
            req_meta: RequestHookMeta {
                scheme: "https".to_owned(),
                host: "api.target.local".to_owned(),
                port: 443,
                method: "GET".to_owned(),
                path: "/v1".to_owned(),
                query: String::new(),
                content_type: None,
                body_len: 0,
            },
            req_headers: vec![("Host".to_owned(), "api.target.local".to_owned())],
            req_body: Arc::from(&[][..]),
            status: 200,
            reason: "OK".to_owned(),
            resp_headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            resp_body: Arc::from(b"{}".as_slice()),
            content_encoding: None,
        });

        let mut ui_ctx = PluginUiContext::default();
        ui_ctx
            .values
            .insert("filter".to_owned(), serde_json::json!("api"));
        let page = mgr
            .render_plugin("demo", ui_ctx.clone())
            .expect("render")
            .expect("has page");
        assert_eq!(page.title.as_deref(), Some("Demo Page"));
        assert!(matches!(
            &page.body[0],
            crate::types::PluginUiNode::Stat { value, .. } if value == "1"
        ));

        // Disabling proxy hooks still allows rendering and interacting with the plugin page.
        mgr.set_disabled(&["demo".to_owned()]);
        let out = mgr
            .dispatch_plugin_event("demo", "copy_count", serde_json::Value::Null, ui_ctx.clone())
            .expect("event while disabled");
        assert_eq!(out.effects.copy.as_deref(), Some("1"));

        let reset = mgr
            .dispatch_plugin_event("demo", "reset", serde_json::Value::Null, ui_ctx)
            .expect("reset event");
        assert_eq!(reset.effects.notify.as_deref(), Some("cleared"));
        assert_eq!(
            reset.set_values.get("filter"),
            Some(&serde_json::json!(""))
        );
        let after_page = reset.page.expect("re-rendered page");
        assert!(matches!(
            &after_page.body[0],
            crate::types::PluginUiNode::Stat { value, .. } if value == "0"
        ));
    }

    #[test]
    fn context_menu_targets_bindings_selection_folder_and_replace_proxy_roundtrip() {
        use crate::types::{ActionFolderData, ActionPlacement};

        let ws = tempfile::tempdir().expect("ws");
        let global = tempfile::tempdir().expect("global");
        write_bundle(
            ws.path(),
            "menu-demo.plugin",
            r#"
export const manifest = {
  id: "menu-demo",
  name: "菜单演示",
  version: "1.0.0",
  actions: [
    {
      id: "sign_proxy",
      title: "默认标题",
      group: ["L1", "L2", "L3", "L4-dropped"],
      placement: "auto",
      order: 50,
      targets: [
        "proxy",
        { target: "proxy.request", title: "报文区覆盖标题", group: ["签名"], placement: "top", order: 10 },
        { target: "folder", group: "目录操作" },
      ],
    },
    {
      id: "decode_sel",
      title: "解码选中文本",
      requiresSelection: true,
      targets: ["proxy", "editor", "history.response", "repeater.response"],
    },
  ],
};

export function onAction(actionId, ctx) {
  if (actionId === "sign_proxy" && ctx.target === "proxy.request") {
    return {
      replaceProxy: { headers: { "X-Proxy-Signed": ctx.selection || "none" } },
      notify: `signed:${ctx.selection}`,
    };
  }
  if (actionId === "sign_proxy" && ctx.target === "folder") {
    return { copy: `${ctx.folder.name}:${ctx.folder.relativePath}` };
  }
  if (actionId === "decode_sel") {
    return { copy: `${ctx.target}:${ctx.selection}` };
  }
}
"#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.loaded, 1);
        assert_eq!(report.errors, 0);

        // Proxy queue row (non-selection): gets sign_proxy with group capped at 3; decode_sel is omitted!
        let proxy_row_actions = mgr.actions_for_target(ActionTarget::Proxy);
        assert_eq!(proxy_row_actions.len(), 1);
        assert_eq!(proxy_row_actions[0].action_id, "sign_proxy");
        assert_eq!(proxy_row_actions[0].title, "默认标题");
        assert_eq!(proxy_row_actions[0].group, vec!["L1", "L2", "L3"]);

        // ProxyRequest (selection-capable): sign_proxy uses explicit ProxyRequest binding (not duplicated),
        // AND decode_sel (from "proxy" shorthand + requiresSelection) appears!
        let proxy_req_actions = mgr.actions_for_target(ActionTarget::ProxyRequest);
        assert_eq!(proxy_req_actions.len(), 2);
        let sign = proxy_req_actions
            .iter()
            .find(|a| a.action_id == "sign_proxy")
            .expect("sign_proxy");
        assert_eq!(sign.title, "报文区覆盖标题");
        assert_eq!(sign.group, vec!["签名"]);
        assert_eq!(sign.placement, ActionPlacement::Top);
        assert_eq!(sign.order, 10);
        assert!(proxy_req_actions.iter().any(|a| a.action_id == "decode_sel"));

        // ProxyResponse inherits actions targeting "proxy" (both normal & selection-capable)
        let proxy_resp_actions = mgr.actions_for_target(ActionTarget::ProxyResponse);
        assert_eq!(proxy_resp_actions.len(), 2);
        assert!(proxy_resp_actions.iter().any(|a| a.action_id == "sign_proxy"));
        assert!(proxy_resp_actions.iter().any(|a| a.action_id == "decode_sel"));

        // Folder target receives string group parsed as 1-segment vec
        let folder_actions = mgr.actions_for_target(ActionTarget::Folder);
        assert_eq!(folder_actions.len(), 1);
        assert_eq!(folder_actions[0].group, vec!["目录操作"]);

        // Execute proxy.request action with selection -> replaceProxy returned
        let fx = mgr
            .run_action(
                "menu-demo",
                "sign_proxy",
                ActionContext {
                    target: ActionTarget::ProxyRequest,
                    history: None,
                    request: None,
                    response: None,
                    file: None,
                    folder: None,
                    selection: Some("token123".to_owned()),
                },
            )
            .expect("run proxy action");
        assert_eq!(fx.notify.as_deref(), Some("signed:token123"));
        assert!(fx.replace_proxy.is_some());

        // Execute folder action -> ctx.folder populated
        let folder_fx = mgr
            .run_action(
                "menu-demo",
                "sign_proxy",
                ActionContext {
                    target: ActionTarget::Folder,
                    history: None,
                    request: None,
                    response: None,
                    file: None,
                    folder: Some(ActionFolderData {
                        path: ws.path().join("sub"),
                        relative_path: "sub".to_owned(),
                        name: "sub".to_owned(),
                    }),
                    selection: None,
                },
            )
            .expect("run folder action");
        assert_eq!(folder_fx.copy.as_deref(), Some("sub:sub"));
    }

    #[test]
    fn per_plugin_data_dir_persists_json_jsonl_and_sqlite_and_isolates_workspaces() {
        let global_dir = tempfile::tempdir().expect("global");
        let ws_a = tempfile::tempdir().expect("ws_a");
        let ws_b = tempfile::tempdir().expect("ws_b");
        let data_a = ws_a.path().join(".floatsuite/data");
        let data_b = ws_b.path().join(".floatsuite/data");

        let plugin_src = r#"
export const manifest = {
  id: "persist-demo",
  name: "Persist Demo",
  version: "1.0.0",
  actions: [{ id: "op", title: "Op", targets: ["history"] }],
};

export function onEvent(eventId, payload) {
  if (eventId === "write_all") {
    floatsuite.data.writeJson("meta.json", { proj: payload.proj });
    floatsuite.data.appendJsonl("hits.jsonl", {
      host: payload.host,
      title: "Hit",
      score: 95,
    });
    const db = floatsuite.data.sqlite("findings.db");
    db.exec("CREATE TABLE IF NOT EXISTS findings (id INTEGER PRIMARY KEY AUTOINCREMENT, host TEXT, title TEXT, score INTEGER)");
    const res = db.exec(
      "INSERT INTO findings (host, title, score) VALUES (?, ?, ?)",
      [payload.host, "Hit", 95]
    );
    return { notify: `id:${res.lastInsertRowId}` };
  }
  if (eventId === "read_all") {
    const meta = floatsuite.data.readJson("meta.json") || {};
    const jsonl = floatsuite.data.readJsonl("hits.jsonl");
    const db = floatsuite.data.sqlite("findings.db");
    const rows = db.tables().includes("findings")
      ? db.query("SELECT host, title, score FROM findings")
      : [];
    return {
      copy: JSON.stringify({
        dir: floatsuite.data.dir(),
        proj: meta.proj || null,
        hasLegacy: typeof floatsuite.state !== "undefined" || typeof floatsuite.records !== "undefined" || typeof floatsuite.db !== "undefined",
        jsonlLen: jsonl.length,
        cnt: rows.length,
        firstTitle: rows.length ? rows[0].title : null,
        firstScore: rows.length ? rows[0].score : null,
      }),
    };
  }
  if (eventId === "try_write_without_ws") {
    floatsuite.data.writeText("x.txt", "should fail");
  }
}
"#;
        write_bundle(ws_a.path(), "persist-demo.plugin", plugin_src);

        // 1) Without workspace data dir attached, floatsuite.data writes fail clearly.
        let mgr1 = PluginManager::new(global_dir.path().to_path_buf());
        mgr1.reload(Some(ws_a.path()), &[]);
        let err = mgr1
            .dispatch_plugin_event(
                "persist-demo",
                "try_write_without_ws",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect_err("floatsuite.data must fail without open workspace");
        assert!(err.contains("no workspace"), "unexpected err: {err}");

        // 2) Attach workspace A, write JSON + JSONL + per-plugin SQLite `.db`.
        mgr1.set_workspace_data_dir(Some(data_a.clone()));
        let w = mgr1
            .dispatch_plugin_event(
                "persist-demo",
                "write_all",
                serde_json::json!({"proj": "alpha", "host": "target.local"}),
                PluginUiContext::default(),
            )
            .expect("write_all");
        assert_eq!(w.effects.notify.as_deref(), Some("id:1"));
        assert!(data_a.join("persist-demo/meta.json").is_file());
        assert!(data_a.join("persist-demo/hits.jsonl").is_file());
        assert!(data_a.join("persist-demo/findings.db").is_file());

        // 3) Switch to workspace B -> strictly isolated!
        mgr1.set_workspace_data_dir(Some(data_b));
        let b_read = mgr1
            .dispatch_plugin_event(
                "persist-demo",
                "read_all",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("read in ws B");
        let b_json: serde_json::Value =
            serde_json::from_str(b_read.effects.copy.as_deref().unwrap()).expect("json");
        assert_eq!(b_json["proj"], serde_json::Value::Null);
        assert_eq!(b_json["hasLegacy"], false);
        assert_eq!(b_json["jsonlLen"], 0);
        assert_eq!(b_json["cnt"], 0);

        // 4) Brand new PluginManager reopening workspace A -> full data hydrated from disk!
        drop(mgr1);
        let mgr2 = PluginManager::new(global_dir.path().to_path_buf());
        mgr2.set_workspace_data_dir(Some(data_a));
        mgr2.reload(Some(ws_a.path()), &[]);
        let a_read = mgr2
            .dispatch_plugin_event(
                "persist-demo",
                "read_all",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("read after reopen");
        let a_json: serde_json::Value =
            serde_json::from_str(a_read.effects.copy.as_deref().unwrap()).expect("json");
        assert_eq!(a_json["dir"], ".floatsuite/data/persist-demo");
        assert_eq!(a_json["proj"], "alpha");
        assert_eq!(a_json["hasLegacy"], false);
        assert_eq!(a_json["jsonlLen"], 1);
        assert_eq!(a_json["cnt"], 1);
        assert_eq!(a_json["firstTitle"], "Hit");
        assert_eq!(a_json["firstScore"], 95);
    }

    #[test]
    fn per_plugin_sqlite_and_files_isolate_different_plugins_with_free_table_names() {
        let global_dir = tempfile::tempdir().expect("global");
        let ws_dir = tempfile::tempdir().expect("ws");
        let data_dir = ws_dir.path().join(".floatsuite/data");

        write_bundle(
            ws_dir.path(),
            "owner.plugin",
            r#"
export const manifest = { id: "shiro-detect", name: "Shiro Detect", version: "1.0.0" };

export function onEvent(eventId) {
  if (eventId === "setup") {
    const db = floatsuite.data.sqlite("hosts.db");
    db.exec("CREATE TABLE hosts (host TEXT PRIMARY KEY, hits INTEGER NOT NULL DEFAULT 0)");
    db.exec("INSERT INTO hosts (host, hits) VALUES (?, ?)", ["app.example.test", 7]);
    floatsuite.data.writeText("secret.txt", "owner-only");
    return { copy: JSON.stringify({ tables: db.tables(), path: db.path }) };
  }
  if (eventId === "try_attach") {
    floatsuite.data.sqlite("hosts.db").exec("ATTACH DATABASE '/tmp/escape.db' AS ext");
    return {};
  }
}
"#,
        );

        write_bundle(
            ws_dir.path(),
            "other.plugin",
            r#"
export const manifest = { id: "other-plugin", name: "Other", version: "1.0.0" };

export function onEvent(eventId) {
  if (eventId === "check_isolation") {
    // Same filename & table name do NOT collide because each plugin has its own data/<id>/ dir!
    const db = floatsuite.data.sqlite("hosts.db");
    db.exec("CREATE TABLE hosts (host TEXT PRIMARY KEY, hits INTEGER NOT NULL DEFAULT 0)");
    db.exec("INSERT INTO hosts (host, hits) VALUES (?, ?)", ["other.test", 1]);
    return {
      copy: JSON.stringify({
        ownRows: db.query("SELECT * FROM hosts"),
        ownerSecret: floatsuite.data.readText("secret.txt"),
      })
    };
  }
  if (eventId === "try_escape") {
    return { copy: floatsuite.data.readText("../shiro-detect/secret.txt") || "" };
  }
}
"#,
        );

        let mgr = PluginManager::new(global_dir.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(data_dir.clone()));
        let report = mgr.reload(Some(ws_dir.path()), &[]);
        assert_eq!(report.errors, 0);

        let setup = mgr
            .dispatch_plugin_event(
                "shiro-detect",
                "setup",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("setup");
        let setup_json: serde_json::Value =
            serde_json::from_str(setup.effects.copy.as_deref().unwrap()).expect("json");
        assert_eq!(setup_json["tables"], serde_json::json!(["hosts"]));
        assert_eq!(setup_json["path"], ".floatsuite/data/shiro-detect/hosts.db");

        assert!(
            mgr.dispatch_plugin_event(
                "shiro-detect",
                "try_attach",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .is_err(),
            "ATTACH DATABASE must be blocked"
        );

        let iso = mgr
            .dispatch_plugin_event(
                "other-plugin",
                "check_isolation",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("check_isolation");
        let iso_json: serde_json::Value =
            serde_json::from_str(iso.effects.copy.as_deref().unwrap()).expect("json");
        assert_eq!(iso_json["ownRows"].as_array().unwrap().len(), 1);
        assert_eq!(iso_json["ownRows"][0]["host"], "other.test");
        assert_eq!(iso_json["ownerSecret"], serde_json::Value::Null);

        assert!(
            mgr.dispatch_plugin_event(
                "other-plugin",
                "try_escape",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .is_err(),
            "path traversal into sibling plugin data dir must be rejected"
        );
    }

    #[test]
    fn plugin_bundle_dir_loads_resources_via_fs_bundle_and_enforces_sandbox() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        // Legacy single-file plugin with same ID should be overridden by .plugin/ directory bundle.
        fs::write(
            ws.path().join("dict-scan.plugin"),
            r#"export const manifest = { id: "dict-scan", name: "Old Single", version: "0.1.0", scopes: [] };"#,
        )
        .expect("single file");

        let bundle = ws.path().join("dict-scan-dir.plugin");
        fs::create_dir_all(bundle.join("dicts")).expect("dicts dir");
        fs::write(bundle.join("dicts/keys.txt"), "k1\nk2\nk3\n").expect("keys.txt");
        fs::write(bundle.join("meta.json"), r#"{"tag":"shiro"}"#).expect("meta.json");
        fs::write(
            bundle.join("index.js"),
            r#"
const KEYS = fs.bundle.readText("dicts/keys.txt").trim().split("\n");
const META = fs.bundle.readJson("meta.json");
export const manifest = {
  id: "dict-scan",
  name: "Dict Scan Bundle",
  version: "2.0.0",
  scopes: ["*"]
};
export function render() {
  const files = fs.bundle.list();
  return {
    title: META.tag + ":" + KEYS.length,
    subtitle: files.join(","),
    body: [{ type: "text", text: "ok" }]
  };
}
export function onEvent(id) {
  if (id === "write-ok") {
    fs.bundle.writeText("notes.txt", "saved-note");
    return { notify: fs.bundle.readText("notes.txt") };
  }
  if (id === "escape") {
    return { notify: fs.bundle.readText("../dict-scan.plugin") };
  }
  if (id === "overwrite-entry") {
    fs.bundle.writeText("index.js", "pwned");
    return { notify: "bad" };
  }
}
"#,
        )
        .expect("write bundle index.js");

        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.errors, 0);
        let list = mgr.list_plugins();
        let info = list
            .iter()
            .find(|p| p.manifest.id == "dict-scan")
            .expect("dict-scan loaded");
        assert_eq!(info.manifest.version, "2.0.0");
        assert_eq!(info.bundle_dir.as_deref(), Some(bundle.as_path()));
        assert_eq!(info.path, bundle.join("index.js"));

        let page = mgr
            .render_plugin("dict-scan", PluginUiContext::default())
            .expect("render")
            .expect("page");
        assert_eq!(page.title.as_deref(), Some("shiro:3"));
        assert!(page.subtitle.as_deref().unwrap_or("").contains("dicts/"));

        // Safe write inside bundle persists to disk
        let ev = mgr
            .dispatch_plugin_event(
                "dict-scan",
                "write-ok",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("write-ok");
        assert_eq!(ev.effects.notify.as_deref(), Some("saved-note"));
        assert_eq!(
            fs::read_to_string(bundle.join("notes.txt")).unwrap(),
            "saved-note"
        );

        // Path traversal and overwriting index.js are both blocked!
        assert!(
            mgr.dispatch_plugin_event(
                "dict-scan",
                "escape",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .is_err()
        );
        assert!(
            mgr.dispatch_plugin_event(
                "dict-scan",
                "overwrite-entry",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .is_err()
        );

        // Modifying a bundled resource file changes the manager's fingerprint!
        fs::write(bundle.join("dicts/keys.txt"), "k1\nk2\nk3\nk4\n").expect("update keys");
        assert!(mgr.check_mtime_changed(Some(ws.path())));
    }

    #[test]
    fn task_spawn_runs_in_background_updates_progress_dedupes_and_cancels_on_reload() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        let bundle = ws.path().join("bg-probe.plugin");
        fs::create_dir_all(&bundle).expect("mkdir");
        fs::write(
            bundle.join("index.js"),
            r#"
export const manifest = {
  id: "bg-probe",
  name: "BG Probe",
  version: "1.0.0",
  scopes: ["*"]
};
export function onRequest(req) {
  const t1 = fs.task.spawn("fast-scan", { host: req.host }, { dedupeKey: req.host });
  const t2 = fs.task.spawn("fast-scan", { host: req.host }, { dedupeKey: req.host });
  floatsuite.data.writeJson("deduped.json", { deduped: t1.id === t2.id });
}
export function onEvent(id) {
  if (id === "start-slow") {
    const t = fs.task.spawn("slow-scan", {}, { title: "Slow" });
    return { notify: t.id };
  }
}
export function onTask(name, payload, task) {
  if (name === "fast-scan") {
    task.progress(1, 2, "step1");
    floatsuite.data.writeJson("host.json", { host: payload.host });
    task.progress(2, 2, "done");
    return { ok: true, host: payload.host };
  }
  if (name === "slow-scan") {
    for (let i = 0; i < 40; i++) {
      if (task.isCancelled()) return { stopped: true };
      fs.sleep(50);
    }
    return { finished: true };
  }
}
export function render(ctx) {
  const h = floatsuite.data.readJson("host.json") || {};
  return {
    title: "BG Probe",
    subtitle: "tasks=" + ctx.tasks.length + " host=" + (h.host || ""),
    body: [{ type: "text", text: "ok" }]
  };
}
"#,
        )
        .expect("write plugin");

        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.loaded, 1);

        // 1) Passive onRequest spawns deduplicated background task and returns quickly.
        let req_meta = RequestHookMeta {
            scheme: "http".to_owned(),
            host: "target.local".to_owned(),
            port: 80,
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: String::new(),
            content_type: None,
            body_len: 0,
        };
        let _ = mgr.run_request_hooks(RequestHookInput {
            meta: req_meta,
            headers: vec![("Host".to_owned(), "target.local".to_owned())],
            body: Arc::from(&[][..]),
        });
        let deduped_raw = mgr
            .state_store
            .data_read_text("bg-probe", "deduped.json")
            .unwrap()
            .expect("deduped.json");
        assert!(deduped_raw.contains("true"));

        // Wait for background task to finish.
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let tasks = mgr.tasks_for_plugin("bg-probe");
            if tasks
                .iter()
                .any(|t| t.name == "fast-scan" && t.status == crate::types::PluginTaskStatus::Done)
            {
                break;
            }
            assert!(Instant::now() < deadline, "fast-scan did not complete in time: {tasks:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let page = mgr
            .render_plugin("bg-probe", PluginUiContext::default())
            .expect("render")
            .expect("page");
        assert_eq!(page.subtitle.as_deref(), Some("tasks=1 host=target.local"));

        // 2) Start a slow task, then disable plugin -> task is cancelled promptly; manual onEvent
        //    on disabled plugin can still spawn a task for UI debugging.
        let ev = mgr
            .dispatch_plugin_event(
                "bg-probe",
                "start-slow",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("start slow");
        let slow_id = ev.effects.notify.expect("slow task id");
        std::thread::sleep(std::time::Duration::from_millis(40));
        mgr.set_disabled(&["bg-probe".to_owned()]);

        let deadline2 = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let tasks = mgr.tasks_for_plugin("bg-probe");
            if tasks.iter().any(|t| {
                t.id == slow_id && t.status == crate::types::PluginTaskStatus::Cancelled
            }) {
                break;
            }
            assert!(Instant::now() < deadline2, "slow task was not cancelled on disable: {tasks:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // Disabled plugin still allows manual onEvent task spawn.
        let manual_ev = mgr
            .dispatch_plugin_event(
                "bg-probe",
                "start-slow",
                serde_json::Value::Null,
                PluginUiContext::default(),
            )
            .expect("manual spawn while disabled");
        assert!(manual_ev.effects.notify.is_some());
        // Reload cancels all active tasks.
        let _ = mgr.reload(Some(ws.path()), &[]);
    }

    #[test]
    fn chained_hooks_update_content_type_preserve_auto_cl_false_and_strip_content_encoding() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        let p1 = ws.path().join("p1.plugin");
        fs::create_dir_all(&p1).expect("mkdir p1");
        fs::write(
            p1.join("index.js"),
            r#"
export const manifest = {
  id: "p1",
  name: "P1",
  priority: 10,
  scopes: ["*"]
};
export function onRequest(req) {
  return {
    headers: { "Content-Type": "application/json" },
    autoContentLength: false
  };
}
export function onResponse(req, res) {
  res.body = "plain-rewritten";
  return res;
}
"#,
        )
        .expect("write p1");

        let p2 = ws.path().join("p2.plugin");
        fs::create_dir_all(&p2).expect("mkdir p2");
        fs::write(
            p2.join("index.js"),
            r#"
export const manifest = {
  id: "p2",
  name: "P2",
  priority: 20,
  scopes: ["*"],
  contentTypes: ["application/json"]
};
export function onRequest(req) {
  return { headers: { "X-Matched-Updated-CT": "yes" } };
}
export function onResponse(req, res) {
  return { note: "seen:" + res.body };
}
"#,
        )
        .expect("write p2");

        let mgr = PluginManager::new(global.path().to_path_buf());
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.loaded, 2);

        // 1) Request hook chain: p1 changes Content-Type to application/json and sets autoContentLength=false;
        //    p2 (filtered to application/json) must match and final auto_content_length must stay false.
        let req_patch = mgr.run_request_hooks(RequestHookInput {
            meta: RequestHookMeta {
                scheme: "https".to_owned(),
                host: "api.local".to_owned(),
                port: 443,
                method: "POST".to_owned(),
                path: "/test".to_owned(),
                query: String::new(),
                content_type: Some("text/plain".to_owned()),
                body_len: 2,
            },
            headers: vec![
                ("Host".to_owned(), "api.local".to_owned()),
                ("Content-Type".to_owned(), "text/plain".to_owned()),
            ],
            body: Arc::from(b"hi".as_slice()),
        });
        match req_patch {
            RequestPatch::Modify(m) => {
                assert!(!m.auto_content_length, "autoContentLength=false must be preserved across chain");
                let Some(HeaderEdit::FullReplace(hdrs)) = m.headers else {
                    panic!("expected FullReplace headers");
                };
                assert!(
                    hdrs.iter()
                        .any(|(k, v)| k == "X-Matched-Updated-CT" && v == "yes"),
                    "p2 should have matched updated Content-Type: {hdrs:?}"
                );
            }
            other => panic!("expected Modify, got {other:?}"),
        }

        // 2) Response hook chain: gzipped body rewritten by p1 via snapshot mutation must strip
        //    Content-Encoding header so client & downstream plugins see plaintext.
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"{\"orig\":1}").unwrap();
        let compressed = gz.finish().unwrap();

        let resp_patch = mgr.run_response_hooks(ResponseHookInput {
            req_meta: RequestHookMeta {
                scheme: "https".to_owned(),
                host: "api.local".to_owned(),
                port: 443,
                method: "GET".to_owned(),
                path: "/data".to_owned(),
                query: String::new(),
                content_type: None,
                body_len: 0,
            },
            req_headers: vec![("Host".to_owned(), "api.local".to_owned())],
            req_body: Arc::from(&[][..]),
            status: 200,
            reason: "OK".to_owned(),
            resp_headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Content-Encoding".to_owned(), "gzip".to_owned()),
            ],
            resp_body: Arc::from(compressed.as_slice()),
            content_encoding: Some("gzip".to_owned()),
        });
        assert_eq!(resp_patch.body.as_deref(), Some(b"plain-rewritten".as_slice()));
        assert_eq!(resp_patch.note.as_deref(), Some("seen:plain-rewritten"));
        let Some(HeaderEdit::FullReplace(resp_hdrs)) = resp_patch.headers else {
            panic!("expected FullReplace resp headers");
        };
        assert!(
            !resp_hdrs
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-encoding")),
            "Content-Encoding must be stripped after body replacement: {resp_hdrs:?}"
        );
    }

    #[test]
    fn workspace_switch_and_reload_clear_tasks_logs_badges_and_notices() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        let bundle = ws.path().join("clean-me.plugin");
        fs::create_dir_all(&bundle).expect("mkdir");
        fs::write(
            bundle.join("index.js"),
            r#"
export const manifest = { id: "clean-me", name: "CleanMe", scopes: ["*"] };
export function onEvent() {
  fs.log.info("ws-a-secret-log");
  fs.task.spawn("t", {});
  return { notify: "ok" };
}
export function onTask() {
  return { secret: "ws-a-task-result" };
}
"#,
        )
        .expect("write");

        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_ref = Arc::clone(&events);
        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_host_event_sink(Some(Arc::new(move |ev| {
            ev_ref.lock().expect("lock").push(ev);
        })));
        assert_eq!(mgr.reload(Some(ws.path()), &[]).loaded, 1);

        mgr.dispatch_plugin_event("clean-me", "go", serde_json::Value::Null, PluginUiContext::default())
            .expect("dispatch");
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !mgr
            .tasks_for_plugin("clean-me")
            .iter()
            .any(|t| t.status == crate::types::PluginTaskStatus::Done)
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(!mgr.logs_for_plugin("clean-me").is_empty());

        // Disabling emits SetBadge(None).
        events.lock().expect("lock").clear();
        mgr.set_disabled(&["clean-me".to_owned()]);
        assert!(events.lock().expect("lock").iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: None } if plugin_id == "clean-me"
        )));

        // Workspace switch (`clear_all_plugin_states`) clears finished tasks, logs, badges, notices.
        events.lock().expect("lock").clear();
        mgr.clear_all_plugin_states();
        assert!(mgr.tasks_for_plugin("clean-me").is_empty());
        assert!(mgr.logs_for_plugin("clean-me").is_empty());
        let emitted = events.lock().expect("lock");
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: None } if plugin_id == "clean-me"
        )));
        assert!(emitted.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeClear { plugin_id } if plugin_id == "clean-me"
        )));
        drop(emitted);

        // Removing plugin on reload clears tasks/logs and emits SetBadge(None) + NoticeClear.
        fs::remove_dir_all(&bundle).expect("remove plugin");
        events.lock().expect("lock").clear();
        mgr.reload(Some(ws.path()), &[]);
        let emitted2 = events.lock().expect("lock");
        assert!(emitted2.iter().any(|e| matches!(
            e,
            PluginHostEvent::SetBadge { plugin_id, badge: None } if plugin_id == "clean-me"
        )));
        assert!(emitted2.iter().any(|e| matches!(
            e,
            PluginHostEvent::NoticeClear { plugin_id } if plugin_id == "clean-me"
        )));
    }

    #[test]
    fn workspace_plugin_overrides_global_symlink_on_id_collision_regardless_of_name() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        // Global bundle sorts alphabetically AFTER workspace bundle ("zzz" > "aaa"),
        // yet workspace bundle MUST win when both share manifest.id == "dup-id".
        write_bundle(
            global.path(),
            "zzz-global.plugin",
            r#"
export const manifest = { id: "dup-id", name: "Global Version", scopes: ["*"] };
export function onRequest(req) { return { headers: { "X-Origin": "global" } }; }
"#,
        );
        write_bundle(
            ws.path(),
            "aaa-local.plugin",
            r#"
export const manifest = { id: "dup-id", name: "Workspace Version", scopes: ["*"] };
export function onRequest(req) { return { headers: { "X-Origin": "workspace" } }; }
"#,
        );

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            global.path().join("zzz-global.plugin"),
            ws.path().join("zzz-global.plugin"),
        )
        .expect("symlink");

        let mgr = PluginManager::new(global.path().to_path_buf());
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.errors, 0);

        let list = mgr.list_plugins();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].manifest.name, "Workspace Version");
        assert_eq!(list[0].origin, PluginOrigin::Workspace);

        // Header-only edit must return `body: None` (no multi-MB body clone).
        let patch = mgr.run_request_hooks(RequestHookInput {
            meta: RequestHookMeta {
                scheme: "https".to_owned(),
                host: "api.local".to_owned(),
                port: 443,
                method: "POST".to_owned(),
                path: "/upload".to_owned(),
                query: String::new(),
                content_type: Some("application/octet-stream".to_owned()),
                body_len: 10,
            },
            headers: vec![("Host".to_owned(), "api.local".to_owned())],
            body: Arc::from(b"0123456789".as_slice()),
        });
        match patch {
            RequestPatch::Modify(m) => {
                assert!(
                    m.body.is_none(),
                    "header-only request hook edit must not clone unchanged body"
                );
                let Some(HeaderEdit::FullReplace(hdrs)) = m.headers else {
                    panic!("expected headers");
                };
                assert!(hdrs.iter().any(|(k, v)| k == "X-Origin" && v == "workspace"));
            }
            other => panic!("expected Modify, got {other:?}"),
        }
    }

    #[test]
    fn search_plugins_logs_errors_and_respects_cancel() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        write_bundle(
            ws.path(),
            "search-ok.plugin",
            r#"
export const manifest = { id: "search-ok", name: "SearchOK", scopes: [] };
export function onSearch(q) {
  return [{ title: "Hit-" + q, snippet: "matched " + q }];
}
"#,
        );
        write_bundle(
            ws.path(),
            "search-err.plugin",
            r#"
export const manifest = { id: "search-err", name: "SearchErr", scopes: [] };
export function onSearch(q) {
  throw new Error("boom-search");
}
"#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());
        assert_eq!(mgr.reload(Some(ws.path()), &[]).loaded, 2);

        let q = floatsuite_core::search::SearchQuery {
            pattern: "needle".to_owned(),
            case_sensitive: false,
            whole_word: false,
            is_regex: false,
            ..Default::default()
        };
        let matcher = floatsuite_core::search::CompiledMatcher::compile(&q).expect("matcher");
        let cancel = AtomicBool::new(false);
        let hits = mgr.search_plugins(&q, &matcher, 20, &cancel);
        assert!(
            hits.iter().any(|h| h.plugin_id == "search-ok" && h.title == "Hit-needle"),
            "expected hit from search-ok, got: {hits:?}"
        );
        let err_logs = mgr.logs_for_plugin("search-err");
        assert!(
            err_logs.iter().any(|l| l.message.contains("boom-search")),
            "expected onSearch error to be logged, got: {err_logs:?}"
        );

        // Pre-set cancel skips search cleanly.
        let cancelled = AtomicBool::new(true);
        assert!(mgr.search_plugins(&q, &matcher, 20, &cancelled).is_empty());
    }

    #[test]
    fn ignore_self_proxy_observe_only_and_request_origin() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        write_bundle(
            ws.path(),
            "obs-default.plugin",
            r#"
export const manifest = {
  id: "obs-default",
  name: "Observe Default",
  scopes: ["*"],
  observeOnly: true,
  actions: [{ id: "check_origin", title: "Origin", targets: ["proxy", "repeater", "history"] }]
};
export function onRequest(req) {
  const st = floatsuite.data.readJson("obs.json") || { hits: 0 };
  st.last_req_origin = req.origin;
  st.hits += 1;
  floatsuite.data.writeJson("obs.json", st);
  // Attempt to drop or mutate wire — must be ignored because observeOnly is true!
  return { drop: true, headers: { "X-Should-Not-Apply": "1" }, body: "mutated" };
}
export function onResponse(req, res) {
  const st = floatsuite.data.readJson("obs.json") || { hits: 0 };
  st.resp_hits = (st.resp_hits || 0) + 1;
  floatsuite.data.writeJson("obs.json", st);
  // Wire mutations must be ignored, while tags & note metadata are still preserved!
  return { status: 418, body: "hacked", tags: ["observed"], note: "passive-note" };
}
export function onAction(actionId, ctx) {
  return { notify: "origin=" + ctx.request.origin };
}
"#,
        );

        write_bundle(
            ws.path(),
            "allow-self.plugin",
            r#"
export const manifest = {
  id: "allow-self",
  name: "Allow Self Proxy",
  scopes: ["*"],
  ignoreSelfProxy: false
};
export function onRequest(req) {
  const st = floatsuite.data.readJson("self.json") || { hits: 0 };
  st.hits += 1;
  floatsuite.data.writeJson("self.json", st);
  return { headers: { "X-Self-Seen": "1" } };
}
"#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());
        mgr.set_workspace_data_dir(Some(ws.path().join(".floatsuite/data")));
        mgr.set_proxy_addr(Some("0.0.0.0:8080".to_owned()));
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.loaded, 2);
        assert_eq!(rep.errors, 0);

        // 1) Traffic targeting FloatSuite's own local proxy listen address (127.0.0.1:8080 or localhost:8080)
        //    is skipped by `obs-default` (ignoreSelfProxy defaults to true), but seen by `allow-self` (false).
        let self_meta = RequestHookMeta {
            scheme: "http".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 8080,
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: String::new(),
            content_type: None,
            body_len: 0,
        };
        let self_patch = mgr.run_request_hooks(RequestHookInput {
            meta: self_meta,
            headers: vec![],
            body: Arc::from(b"".as_slice()),
        });
        assert!(matches!(self_patch, RequestPatch::Modify(_)));
        assert_eq!(
            mgr.state_store.data_read_text("obs-default", "obs.json").unwrap(),
            None
        );
        let self_json: serde_json::Value = serde_json::from_str(
            &mgr.state_store
                .data_read_text("allow-self", "self.json")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(self_json["hits"], 1);

        // 2) Normal traffic hits `obs-default` with req.origin == "proxy", but observeOnly blocks drop & wire mutation!
        let normal_meta = RequestHookMeta {
            scheme: "https".to_owned(),
            host: "target.test".to_owned(),
            port: 443,
            method: "POST".to_owned(),
            path: "/api".to_owned(),
            query: String::new(),
            content_type: Some("application/json".to_owned()),
            body_len: 4,
        };
        let req_patch = mgr.run_request_hooks(RequestHookInput {
            meta: normal_meta.clone(),
            headers: vec![],
            body: Arc::from(b"orig".as_slice()),
        });
        // obs-default returned drop+modify (ignored due to observeOnly); allow-self only added X-Self-Seen
        match req_patch {
            RequestPatch::Modify(m) => {
                assert!(m.body.is_none(), "observeOnly must not copy/modify body");
                if let Some(HeaderEdit::FullReplace(hdrs)) = m.headers {
                    assert!(hdrs.iter().any(|(k, _)| k == "X-Self-Seen"));
                    assert!(!hdrs.iter().any(|(k, _)| k == "X-Should-Not-Apply"));
                }
            }
            other => panic!("expected Modify from allow-self only, got {other:?}"),
        }
        let obs_json: serde_json::Value = serde_json::from_str(
            &mgr.state_store
                .data_read_text("obs-default", "obs.json")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(obs_json["last_req_origin"], "proxy");
        assert_eq!(obs_json["hits"], 1);

        let resp_patch = mgr.run_response_hooks(ResponseHookInput {
            req_meta: normal_meta,
            req_headers: vec![],
            req_body: Arc::from(b"".as_slice()),
            status: 200,
            reason: "OK".to_owned(),
            resp_headers: vec![],
            resp_body: Arc::from(b"real-body".as_slice()),
            content_encoding: None,
        });
        assert!(!resp_patch.modifies_wire(), "observeOnly must not mutate response wire");
        assert_eq!(resp_patch.tags, vec!["observed".to_owned()]);
        assert_eq!(resp_patch.note.as_deref(), Some("passive-note"));

        // 3) onAction exposes req.origin as "repeater" / "history" / "proxy".
        for (target, expected) in [
            (ActionTarget::Repeater, "origin=repeater"),
            (ActionTarget::History, "origin=history"),
            (ActionTarget::Proxy, "origin=proxy"),
        ] {
            let eff = mgr
                .run_action(
                    "obs-default",
                    "check_origin",
                    ActionContext {
                        target,
                        history: None,
                        request: Some(crate::types::ActionRequestData {
                            scheme: "https".to_owned(),
                            host: "target.test".to_owned(),
                            port: 443,
                            method: "GET".to_owned(),
                            path: "/".to_owned(),
                            query: String::new(),
                            headers: vec![],
                            body: Arc::from(b"".as_slice()),
                        }),
                        response: None,
                        file: None,
                        folder: None,
                        selection: None,
                    },
                )
                .expect("run_action");
            assert_eq!(eff.notify.as_deref(), Some(expected));
        }
    }

    #[test]
    fn plugin_bundle_supports_package_json_entry_submodules_node_modules_web_globals_and_hot_reload() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        let bundle = ws.path().join("modular.plugin");
        fs::create_dir_all(bundle.join("src")).expect("mkdir src");
        fs::create_dir_all(bundle.join("lib")).expect("mkdir lib");
        fs::create_dir_all(bundle.join("node_modules/pure-esm/dist")).expect("mkdir pure-esm");
        fs::create_dir_all(bundle.join("node_modules/pure-cjs")).expect("mkdir pure-cjs");

        fs::write(
            bundle.join("package.json"),
            r#"{ "name": "modular-demo", "type": "module", "main": "./src/entry.js" }"#,
        )
        .expect("package.json");
        fs::write(
            bundle.join("rules.json"),
            r#"{ "prefix": "MOD", "limit": 7 }"#,
        )
        .expect("rules.json");
        fs::write(
            bundle.join("lib/helper.js"),
            r#"export function tag(s) { return "v1:" + s; }"#,
        )
        .expect("helper.js");
        fs::write(
            bundle.join("node_modules/pure-esm/package.json"),
            r#"{ "name": "pure-esm", "type": "module", "exports": { ".": { "import": "./dist/index.mjs" } } }"#,
        )
        .expect("pure-esm pkg");
        fs::write(
            bundle.join("node_modules/pure-esm/dist/index.mjs"),
            r#"export const wrap = (v) => "[" + v + "]";"#,
        )
        .expect("pure-esm index");
        fs::write(
            bundle.join("node_modules/pure-cjs/package.json"),
            r#"{ "name": "pure-cjs", "main": "index.js" }"#,
        )
        .expect("pure-cjs pkg");
        fs::write(
            bundle.join("node_modules/pure-cjs/index.js"),
            r#"exports.twice = function(n) { return n * 2; };"#,
        )
        .expect("pure-cjs index");

        fs::write(
            bundle.join("src/entry.js"),
            r#"
import { tag } from "../lib/helper";
import rules from "../rules.json";
import { wrap } from "pure-esm";
import { twice } from "pure-cjs";

export const manifest = {
  id: "modular-demo",
  name: "Modular Demo",
  version: "1.0.0",
  scopes: []
};

export function render() {
  const enc = new TextEncoder().encode("ok");
  const dec = new TextDecoder().decode(enc);
  const u = new URL("/api?a=1", "https://example.test");
  const rnd = crypto.getRandomValues(new Uint8Array(4));
  const b64 = atob(btoa("hi"));
  const summary = [
    wrap(tag(rules.prefix)),
    String(twice(rules.limit)),
    dec,
    u.searchParams.get("a"),
    b64,
    String(rnd.length),
  ].join("|");
  return {
    title: summary,
    body: [{ type: "text", text: summary }]
  };
}
"#,
        )
        .expect("entry.js");

        let mgr = PluginManager::new(global.path().to_path_buf());
        let report = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report.errors, 0, "modular plugin should load cleanly");
        assert_eq!(report.loaded, 1);

        let page1 = mgr
            .render_plugin("modular-demo", PluginUiContext::default())
            .expect("render 1")
            .expect("page 1");
        assert_eq!(page1.title.as_deref(), Some("[v1:MOD]|14|ok|1|hi|4"));

        // Edit submodule `lib/helper.js` -> fingerprint detects change and reload updates immediately!
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            bundle.join("lib/helper.js"),
            r#"export function tag(s) { return "v2:" + s; }"#,
        )
        .expect("update helper.js");
        assert!(
            mgr.check_mtime_changed(Some(ws.path())),
            "submodule edit must change bundle fingerprint"
        );
        let report2 = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(report2.errors, 0);
        let page2 = mgr
            .render_plugin("modular-demo", PluginUiContext::default())
            .expect("render 2")
            .expect("page 2");
        assert_eq!(page2.title.as_deref(), Some("[v2:MOD]|14|ok|1|hi|4"));
    }

    #[test]
    fn package_json_floatsuite_manifest_works_without_js_manifest_and_powers_global_catalog() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");

        // 1) Pure VS Code-style plugin in global catalog: ALL manifest fields in package.json,
        //    NO `export const manifest` in index.js!
        let g_bundle = global.path().join("pkg-only.plugin");
        fs::create_dir_all(&g_bundle).expect("mkdir g_bundle");
        fs::write(
            g_bundle.join("package.json"),
            r#"{
  "name": "@sec/framework-fp",
  "version": "4.0.0",
  "private": true,
  "type": "module",
  "main": "./index.js",
  "description": "规则表驱动的框架主动识别",
  "floatsuite": {
    "displayName": "框架主动识别",
    "priority": 50,
    "scopes": ["*"],
    "methods": ["GET", "POST"],
    "observeOnly": true,
    "ignoreSelfProxy": true,
    "maxBodyBytes": 4096,
    "actions": [
      {
        "id": "fp-probe",
        "title": "框架主动识别",
        "group": "框架识别",
        "order": 10,
        "targets": ["history.request", "proxy.request", "repeater"]
      }
    ]
  }
}"#,
        )
        .expect("write package.json");
        fs::write(
            g_bundle.join("index.js"),
            r#"
export function onAction(actionId, ctx) {
  return { notify: actionId + ":" + (ctx.request?.host || "none") };
}
export function render() {
  return { title: "来自 package.json", body: [{ type: "text", text: "ok" }] };
}
"#,
        )
        .expect("write index.js");

        // Also copy into workspace plugins dir to verify live loading & hook/action dispatch
        let w_bundle = ws.path().join("pkg-only.plugin");
        fs::create_dir_all(&w_bundle).expect("mkdir w_bundle");
        fs::copy(g_bundle.join("package.json"), w_bundle.join("package.json")).expect("copy pkg");
        fs::copy(g_bundle.join("index.js"), w_bundle.join("index.js")).expect("copy js");

        let mgr = PluginManager::new(global.path().to_path_buf());

        // Zero-execution global catalog reads displayName & description directly from package.json!
        let catalog = mgr.list_global_catalog(None);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].display_name, "框架主动识别");
        assert_eq!(catalog[0].description, "规则表驱动的框架主动识别");

        // Reload parses full PluginManifest directly from package.json without JS `export const manifest`
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.errors, 0);
        assert_eq!(rep.loaded, 1);
        let list = mgr.list_plugins();
        let m = &list[0].manifest;
        assert_eq!(m.id, "framework-fp");
        assert_eq!(m.name, "框架主动识别");
        assert_eq!(m.version, "4.0.0");
        assert_eq!(m.description, "规则表驱动的框架主动识别");
        assert_eq!(m.priority, 50);
        assert_eq!(m.scopes, vec!["*".to_owned()]);
        assert_eq!(m.methods, vec!["GET".to_owned(), "POST".to_owned()]);
        assert!(m.observe_only);
        assert!(m.ignore_self_proxy);
        assert_eq!(m.max_body_bytes, 4096);
        assert_eq!(m.actions.len(), 1);
        assert_eq!(m.actions[0].id, "fp-probe");
        assert_eq!(m.actions[0].group, vec!["框架识别".to_owned()]);
        assert_eq!(m.actions[0].targets.len(), 3);

        // Action & render execute cleanly
        let eff = mgr
            .run_action(
                "framework-fp",
                "fp-probe",
                ActionContext {
                    target: ActionTarget::Repeater,
                    history: None,
                    request: Some(ActionRequestData {
                        scheme: "https".to_owned(),
                        host: "shiro.test".to_owned(),
                        port: 443,
                        method: "GET".to_owned(),
                        path: "/".to_owned(),
                        query: String::new(),
                        headers: vec![],
                        body: Arc::from(b"".as_slice()),
                    }),
                    response: None,
                    file: None,
                    folder: None,
                    selection: None,
                },
            )
            .expect("run_action");
        assert_eq!(eff.notify.as_deref(), Some("fp-probe:shiro.test"));
    }

    #[test]
    fn render_and_event_cap_logs_to_newest_50_and_push_log_reuses_existing_key() {
        let global = tempfile::tempdir().expect("global");
        let ws = tempfile::tempdir().expect("ws");
        write_bundle(
            ws.path(),
            "logcap.plugin",
            r#"
            export const manifest = { id: "logcap", name: "LogCap", scopes: ["*"] };
            export function render(ctx) {
                const first = ctx.logs.length > 0 ? ctx.logs[0].message : "";
                const last = ctx.logs.length > 0 ? ctx.logs[ctx.logs.length - 1].message : "";
                return {
                    title: "LogCap",
                    body: [{ type: "text", text: `count=${ctx.logs.length};first=${first};last=${last}` }],
                };
            }
            export function onEvent(id, payload, ctx) {
                return { notify: `ev:${id}:${ctx.logs.length}:${ctx.logs[0]?.message ?? ""}` };
            }
            "#,
        );

        let mgr = PluginManager::new(global.path().to_path_buf());
        let rep = mgr.reload(Some(ws.path()), &[]);
        assert_eq!(rep.errors, 0);
        assert_eq!(rep.loaded, 1);

        for i in 1..=80 {
            push_log(
                &mgr.logs,
                &mgr.logs_rev,
                &mgr.log_seq,
                "logcap",
                PluginLogLevel::Info,
                format!("msg-{i:02}"),
            );
        }
        assert_eq!(mgr.logs_for_plugin("logcap").len(), 80);
        assert_eq!(mgr.recent_logs_for_plugin("logcap", UI_CONTEXT_MAX_LOGS).len(), 50);

        let page = mgr
            .render_plugin("logcap", PluginUiContext::default())
            .expect("render")
            .expect("some page");
        let serialized = serde_json::to_string(&page).expect("json");
        assert!(
            serialized.contains("count=50;first=msg-80;last=msg-31"),
            "expected newest 50 logs in reverse chronological order, got: {serialized}"
        );

        let ev = mgr
            .dispatch_plugin_event("logcap", "ping", serde_json::Value::Null, PluginUiContext::default())
            .expect("dispatch event");
        assert_eq!(ev.effects.notify.as_deref(), Some("ev:ping:50:msg-80"));
    }
}
