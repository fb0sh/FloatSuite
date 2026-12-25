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
pub struct QuickJsWorkerPool {
    tx: Option<Sender<WorkItem>>,
    workers: Vec<JoinHandle<()>>,
    log_sink: LogSink,
    state_store: PluginStateStore,
}

impl QuickJsWorkerPool {
    /// Spawns `worker_count` background threads (defaulting to `available_parallelism().clamp(2, 8)`),
    /// each owning an isolated thread-local QuickJS `Runtime` + `Context`.
    pub fn new(
        worker_count: Option<usize>,
        log_sink: LogSink,
        state_store: PluginStateStore,
    ) -> Self {
        let count = worker_count
            .unwrap_or_else(|| {
                thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2)
                    .clamp(2, 8)
            })
            .max(1);
        let (tx, rx) = unbounded::<WorkItem>();
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let rx_clone = rx.clone();
            let sink_clone = Arc::clone(&log_sink);
            let state_clone = state_store.clone();
            let handle = thread::Builder::new()
                .name(format!("floatsuite-qjs-{idx}"))
                .spawn(move || worker_loop(rx_clone, sink_clone, state_clone))
                .expect("failed to spawn QuickJS worker thread");
            workers.push(handle);
        }
        Self {
            tx: Some(tx),
            workers,
            log_sink,
            state_store,
        }
    }
}

impl Drop for QuickJsWorkerPool {
    fn drop(&mut self) {
        self.tx.take();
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
        let Some(tx) = &self.tx else {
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
        let Some(tx) = &self.tx else {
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
        let Some(tx) = &self.tx else {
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
        let Some(tx) = &self.tx else {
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
        let Some(tx) = &self.tx else {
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
                let reset = is_oom_error(&res);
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
                let reset = is_oom_error(&res);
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
                let reset = is_oom_error(&res);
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
                let reset = is_oom_error(&res);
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
                let reset = is_oom_error(&res);
                let _ = reply.send(res);
                reset
            }
        };
        if needs_reset {
            vm = None;
        }
    }
}

fn is_oom_error<T>(res: &Result<T, PluginError>) -> bool {
    matches!(
        res,
        Err(PluginError::Runtime(msg))
            if msg.to_ascii_lowercase().contains("out of memory")
                || msg.to_ascii_lowercase().contains("stack overflow")
    )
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
