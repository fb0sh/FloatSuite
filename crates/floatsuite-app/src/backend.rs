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
use floatsuite_proxy::{
    InterceptController, InterceptDecision, ProxyConfig, ProxyEvent, ProxyHandle, start_proxy,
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
    TerminalOutput,
    Error(String),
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
}

impl BackendBridge {
    /// Creates a new backend bridge backed by `config_dir` (for global Root CA & `recent.json`).
    pub fn new(config_dir: PathBuf) -> Self {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("floatsuite-bg")
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");
        let (event_tx, event_rx) = unbounded();
        let (proxy_ctl_tx, proxy_ctl_rx) = unbounded();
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
        }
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
        Ok(store)
    }

    /// Returns the currently open `HistoryStore`, if any.
    pub fn history_store(&self) -> Option<Arc<HistoryStore>> {
        self.history_store.as_ref().map(Arc::clone)
    }

    /// Stops any active proxy, cancels in-flight jobs, and drops the current store.
    pub fn close_workspace(&mut self) {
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
    pub fn start_proxy(&mut self, cfg: ProxyConfig) -> Result<(), String> {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return Err("请先打开项目文件夹".to_owned());
        };
        let ca = self.ensure_ca()?;
        self.stop_proxy();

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
