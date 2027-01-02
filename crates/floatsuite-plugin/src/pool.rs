//! Multi-core QuickJS worker pool executing proxy hooks and right-click actions in parallel
//! without a global VM mutex.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use floatsuite_core::workspace::PluginRuntimeConfig;

use crate::host_api::PluginStateStore;
use crate::quickjs::{WorkerVm, inspect_esm_plugin};
use crate::runtime::{CompiledPlugin, LogSink, PluginError, PluginRuntime};
use crate::types::{
    ActionContext, ActionEffects, PluginEventOutcome, PluginInfo, PluginLogEntry, PluginOrigin,
    PluginUiContext, PluginUiPage, RequestHookInput, RequestPatch, ResponseHookInput,
    ResponsePatch, WsMessageHookInput, WsMessagePatch,
};

enum WorkItem {
    Request {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        input: Arc<RequestHookInput>,
        reply: Sender<Result<RequestPatch, PluginError>>,
    },
    Response {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        input: Arc<ResponseHookInput>,
        reply: Sender<Result<ResponsePatch, PluginError>>,
    },
    Action {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        action_id: String,
        ctx: ActionContext,
        reply: Sender<Result<ActionEffects, PluginError>>,
    },
    Render {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        ctx: PluginUiContext,
        reply: Sender<Result<PluginUiPage, PluginError>>,
    },
    Event {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        event_id: String,
        payload: serde_json::Value,
        ctx: PluginUiContext,
        reply: Sender<Result<PluginEventOutcome, PluginError>>,
    },
    Search {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        query: crate::types::PluginSearchQuery,
        cancel: Option<Arc<AtomicBool>>,
        reply: Sender<Result<Vec<crate::types::RawPluginSearchHit>, PluginError>>,
    },
    WsMessage {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        input: Arc<WsMessageHookInput>,
        reply: Sender<Result<WsMessagePatch, PluginError>>,
    },
    Lifecycle {
        generation: u64,
        plugin: Arc<CompiledPlugin>,
        hook_name: String,
        payload: serde_json::Value,
        reply: Sender<Result<(), PluginError>>,
    },
}

const WORKER_IDLE_POLL: Duration = Duration::from_millis(250);

struct PoolLane {
    name_prefix: &'static str,
    rx: Receiver<WorkItem>,
    target: Arc<AtomicUsize>,
    live: Arc<AtomicUsize>,
    shutdown_cancel: Arc<AtomicBool>,
    next_id: AtomicUsize,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl PoolLane {
    fn new(
        name_prefix: &'static str,
        initial: usize,
        rx: Receiver<WorkItem>,
        shutdown_cancel: Arc<AtomicBool>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Self {
        let lane = Self {
            name_prefix,
            rx,
            target: Arc::new(AtomicUsize::new(initial)),
            live: Arc::new(AtomicUsize::new(0)),
            shutdown_cancel,
            next_id: AtomicUsize::new(0),
            workers: Mutex::new(Vec::with_capacity(initial)),
        };
        lane.resize(initial, log_sink, state_store);
        lane
    }

    fn resize(&self, desired: usize, log_sink: &LogSink, state_store: &PluginStateStore) {
        let desired = desired.max(1);
        self.target.store(desired, Ordering::Release);
        let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|h| !h.is_finished());
        while self.live.load(Ordering::Acquire) < desired {
            let idx = self.next_id.fetch_add(1, Ordering::Relaxed);
            self.live.fetch_add(1, Ordering::AcqRel);
            let rx_c = self.rx.clone();
            let sink_c = Arc::clone(log_sink);
            let state_c = state_store.clone();
            let target_c = Arc::clone(&self.target);
            let live_c = Arc::clone(&self.live);
            let cancel_c = Arc::clone(&self.shutdown_cancel);
            match thread::Builder::new()
                .name(format!("{}-{idx}", self.name_prefix))
                .spawn(move || worker_loop(rx_c, sink_c, state_c, target_c, live_c, cancel_c))
            {
                Ok(handle) => guard.push(handle),
                Err(_) => {
                    self.live.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
            }
        }
    }

    fn target_count(&self) -> usize {
        self.target.load(Ordering::Acquire)
    }

    fn shutdown_and_join(&self) {
        self.target.store(0, Ordering::Release);
        let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        for handle in guard.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Multi-threaded QuickJS-NG pool implementing [`PluginRuntime`].
///
/// Isolates workloads across two dynamically resizable lanes so interactive `onEvent`/`onAction`
/// calls can never starve proxy hot-path (`onRequest`/`onResponse`), `render(ctx)`, or `onSearch`:
/// - **Fast lane**: default `2..=6` worker threads (configurable via `plugins.toml`).
/// - **Interactive lane**: default `2` worker threads (configurable via `plugins.toml`).
pub struct QuickJsWorkerPool {
    fast_tx: Option<Sender<WorkItem>>,
    interactive_tx: Option<Sender<WorkItem>>,
    fast_lane: PoolLane,
    interactive_lane: PoolLane,
    shutdown_cancel: Arc<AtomicBool>,
    log_sink: LogSink,
    state_store: PluginStateStore,
}

impl QuickJsWorkerPool {
    /// Spawns isolated Fast-lane and Interactive-lane QuickJS worker threads, each owning its
    /// own thread-local QuickJS `Runtime` + `Context`.
    pub fn new(
        worker_count: Option<usize>,
        log_sink: LogSink,
        state_store: PluginStateStore,
    ) -> Self {
        let rt_cfg = state_store.runtime_config();
        let fast_count = worker_count
            .unwrap_or_else(|| rt_cfg.effective_fast_worker_threads())
            .max(1);
        let interactive_count = rt_cfg.interactive_worker_threads.max(1);
        let shutdown_cancel = Arc::new(AtomicBool::new(false));
        let (fast_tx, fast_rx) = unbounded::<WorkItem>();
        let (interactive_tx, interactive_rx) = unbounded::<WorkItem>();
        let fast_lane = PoolLane::new(
            "floatsuite-qjs-fast",
            fast_count,
            fast_rx,
            Arc::clone(&shutdown_cancel),
            &log_sink,
            &state_store,
        );
        let interactive_lane = PoolLane::new(
            "floatsuite-qjs-ui",
            interactive_count,
            interactive_rx,
            Arc::clone(&shutdown_cancel),
            &log_sink,
            &state_store,
        );
        Self {
            fast_tx: Some(fast_tx),
            interactive_tx: Some(interactive_tx),
            fast_lane,
            interactive_lane,
            shutdown_cancel,
            log_sink,
            state_store,
        }
    }

    /// Returns the configured `(fast_lane_threads, interactive_lane_threads)` targets.
    pub fn lane_targets(&self) -> (usize, usize) {
        (
            self.fast_lane.target_count(),
            self.interactive_lane.target_count(),
        )
    }
}

impl Drop for QuickJsWorkerPool {
    fn drop(&mut self) {
        // Trip pool shutdown cancel first so any active QuickJS execution or blocking host call
        // aborts promptly instead of stalling Drop for interactive_timeout_ms (up to 10 min).
        self.shutdown_cancel.store(true, Ordering::Release);
        self.fast_tx.take();
        self.interactive_tx.take();
        self.fast_lane.shutdown_and_join();
        self.interactive_lane.shutdown_and_join();
    }
}

impl PluginRuntime for QuickJsWorkerPool {
    fn inspect_plugin(
        &self,
        path: PathBuf,
        origin: PluginOrigin,
        source: String,
    ) -> Result<CompiledPlugin, PluginError> {
        inspect_esm_plugin(
            path,
            origin,
            source,
            Arc::clone(&self.log_sink),
            self.state_store.clone(),
        )
    }

    fn invoke_request(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &RequestHookInput,
    ) -> Result<RequestPatch, PluginError> {
        self.invoke_request_shared(
            generation,
            &Arc::new(plugin.clone()),
            Arc::new(input.clone()),
        )
    }

    fn invoke_request_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        input: Arc<RequestHookInput>,
    ) -> Result<RequestPatch, PluginError> {
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Request {
            generation,
            plugin: Arc::clone(plugin),
            input,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_response(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &ResponseHookInput,
    ) -> Result<ResponsePatch, PluginError> {
        self.invoke_response_shared(
            generation,
            &Arc::new(plugin.clone()),
            Arc::new(input.clone()),
        )
    }

    fn invoke_response_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        input: Arc<ResponseHookInput>,
    ) -> Result<ResponsePatch, PluginError> {
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Response {
            generation,
            plugin: Arc::clone(plugin),
            input,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_action(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        action_id: &str,
        ctx: &ActionContext,
    ) -> Result<ActionEffects, PluginError> {
        self.invoke_action_shared(generation, &Arc::new(plugin.clone()), action_id, ctx.clone())
    }

    fn invoke_action_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        action_id: &str,
        ctx: ActionContext,
    ) -> Result<ActionEffects, PluginError> {
        let Some(tx) = &self.interactive_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Action {
            generation,
            plugin: Arc::clone(plugin),
            action_id: action_id.to_string(),
            ctx,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_render(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        ctx: &PluginUiContext,
    ) -> Result<PluginUiPage, PluginError> {
        let tail = &logs[logs.len().saturating_sub(50)..];
        self.invoke_render_shared(
            generation,
            &Arc::new(plugin.clone()),
            info.clone(),
            tail.to_vec(),
            ctx.clone(),
        )
    }

    fn invoke_render_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        ctx: PluginUiContext,
    ) -> Result<PluginUiPage, PluginError> {
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Render {
            generation,
            plugin: Arc::clone(plugin),
            info,
            logs,
            ctx,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_event(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        event_id: &str,
        payload: &serde_json::Value,
        ctx: &PluginUiContext,
    ) -> Result<PluginEventOutcome, PluginError> {
        let tail = &logs[logs.len().saturating_sub(50)..];
        self.invoke_event_shared(
            generation,
            &Arc::new(plugin.clone()),
            info.clone(),
            tail.to_vec(),
            event_id,
            payload.clone(),
            ctx.clone(),
        )
    }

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
        let Some(tx) = &self.interactive_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Event {
            generation,
            plugin: Arc::clone(plugin),
            info,
            logs,
            event_id: event_id.to_string(),
            payload,
            ctx,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_search(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &crate::types::PluginSearchQuery,
    ) -> Result<Vec<crate::types::RawPluginSearchHit>, PluginError> {
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Search {
            generation,
            plugin: Arc::new(plugin.clone()),
            query: query.clone(),
            cancel: None,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_search_cancellable(
        &self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &crate::types::PluginSearchQuery,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<crate::types::RawPluginSearchHit>, PluginError> {
        self.invoke_search_cancellable_shared(generation, &Arc::new(plugin.clone()), query, cancel)
    }

    fn invoke_search_cancellable_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        query: &crate::types::PluginSearchQuery,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<crate::types::RawPluginSearchHit>, PluginError> {
        if cancel.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Search {
            generation,
            plugin: Arc::clone(plugin),
            query: query.clone(),
            cancel: Some(cancel),
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_ws_message_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        input: Arc<WsMessageHookInput>,
    ) -> Result<WsMessagePatch, PluginError> {
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::WsMessage {
            generation,
            plugin: Arc::clone(plugin),
            input,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn invoke_lifecycle_shared(
        &self,
        generation: u64,
        plugin: &Arc<CompiledPlugin>,
        hook_name: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        let Some(tx) = &self.interactive_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Lifecycle {
            generation,
            plugin: Arc::clone(plugin),
            hook_name: hook_name.to_owned(),
            payload,
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }

    fn apply_runtime_config(&self, config: &PluginRuntimeConfig) {
        let norm = config.normalized();
        self.fast_lane.resize(
            norm.effective_fast_worker_threads(),
            &self.log_sink,
            &self.state_store,
        );
        self.interactive_lane.resize(
            norm.interactive_worker_threads,
            &self.log_sink,
            &self.state_store,
        );
    }
}

fn try_claim_shrink(live: &AtomicUsize, target: &AtomicUsize) -> bool {
    let mut cur = live.load(Ordering::Acquire);
    while cur > target.load(Ordering::Acquire) {
        match live.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

struct LiveWorkerGuard {
    live: Arc<AtomicUsize>,
    decremented: bool,
}

impl LiveWorkerGuard {
    fn new(live: Arc<AtomicUsize>) -> Self {
        Self {
            live,
            decremented: false,
        }
    }

    fn try_claim_shrink(&mut self, target: &AtomicUsize) -> bool {
        if self.decremented {
            return true;
        }
        if try_claim_shrink(&self.live, target) {
            self.decremented = true;
            true
        } else {
            false
        }
    }
}

impl Drop for LiveWorkerGuard {
    fn drop(&mut self) {
        if !self.decremented {
            self.live.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn worker_loop(
    rx: Receiver<WorkItem>,
    log_sink: LogSink,
    state_store: PluginStateStore,
    target_threads: Arc<AtomicUsize>,
    live_threads: Arc<AtomicUsize>,
    shutdown_cancel: Arc<AtomicBool>,
) {
    let mut live_guard = LiveWorkerGuard::new(live_threads);
    let mut vm: Option<WorkerVm> = None;

    loop {
        if shutdown_cancel.load(Ordering::Acquire) {
            return;
        }
        let item = match rx.recv_timeout(WORKER_IDLE_POLL) {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => {
                if live_guard.try_claim_shrink(&target_threads) {
                    return;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                return;
            }
        };
        if shutdown_cancel.load(Ordering::Acquire) {
            reply_error(item, PluginError::Runtime("plugin pool shut down".to_string()));
            return;
        }
        if vm.is_none() {
            match WorkerVm::new_with_cancel(
                Arc::clone(&log_sink),
                state_store.clone(),
                Some(Arc::clone(&shutdown_cancel)),
            ) {
                Ok(created) => vm = Some(created),
                Err(err) => {
                    reply_error(item, err);
                    continue;
                }
            }
        }
        let active_vm = vm.as_mut().expect("vm initialized");
        let needs_reset = match item {
            WorkItem::Request {
                generation,
                plugin,
                input,
                reply,
            } => {
                let res = active_vm.invoke_request_arc(
                    generation,
                    &plugin,
                    &input,
                    &log_sink,
                    &state_store,
                );
                // Drop shared `input` before replying so the caller can mutate `Arc::make_mut`
                // in-place without cloning when a plugin returns `RequestPatch::Modify`.
                drop(input);
                drop(plugin);
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Response {
                generation,
                plugin,
                input,
                reply,
            } => {
                let res = active_vm.invoke_response_arc(
                    generation,
                    &plugin,
                    &input,
                    &log_sink,
                    &state_store,
                );
                drop(input);
                drop(plugin);
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Action {
                generation,
                plugin,
                action_id,
                ctx,
                reply,
            } => {
                let res = active_vm.invoke_action(
                    generation,
                    &plugin,
                    &action_id,
                    &ctx,
                    &log_sink,
                    &state_store,
                );
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Render {
                generation,
                plugin,
                info,
                logs,
                ctx,
                reply,
            } => {
                let res = active_vm.invoke_render(
                    generation,
                    &plugin,
                    &info,
                    &logs,
                    &ctx,
                    &log_sink,
                    &state_store,
                );
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Event {
                generation,
                plugin,
                info,
                logs,
                event_id,
                payload,
                ctx,
                reply,
            } => {
                let res = active_vm.invoke_event(
                    generation,
                    &plugin,
                    &info,
                    &logs,
                    &event_id,
                    &payload,
                    &ctx,
                    &log_sink,
                    &state_store,
                );
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Search {
                generation,
                plugin,
                query,
                cancel,
                reply,
            } => {
                let res = active_vm.invoke_search_with_cancel(
                    generation,
                    &plugin,
                    &query,
                    cancel.clone(),
                    &log_sink,
                    &state_store,
                );
                let cancelled = cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire));
                let reset = cancelled || should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::WsMessage {
                generation,
                plugin,
                input,
                reply,
            } => {
                let res = active_vm.invoke_ws_message(
                    generation,
                    &plugin,
                    &input,
                    &log_sink,
                    &state_store,
                );
                drop(input);
                drop(plugin);
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
            WorkItem::Lifecycle {
                generation,
                plugin,
                hook_name,
                payload,
                reply,
            } => {
                let res = active_vm.invoke_lifecycle(
                    generation,
                    &plugin,
                    &hook_name,
                    &payload,
                    &log_sink,
                    &state_store,
                );
                let reset = should_reset_worker_vm(&res);
                let _ = reply.send(res);
                reset
            }
        };
        if needs_reset {
            vm = None;
        }
        if live_guard.try_claim_shrink(&target_threads) {
            return;
        }
    }
}

/// Returns `true` when the shared worker QuickJS VM should be torn down and recreated
/// (timeout, cancellation/interruption, OOM including QuickJS hard-OOM `JS_NULL`, or JS stack
/// overflow in either compile or runtime paths).
pub(crate) fn should_reset_worker_vm<T>(res: &Result<T, PluginError>) -> bool {
    match res {
        Err(PluginError::Timeout(_)) => true,
        Err(PluginError::Runtime(msg) | PluginError::Compile(msg)) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("out of memory")
                || lower.contains("stack overflow")
                || lower.contains("maximum call stack")
                || lower.contains("js threw value: null")
                || lower.contains("interrupted")
                || lower.contains("task cancelled")
                || lower.contains("operation cancelled")
        }
        _ => false,
    }
}

fn reply_error(item: WorkItem, err: PluginError) {
    match item {
        WorkItem::Request { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Response { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Action { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Render { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Search { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Event { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::WsMessage { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        WorkItem::Lifecycle { reply, .. } => {
            let _ = reply.send(Err(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::types::{ActionTarget, PluginOrigin, RequestHookMeta};

    #[test]
    fn interactive_lane_does_not_starve_fast_proxy_and_render_lane() {
        let sink: LogSink = Arc::new(|_, _, _| {});
        let store = PluginStateStore::new();
        let pool = Arc::new(QuickJsWorkerPool::new(Some(1), sink, store));
        let src = r#"
            export const manifest = { id: "lane-test", name: "Lane", scopes: ["*"] };
            export function onRequest(req) { return { headers: { "X-Fast": "1" } }; }
            export function onAction(id, ctx) {
                const start = Date.now();
                while (Date.now() - start < 220) {}
                return { notify: "done" };
            }
        "#;
        let compiled = pool
            .inspect_plugin(PathBuf::from("lane.plugin/index.js"), PluginOrigin::Workspace, src.to_string())
            .expect("compile");

        // Occupy both interactive lane threads with 220ms busy onAction calls.
        let mut handles = Vec::new();
        for _ in 0..2 {
            let p = Arc::clone(&pool);
            let c = compiled.clone();
            handles.push(thread::spawn(move || {
                p.invoke_action(
                    1,
                    &c,
                    "slow",
                    &ActionContext {
                        target: ActionTarget::History,
                        history: None,
                        request: None,
                        response: None,
                        file: None,
                        folder: None,
                        selection: None,
                    },
                )
            }));
        }
        thread::sleep(Duration::from_millis(25));

        // Fast proxy lane must still respond immediately (< 120ms), unblocked by interactive lane.
        let started = Instant::now();
        let patch = pool
            .invoke_request(
                1,
                &compiled,
                &RequestHookInput {
                    meta: RequestHookMeta {
                        scheme: "http".to_string(),
                        host: "example.com".to_string(),
                        port: 80,
                        method: "GET".to_string(),
                        path: "/".to_string(),
                        query: String::new(),
                        content_type: None,
                        body_len: 0,
                    },
                    headers: vec![("Host".to_string(), "example.com".to_string())],
                    body: Arc::from(&[][..]),
                },
            )
            .expect("fast lane request");
        assert!(
            started.elapsed() < Duration::from_millis(120),
            "fast lane was starved by interactive lane: {:?}",
            started.elapsed()
        );
        assert!(matches!(patch, RequestPatch::Modify(_)));

        for h in handles {
            assert!(h.join().expect("join").is_ok());
        }
    }

    #[test]
    fn should_reset_worker_vm_covers_timeout_stack_overflow_and_null_oom() {
        assert!(should_reset_worker_vm::<()>(&Err(PluginError::Timeout(200))));
        assert!(should_reset_worker_vm::<()>(&Err(PluginError::Runtime(
            "Maximum call stack size exceeded".to_owned()
        ))));
        assert!(should_reset_worker_vm::<()>(&Err(PluginError::Runtime(
            "JS threw value: Null".to_owned()
        ))));
        assert!(should_reset_worker_vm::<()>(&Err(PluginError::Compile(
            "out of memory".to_owned()
        ))));
        assert!(!should_reset_worker_vm::<()>(&Err(PluginError::Runtime(
            "normal application error".to_owned()
        ))));

        // End-to-end: infinite recursion resets worker VM cleanly and subsequent plugin runs fine.
        let sink: LogSink = Arc::new(|_, _, _| {});
        let store = PluginStateStore::new();
        let pool = QuickJsWorkerPool::new(Some(1), sink, store);
        let bad = pool
            .inspect_plugin(
                PathBuf::from("bad.plugin/index.js"),
                PluginOrigin::Workspace,
                r#"
                export const manifest = { id: "bad", name: "Bad", scopes: ["*"] };
                export function onRequest(req) {
                    globalThis.__poisoned = true;
                    function boom() { return boom(); }
                    boom();
                }
                "#
                .to_owned(),
            )
            .expect("compile bad");
        let good = pool
            .inspect_plugin(
                PathBuf::from("good.plugin/index.js"),
                PluginOrigin::Workspace,
                r#"
                export const manifest = { id: "good", name: "Good", scopes: ["*"] };
                export function onRequest(req) {
                    if (globalThis.__poisoned) throw new Error("VM was not reset!");
                    return { headers: { "X-Clean": "1" } };
                }
                "#
                .to_owned(),
            )
            .expect("compile good");

        let input = RequestHookInput {
            meta: RequestHookMeta {
                scheme: "http".to_owned(),
                host: "example.com".to_owned(),
                port: 80,
                method: "GET".to_owned(),
                path: "/".to_owned(),
                query: String::new(),
                content_type: None,
                body_len: 0,
            },
            headers: vec![("Host".to_owned(), "example.com".to_owned())],
            body: Arc::from(&[][..]),
        };

        assert!(pool.invoke_request(1, &bad, &input).is_err());
        let ok = pool
            .invoke_request(1, &good, &input)
            .expect("clean VM after stack overflow reset");
        assert!(matches!(ok, RequestPatch::Modify(_)));
    }

    #[test]
    fn pool_drop_cancels_inflight_slow_action_promptly() {
        let sink: LogSink = Arc::new(|_, _, _| {});
        let store = PluginStateStore::new();
        let owned_pool = QuickJsWorkerPool::new(Some(1), sink, store);
        let slow = owned_pool
            .inspect_plugin(
                PathBuf::from("slow.plugin/index.js"),
                PluginOrigin::Workspace,
                r#"
                export const manifest = { id: "slow", name: "Slow", scopes: ["*"] };
                export function onAction() {
                    while (true) {}
                }
                "#
                .to_owned(),
            )
            .expect("compile slow");

        let (reply_tx, _reply_rx) = crossbeam_channel::bounded(1);
        owned_pool
            .interactive_tx
            .as_ref()
            .unwrap()
            .send(WorkItem::Action {
                generation: 1,
                plugin: Arc::new(slow),
                action_id: "spin".to_owned(),
                ctx: ActionContext {
                    target: ActionTarget::History,
                    history: None,
                    request: None,
                    response: None,
                    file: None,
                    folder: None,
                    selection: None,
                },
                reply: reply_tx,
            })
            .expect("enqueue spin");
        thread::sleep(Duration::from_millis(40));

        let started = Instant::now();
        drop(owned_pool);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "QuickJsWorkerPool::drop blocked instead of interrupting active JS: {:?}",
            started.elapsed()
        );
    }
}
