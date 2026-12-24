//! Non-blocking bridge owning the Tokio runtime, proxy handle, CA authority,
//! `HistoryStore`, and background dispatchers for History, Repeater, and Terminal.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cpui::Waker;
use crossbeam_channel::{Receiver, Sender, unbounded};
use floatsuite_core::ca::{CA_CERT_FILENAME, CaAuthority};
use floatsuite_core::http_wire::TargetEndpoint;
use floatsuite_core::repeater::{RepeaterOutcome, SendOptions, send_raw_request};
use floatsuite_core::storage::{HistoryDetail, HistoryFilter, HistoryStore, HistorySummary};
use floatsuite_core::workspace::Workspace;
use floatsuite_plugin::{
    ActionContext, ActionEffects, ActionFileData, ActionTarget, HARD_MAX_BODY_BYTES, HeaderEdit,
    PluginInfo, PluginLogEntry, PluginManager, ReloadReport, RequestHookInput, RequestHookMeta,
    RequestPatch, ResponseHookInput, ResponseHookMeta,
};
use floatsuite_proxy::{
    InterceptController, InterceptDecision, ProxyConfig, ProxyEvent, ProxyHandle, ProxyPluginHook,
    ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta, ProxyRequestMutation,
    ProxyResponseDecision, ProxyResponseHookInput, ProxyResponseMeta, start_proxy,
};
use floatsuite_terminal::{TerminalConfig, TerminalSession};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;

/// Events delivered asynchronously from background tasks to [`crate::FloatSuiteApp`].
#[derive(Debug)]
pub enum BackendEvent {
    Proxy(ProxyEvent),
    HistorySummaries {
        request_id: u64,
        rows: Vec<HistorySummary>,
    },
    HistoryCount(usize),
    HistoryDetailLoaded {
        id: i64,
        detail: Option<HistoryDetail>,
    },
    HistoryCleared,
    HistoryError(String),
    RepeaterFinished {
        tab_id: u64,
        send_id: u64,
        result: Result<RepeaterOutcome, String>,
    },
    PluginsReloaded {
        reload_id: u64,
        plugins: Vec<PluginInfo>,
        report: ReloadReport,
    },
    /// One or more workspace files were added, modified, or removed on disk (background watcher).
    WorkspaceFilesChanged {
        paths: Vec<PathBuf>,
    },
    PluginActionFinished {
        plugin_name: String,
        action_title: String,
        repeater_tab_id: Option<u64>,
        result: Result<Box<ActionEffects>, String>,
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

    fn matches_request(&self, meta: &ProxyRequestMeta) -> bool {
        self.0.matches_request(&to_plugin_req_meta(meta))
    }

    fn matches_response(&self, meta: &ProxyResponseMeta) -> bool {
        self.0.matches_response(&to_plugin_resp_meta(meta))
    }

    fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision {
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
                    body: m.body.unwrap_or_default(),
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

enum ProxyControlMsg {
    Started {
        generation: u64,
        handle: ProxyHandle,
    },
    StartFailed {
        generation: u64,
        error: String,
    },
}

/// Snapshot of `(mtime_nanos, len)` for every watched workspace file.
type WorkspaceFileStamps = HashMap<PathBuf, (u128, u64)>;

fn snapshot_workspace_files(root: &Path) -> WorkspaceFileStamps {
    let mut out = HashMap::new();
    collect_workspace_file_stamps(root, &mut out);
    out
}

fn collect_workspace_file_stamps(dir: &Path, out: &mut WorkspaceFileStamps) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
                continue;
            }
            collect_workspace_file_stamps(&entry.path(), out);
        } else if file_type.is_file() {
            if name_str.starts_with("history.flow") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                out.insert(entry.path(), (mtime, meta.len()));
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

/// Owns background IO resources so `cpui` UI passes never block.
pub struct BackendBridge {
    runtime: Runtime,
    config_dir: PathBuf,
    event_tx: Sender<RawBackendEvent>,
    event_rx: Receiver<RawBackendEvent>,
    proxy_ctl_tx: Sender<ProxyControlMsg>,
    proxy_ctl_rx: Receiver<ProxyControlMsg>,
    waker: Arc<Mutex<Option<Waker>>>,
    ca: Option<Arc<CaAuthority>>,
    history_store: Option<Arc<HistoryStore>>,
    proxy_handle: Option<ProxyHandle>,
    proxy_intercept: Option<InterceptController>,
    desired_intercept: bool,
    proxy_gen: u64,
    proxy_starting: bool,
    history_cancel: Arc<AtomicBool>,
    history_req_id: u64,
    repeater_cancels: HashMap<u64, (u64, watch::Sender<bool>)>,
    next_repeater_send_id: u64,
    plugin_manager: Arc<PluginManager>,
    plugin_reload_seq: std::sync::atomic::AtomicU64,
    workspace_watch_cancel: Option<Arc<AtomicBool>>,
}

impl BackendBridge {
    /// Creates a new backend bridge backed by `config_dir` (for global Root CA & `recent.json`).
    pub fn new(config_dir: PathBuf) -> Self {
        let global_plugins_dir = config_dir.join("plugins");
        Self::new_with_plugins_dir(config_dir, global_plugins_dir)
    }

    /// Creates a new backend bridge with an explicit global plugins directory
    /// (`~/.floatsuite/plugins` in production, isolated temp dir in tests).
    pub fn new_with_plugins_dir(config_dir: PathBuf, global_plugins_dir: PathBuf) -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("floatsuite-bg")
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");
        let (event_tx, event_rx) = unbounded();
        let (proxy_ctl_tx, proxy_ctl_rx) = unbounded();
        let plugin_manager = Arc::new(PluginManager::new(global_plugins_dir));
        Self {
            runtime,
            config_dir,
            event_tx,
            event_rx,
            proxy_ctl_tx,
            proxy_ctl_rx,
            waker: Arc::new(Mutex::new(None)),
            ca: None,
            history_store: None,
            proxy_handle: None,
            proxy_intercept: None,
            desired_intercept: false,
            proxy_gen: 0,
            proxy_starting: false,
            history_cancel: Arc::new(AtomicBool::new(false)),
            history_req_id: 0,
            repeater_cancels: HashMap::new(),
            next_repeater_send_id: 1,
            plugin_manager,
            plugin_reload_seq: std::sync::atomic::AtomicU64::new(0),
            workspace_watch_cancel: None,
        }
    }

    /// Returns the shared [`PluginManager`].
    pub fn plugin_manager(&self) -> &Arc<PluginManager> {
        &self.plugin_manager
    }

    /// Reloads global and workspace plugins asynchronously on the background blocking pool.
    /// When `disabled_ids` is `Some`, updates the authoritative disabled set (e.g. on workspace
    /// open); when `None`, preserves the manager's latest disabled state across hot-reloads.
    pub fn reload_plugins(
        &self,
        workspace_dir: Option<PathBuf>,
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
                Some(ids) => mgr.reload(workspace_dir.as_deref(), &ids),
                None => mgr.reload_preserving_disabled(workspace_dir.as_deref()),
            };
            let plugins = mgr.list_plugins();
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::PluginsReloaded {
                reload_id,
                plugins,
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

    /// Performs a lightweight `mtime` scan on the background pool and reloads plugins only if changed.
    pub fn check_plugin_mtime_and_reload(&self, workspace_dir: Option<PathBuf>) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let seq_next = self
            .plugin_reload_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.runtime.spawn_blocking(move || {
            if mgr.check_mtime_changed(workspace_dir.as_deref()) {
                let report = mgr.reload_preserving_disabled(workspace_dir.as_deref());
                let plugins = mgr.list_plugins();
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::PluginsReloaded {
                    reload_id: seq_next,
                    plugins,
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
        self.runtime.spawn_blocking(move || {
            let result = match std::fs::metadata(&path) {
                Ok(meta) if meta.len() > HARD_MAX_BODY_BYTES as u64 => Err(format!(
                    "文件体积超过插件处理上限 ({} MiB)",
                    HARD_MAX_BODY_BYTES / (1024 * 1024)
                )),
                Ok(_) => match std::fs::read(&path) {
                    Ok(bytes) => {
                        let ctx = ActionContext {
                            target: ActionTarget::File,
                            request: None,
                            response: None,
                            file: Some(ActionFileData {
                                path,
                                relative_path,
                                name,
                                bytes: Arc::from(bytes.into_boxed_slice()),
                            }),
                        };
                        mgr.run_action(&plugin_id, &action_id, ctx).map(Box::new)
                    }
                    Err(err) => Err(format!("读取文件失败: {err}")),
                },
                Err(err) => Err(format!("读取文件失败: {err}")),
            };
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginActionFinished {
                    plugin_name,
                    action_title,
                    repeater_tab_id: None,
                    result,
                },
            ));
            wake();
        });
    }

    /// Runs a plugin right-click `onAction` asynchronously on the background blocking pool.
    pub fn run_plugin_action(
        &self,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        repeater_tab_id: Option<u64>,
        ctx: ActionContext,
    ) {
        let mgr = Arc::clone(&self.plugin_manager);
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            let result = mgr.run_action(&plugin_id, &action_id, ctx).map(Box::new);
            let _ = event_tx.send(RawBackendEvent::Other(
                BackendEvent::PluginActionFinished {
                    plugin_name,
                    action_title,
                    repeater_tab_id,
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
        let mut guard = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(waker);
    }

    /// Returns a thread-safe callback that wakes the `cpui` event loop.
    pub fn wake_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let slot = Arc::clone(&self.waker);
        Arc::new(move || {
            let guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(waker) = guard.as_ref() {
                waker.wake();
            }
        })
    }

    fn wake_now(&self) {
        let guard = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waker) = guard.as_ref() {
            waker.wake();
        }
    }

    /// Returns the global configuration directory managed by this bridge.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Returns the expected path to the global Root CA PEM certificate.
    pub fn ca_cert_path(&self) -> PathBuf {
        self.config_dir.join("ca").join(CA_CERT_FILENAME)
    }

    /// Loads or generates the global Root CA lazily and caches it in memory.
    pub fn ensure_ca(&mut self) -> Result<Arc<CaAuthority>, String> {
        if let Some(ca) = &self.ca {
            return Ok(Arc::clone(ca));
        }
        let ca_dir = self.config_dir.join("ca");
        let ca = CaAuthority::load_or_generate(&ca_dir)
            .map(Arc::new)
            .map_err(|err| format!("加载/生成 CA 证书失败: {err}"))?;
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
    pub fn open_workspace_store(
        &mut self,
        workspace: &Workspace,
    ) -> Result<Arc<HistoryStore>, String> {
        let store = HistoryStore::open(&workspace.history_db_path())
            .map(Arc::new)
            .map_err(|err| format!("打开历史数据库失败: {err}"))?;
        self.close_workspace();
        self.history_store = Some(Arc::clone(&store));
        self.start_workspace_watch(&workspace.root);
        Ok(store)
    }

    /// Spawns a lightweight background poller that detects filesystem changes inside the
    /// workspace and emits [`BackendEvent::WorkspaceFilesChanged`] so open tabs and metadata
    /// stay in sync with the files on disk in real time.
    fn start_workspace_watch(&mut self, root: &Path) {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self.workspace_watch_cancel.replace(Arc::clone(&cancel)) {
            prev.store(true, Ordering::Release);
        }
        let initial = snapshot_workspace_files(root);
        let root = root.to_path_buf();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let mut known = initial;
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let next = snapshot_workspace_files(&root);
                if next == known {
                    continue;
                }
                let mut paths: Vec<PathBuf> = next
                    .iter()
                    .filter(|(path, stamp)| known.get(*path) != Some(*stamp))
                    .map(|(path, _)| path.clone())
                    .collect();
                for path in known.keys() {
                    if !next.contains_key(path) {
                        paths.push(path.clone());
                    }
                }
                known = next;
                if !paths.is_empty() {
                    let _ = event_tx.send(RawBackendEvent::Other(
                        BackendEvent::WorkspaceFilesChanged { paths },
                    ));
                    wake();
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
        self.stop_proxy();
        self.desired_intercept = false;
        self.history_cancel.store(true, Ordering::Release);
        for (_, (_, cancel_tx)) in self.repeater_cancels.drain() {
            let _ = cancel_tx.send(true);
        }
        self.history_store = None;
    }

    /// Returns `true` if a proxy instance is currently running or starting.
    pub fn is_proxy_active(&self) -> bool {
        self.proxy_handle.is_some() || self.proxy_starting
    }

    /// Injects an `InterceptController` for headless UI tests.
    pub fn set_intercept_controller_for_test(&mut self, controller: InterceptController) {
        self.proxy_intercept = Some(controller);
    }

    /// Starts the HTTP/HTTPS MITM proxy on the background Tokio runtime.
    pub fn start_proxy(&mut self, mut cfg: ProxyConfig) -> Result<(), String> {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return Err("请先打开项目文件夹".to_owned());
        };
        let ca = self.ensure_ca()?;
        self.stop_proxy();
        if cfg.plugin_hook.is_none() {
            cfg.plugin_hook = Some(Arc::new(ProxyPluginAdapter(Arc::clone(
                &self.plugin_manager,
            ))));
        }

        self.proxy_gen = self.proxy_gen.saturating_add(1);
        let generation = self.proxy_gen;
        self.proxy_starting = true;

        let (proxy_ev_tx, proxy_ev_rx) = unbounded::<ProxyEvent>();
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        let forward_wake = Arc::clone(&wake);
        self.runtime.spawn_blocking(move || {
            while let Ok(event) = proxy_ev_rx.recv() {
                let _ = event_tx.send(RawBackendEvent::Proxy { generation, event });
                forward_wake();
            }
        });

        let ctl_tx = self.proxy_ctl_tx.clone();
        let wake_for_ctl = Arc::clone(&wake);
        self.runtime.spawn(async move {
            match start_proxy(cfg, ca, store, proxy_ev_tx, wake).await {
                Ok(handle) => {
                    let _ = ctl_tx.send(ProxyControlMsg::Started { generation, handle });
                }
                Err(err) => {
                    let _ = ctl_tx.send(ProxyControlMsg::StartFailed {
                        generation,
                        error: err.to_string(),
                    });
                }
            }
            wake_for_ctl();
        });
        Ok(())
    }

    /// Stops the currently running proxy asynchronously without blocking the UI thread.
    pub fn stop_proxy(&mut self) {
        self.proxy_gen = self.proxy_gen.saturating_add(1);
        self.proxy_starting = false;
        self.proxy_intercept = None;
        if let Some(handle) = self.proxy_handle.take() {
            // `floatsuite-proxy` emits `ProxyEvent::Stopped` with the old generation, which
            // `drain_events` filters out so stale events cannot race with a subsequent restart.
            self.runtime.spawn(async move {
                handle.stop().await;
            });
        }
    }

    /// Updates the proxy's Intercept enabled flag (and remembers it across start handoff).
    pub fn set_intercept_enabled(&mut self, enabled: bool) {
        self.desired_intercept = enabled;
        if let Some(ctrl) = &self.proxy_intercept {
            ctrl.set_enabled(enabled);
        }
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
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();

        self.runtime.spawn_blocking(move || {
            match store.query_summaries(&filter, Some(&cancel)) {
                Ok(rows) => {
                    if !cancel.load(Ordering::Acquire) {
                        let _ = event_tx.send(RawBackendEvent::Other(
                            BackendEvent::HistorySummaries { request_id, rows },
                        ));
                        wake();
                    }
                }
                Err(floatsuite_core::storage::StorageError::Cancelled) => {}
                Err(err) => {
                    let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError(
                        err.to_string(),
                    )));
                    wake();
                }
            }
        });
        request_id
    }

    /// Fetches the total number of stored History rows asynchronously.
    pub fn refresh_history_count(&self) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || {
            if let Ok(count) = store.count() {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount(count)));
                wake();
            }
        });
    }

    /// Loads the full raw request/response payload for one History row asynchronously.
    pub fn load_history_detail(&self, id: i64) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.get_detail(id) {
            Ok(detail) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryDetailLoaded {
                    id,
                    detail,
                }));
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError(
                    err.to_string(),
                )));
                wake();
            }
        });
    }

    /// Deletes one History row asynchronously and refreshes count.
    pub fn delete_history(&self, id: i64) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.delete(id) {
            Ok(()) => {
                if let Ok(count) = store.count() {
                    let _ =
                        event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount(count)));
                }
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError(
                    err.to_string(),
                )));
                wake();
            }
        });
    }

    /// Clears all History rows asynchronously.
    pub fn clear_history(&self) {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn_blocking(move || match store.clear() {
            Ok(()) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCleared));
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryCount(0)));
                wake();
            }
            Err(err) => {
                let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::HistoryError(
                    err.to_string(),
                )));
                wake();
            }
        });
    }

    /// Sends a raw Repeater HTTP/HTTPS request on the background Tokio runtime.
    pub fn send_repeater(
        &mut self,
        tab_id: u64,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        method: String,
        opts: SendOptions,
    ) -> u64 {
        self.cancel_repeater(tab_id);
        let send_id = self.next_repeater_send_id;
        self.next_repeater_send_id = self.next_repeater_send_id.saturating_add(1);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.repeater_cancels.insert(tab_id, (send_id, cancel_tx));

        let event_tx = self.event_tx.clone();
        let wake = self.wake_callback();
        self.runtime.spawn(async move {
            let result = send_raw_request(&target, &raw_wire, &method, opts, cancel_rx)
                .await
                .map_err(|err| err.to_string());
            let _ = event_tx.send(RawBackendEvent::Other(BackendEvent::RepeaterFinished {
                tab_id,
                send_id,
                result,
            }));
            wake();
        });
        send_id
    }

    /// Cancels an in-flight Repeater request for `tab_id`, if any.
    pub fn cancel_repeater(&mut self, tab_id: u64) {
        if let Some((_, cancel_tx)) = self.repeater_cancels.remove(&tab_id) {
            let _ = cancel_tx.send(true);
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
        let cfg = TerminalConfig {
            cwd,
            rows: rows.max(1),
            cols: cols.max(1),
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

    /// Drains all pending proxy control messages and backend events without blocking.
    pub fn drain_events(&mut self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        while let Ok(ctl) = self.proxy_ctl_rx.try_recv() {
            match ctl {
                ProxyControlMsg::Started { generation, handle } => {
                    if generation == self.proxy_gen {
                        self.proxy_starting = false;
                        handle.intercept.set_enabled(self.desired_intercept);
                        self.proxy_intercept = Some(handle.intercept.clone());
                        self.proxy_handle = Some(handle);
                        // `floatsuite-proxy` is the single source of truth for `ProxyEvent::Started`.
                    } else {
                        self.runtime.spawn(async move {
                            handle.stop().await;
                        });
                    }
                }
                ProxyControlMsg::StartFailed { generation, error } => {
                    if generation == self.proxy_gen {
                        self.proxy_starting = false;
                        events.push(BackendEvent::Proxy(ProxyEvent::Error(error)));
                    }
                }
            }
        }
        while let Ok(raw) = self.event_rx.try_recv() {
            match raw {
                RawBackendEvent::Proxy { generation, event } => {
                    if generation == self.proxy_gen {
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
                    events.push(ev);
                }
            }
        }
        events
    }

    #[cfg(test)]
    pub(crate) fn inject_event_for_test(&self, ev: BackendEvent) {
        let _ = self.event_tx.send(RawBackendEvent::Other(ev));
    }

    /// Triggers an immediate wake notification if a waker is installed.
    pub fn notify_wake(&self) {
        self.wake_now();
    }
}

impl Drop for BackendBridge {
    fn drop(&mut self) {
        self.history_cancel.store(true, Ordering::Release);
        for (_, (_, cancel_tx)) in self.repeater_cancels.drain() {
            let _ = cancel_tx.send(true);
        }
        if let Some(handle) = self.proxy_handle.take() {
            self.runtime.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_millis(300), handle.stop()).await;
            });
        }
        // Replace runtime? We can't move out of &mut self in Drop, so Tokio shuts down on field drop.
        // All child PTYs live in `FloatSuiteApp::terminals` / `bottom_terminal` and terminate on Drop.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::Instant;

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
            })
            .expect("start proxy");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut started_count = 0usize;
        while bridge.proxy_handle.is_none() || started_count == 0 {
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
            })
            .expect("start proxy");
        let deadline = Instant::now() + Duration::from_secs(5);
        while bridge.proxy_handle.is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for proxy start");
            let _ = bridge.drain_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        let handle_intercept = bridge
            .proxy_handle
            .as_ref()
            .expect("proxy handle")
            .intercept
            .clone();
        assert!(!handle_intercept.is_enabled());
        bridge.close_workspace();
    }
}
