//! Multi-core QuickJS worker pool executing proxy hooks and right-click actions in parallel
//! without a global VM mutex.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::host_api::PluginStateStore;
use crate::quickjs::{WorkerVm, inspect_esm_plugin};
use crate::runtime::{CompiledPlugin, LogSink, PluginError, PluginRuntime};
use crate::types::{
    ActionContext, ActionEffects, PluginEventOutcome, PluginInfo, PluginLogEntry, PluginOrigin,
    PluginUiContext, PluginUiPage, RequestHookInput, RequestPatch, ResponseHookInput,
    ResponsePatch,
};

enum WorkItem {
    Request {
        generation: u64,
        plugin: CompiledPlugin,
        input: RequestHookInput,
        reply: Sender<Result<RequestPatch, PluginError>>,
    },
    Response {
        generation: u64,
        plugin: CompiledPlugin,
        input: ResponseHookInput,
        reply: Sender<Result<ResponsePatch, PluginError>>,
    },
    Action {
        generation: u64,
        plugin: CompiledPlugin,
        action_id: String,
        ctx: ActionContext,
        reply: Sender<Result<ActionEffects, PluginError>>,
    },
    Render {
        generation: u64,
        plugin: CompiledPlugin,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        ctx: PluginUiContext,
        reply: Sender<Result<PluginUiPage, PluginError>>,
    },
    Event {
        generation: u64,
        plugin: CompiledPlugin,
        info: PluginInfo,
        logs: Vec<PluginLogEntry>,
        event_id: String,
        payload: serde_json::Value,
        ctx: PluginUiContext,
        reply: Sender<Result<PluginEventOutcome, PluginError>>,
    },
}

/// Multi-threaded QuickJS-NG pool implementing [`PluginRuntime`].
///
/// Isolates workloads across two lanes so 30s interactive `onEvent`/`onAction` calls can never
/// starve 200ms proxy hot-path (`onRequest`/`onResponse`) or 500ms `render(ctx)` calls:
/// - **Fast lane**: `2..=6` worker threads serving `Request`, `Response`, and `Render`.
/// - **Interactive lane**: `2` dedicated worker threads serving `Action` and `Event`.
pub struct QuickJsWorkerPool {
    fast_tx: Option<Sender<WorkItem>>,
    interactive_tx: Option<Sender<WorkItem>>,
    workers: Vec<JoinHandle<()>>,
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
        let fast_count = worker_count
            .unwrap_or_else(|| {
                thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2)
                    .clamp(2, 6)
            })
            .max(1);
        let interactive_count = 2usize;
        let (fast_tx, fast_rx) = unbounded::<WorkItem>();
        let (interactive_tx, interactive_rx) = unbounded::<WorkItem>();
        let mut workers = Vec::with_capacity(fast_count + interactive_count);
        for idx in 0..fast_count {
            let rx_clone = fast_rx.clone();
            let sink_clone = Arc::clone(&log_sink);
            let state_clone = state_store.clone();
            let handle = thread::Builder::new()
                .name(format!("floatsuite-qjs-fast-{idx}"))
                .spawn(move || worker_loop(rx_clone, sink_clone, state_clone))
                .expect("failed to spawn QuickJS fast worker thread");
            workers.push(handle);
        }
        for idx in 0..interactive_count {
            let rx_clone = interactive_rx.clone();
            let sink_clone = Arc::clone(&log_sink);
            let state_clone = state_store.clone();
            let handle = thread::Builder::new()
                .name(format!("floatsuite-qjs-ui-{idx}"))
                .spawn(move || worker_loop(rx_clone, sink_clone, state_clone))
                .expect("failed to spawn QuickJS interactive worker thread");
            workers.push(handle);
        }
        Self {
            fast_tx: Some(fast_tx),
            interactive_tx: Some(interactive_tx),
            workers,
            log_sink,
            state_store,
        }
    }
}

impl Drop for QuickJsWorkerPool {
    fn drop(&mut self) {
        self.fast_tx.take();
        self.interactive_tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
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
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Request {
            generation,
            plugin: plugin.clone(),
            input: input.clone(),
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
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Response {
            generation,
            plugin: plugin.clone(),
            input: input.clone(),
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
        let Some(tx) = &self.interactive_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Action {
            generation,
            plugin: plugin.clone(),
            action_id: action_id.to_string(),
            ctx: ctx.clone(),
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
        let Some(tx) = &self.fast_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Render {
            generation,
            plugin: plugin.clone(),
            info: info.clone(),
            logs: logs.to_vec(),
            ctx: ctx.clone(),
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
        let Some(tx) = &self.interactive_tx else {
            return Err(PluginError::Runtime("plugin pool shut down".to_string()));
        };
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        tx.send(WorkItem::Event {
            generation,
            plugin: plugin.clone(),
            info: info.clone(),
            logs: logs.to_vec(),
            event_id: event_id.to_string(),
            payload: payload.clone(),
            ctx: ctx.clone(),
            reply: reply_tx,
        })
        .map_err(|_| PluginError::Runtime("plugin pool disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| PluginError::Runtime("plugin worker crashed".to_string()))?
    }
}

fn worker_loop(rx: Receiver<WorkItem>, log_sink: LogSink, state_store: PluginStateStore) {
    let mut vm: Option<WorkerVm> = None;

    while let Ok(item) = rx.recv() {
        if vm.is_none() {
            match WorkerVm::new(Arc::clone(&log_sink), state_store.clone()) {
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
                let res = active_vm.invoke_request(
                    generation,
                    &plugin,
                    &input,
                    &log_sink,
                    &state_store,
                );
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
                let res = active_vm.invoke_response(
                    generation,
                    &plugin,
                    &input,
                    &log_sink,
                    &state_store,
                );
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
        };
        if needs_reset {
            vm = None;
        }
    }
}

/// Returns `true` when the shared worker QuickJS VM should be torn down and recreated
/// (timeout, OOM including QuickJS hard-OOM `JS_NULL`, or JS stack overflow in either
/// compile or runtime paths).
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
        WorkItem::Event { reply, .. } => {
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
}
