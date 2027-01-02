//! QuickJS-NG ESM plugin compiler, lazy HTTP object bridge, and invocation runner.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use floatsuite_core::http_wire::decompress_body_prefix;
use rquickjs::object::Accessor;
use rquickjs::{
    Array, CatchResultExt, CaughtError, Context, Ctx, Error, Function, Module, Object, Persistent,
    Runtime, Value,
};

use crate::host_api::{
    ActivePluginTag, HookKind, PluginHostMode, PluginStateStore, install_host_api, value_to_bytes,
};
use crate::module_loader::{
    BundleModuleState, attach_bundle_loader, entry_module_name, install_cjs_bridge,
};
use crate::runtime::{CompiledPlugin, LogSink, PluginError};
use crate::types::{
    ActionContext, ActionEffects, ActionFileData, ActionFolderData, ActionPlacement,
    ActionRequestData, ActionResponseData, ActionTarget, ActionTargetBinding,
    DEFAULT_ACTION_ORDER, DEFAULT_MAX_BODY_BYTES, DEFAULT_PRIORITY, HARD_MAX_BODY_BYTES,
    HeaderEdit, MAX_ACTION_GROUP_DEPTH, NewRepeaterSpec, OpenDatabaseSpec, OpenFileSpec,
    OpenHistorySpec, OpenPluginSpec, PluginActionSpec, PluginEventOutcome, PluginInfo,
    PluginLogEntry, PluginLogLevel, PluginManifest, PluginOrigin, PluginUiContext, PluginUiPage,
    RepeaterMutation, RequestHookInput, RequestMutation, RequestPatch, ResponseHookInput,
    ResponsePatch, SaveFileSpec, SendToAiSpec, SendToTerminalSpec, bundle_dir_for_entry,
    combine_path_and_query, format_request_url,
};

/// Single-VM stack ceiling (1 MiB).
pub(crate) const VM_STACK_LIMIT_BYTES: usize = 1024 * 1024;
/// Maximum execution time for initial module load / manifest inspection.
const LOAD_TIMEOUT_MS: u64 = 1_000;

#[derive(Default)]
struct BodySlotState {
    override_body: Option<Vec<u8>>,
    decoded_cache: Option<Arc<[u8]>>,
}

type BodyOverrideSlot = Arc<std::sync::Mutex<BodySlotState>>;

/// Cached evaluated ESM namespace plus pre-resolved exported hook functions so hot-path
/// invocations avoid repeated `ns.get("onRequest")` JS property lookups.
struct CachedPluginModule {
    ns: Persistent<Object<'static>>,
    on_request: Option<Persistent<Function<'static>>>,
    on_response: Option<Persistent<Function<'static>>>,
    on_ws_message: Option<Persistent<Function<'static>>>,
    on_action: Option<Persistent<Function<'static>>>,
    render: Option<Persistent<Function<'static>>>,
    on_event: Option<Persistent<Function<'static>>>,
    on_search: Option<Persistent<Function<'static>>>,
}

/// Per-worker QuickJS VM instance caching evaluated ESM plugin namespaces for a registry generation.
///
/// Field drop order is critical for QuickJS: `modules` (`Persistent<...>`) and `get_header_fn`
/// (`Persistent<Function>`) must drop before `context`, and `context` must drop before `runtime`.
pub(crate) struct WorkerVm {
    modules: HashMap<String, CachedPluginModule>,
    get_header_fn: Option<Persistent<Function<'static>>>,
    context: Option<Context>,
    runtime: Runtime,
    module_state: BundleModuleState,
    active_plugin: ActivePluginTag,
    pool_cancel: Option<Arc<AtomicBool>>,
    deadline_ms: Arc<AtomicU64>,
    epoch: Instant,
    timed_out: Arc<AtomicBool>,
    generation: u64,
    memory_limit_bytes: usize,
}

impl Drop for WorkerVm {
    fn drop(&mut self) {
        self.modules.clear();
        self.get_header_fn = None;
        self.context = None;
        self.runtime.run_gc();
    }
}

impl WorkerVm {
    pub(crate) fn new(
        log_sink: LogSink,
        state_store: PluginStateStore,
    ) -> Result<Self, PluginError> {
        Self::new_with_cancel(log_sink, state_store, None)
    }

    pub(crate) fn new_with_cancel(
        log_sink: LogSink,
        state_store: PluginStateStore,
        pool_cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, PluginError> {
        let runtime = Runtime::new().map_err(|e| PluginError::Runtime(e.to_string()))?;
        let memory_limit_bytes = state_store.runtime_config().vm_memory_limit_bytes();
        runtime.set_memory_limit(memory_limit_bytes);
        runtime.set_max_stack_size(VM_STACK_LIMIT_BYTES);
        let module_state = BundleModuleState::new();
        attach_bundle_loader(&runtime, module_state.clone());

        let epoch = Instant::now();
        let deadline_ms = Arc::new(AtomicU64::new(0));
        let timed_out = Arc::new(AtomicBool::new(false));

        let dl_ref = Arc::clone(&deadline_ms);
        let to_ref = Arc::clone(&timed_out);
        let active_plugin = ActivePluginTag::default();
        let inv_ref = active_plugin.clone();
        let pool_cancel_ref = pool_cancel.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            if pool_cancel_ref
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
                || inv_ref.is_cancelled()
            {
                return true;
            }
            let limit = dl_ref.load(Ordering::Relaxed);
            if limit == 0 {
                return false;
            }
            let elapsed = epoch.elapsed().as_millis() as u64;
            if elapsed >= limit {
                to_ref.store(true, Ordering::Release);
                true
            } else {
                false
            }
        })));

        let context = Context::full(&runtime).map_err(|e| PluginError::Runtime(e.to_string()))?;
        let tag_clone = active_plugin.clone();
        let mod_state_clone = module_state.clone();
        let get_header_fn = context
            .with(|ctx| {
                install_host_api(&ctx, tag_clone, log_sink, state_store)?;
                install_cjs_bridge(&ctx, mod_state_clone)?;
                let helper = compile_get_header_fn(&ctx)?;
                Ok::<Persistent<Function<'static>>, Error>(Persistent::save(&ctx, helper))
            })
            .map_err(|e| PluginError::Runtime(e.to_string()))?;

        Ok(Self {
            runtime,
            module_state,
            context: Some(context),
            get_header_fn: Some(get_header_fn),
            active_plugin,
            pool_cancel,
            deadline_ms,
            epoch,
            timed_out,
            generation: 0,
            memory_limit_bytes,
            modules: HashMap::new(),
        })
    }

    fn context(&self) -> &Context {
        self.context
            .as_ref()
            .expect("WorkerVm QuickJS context initialized")
    }

    fn sync_memory_limit(&mut self, state_store: &PluginStateStore) {
        let desired = state_store.runtime_config().vm_memory_limit_bytes();
        if desired != self.memory_limit_bytes {
            self.runtime.set_memory_limit(desired);
            self.memory_limit_bytes = desired;
        }
    }

    /// Resets the cached module namespaces when the registry generation advances.
    /// Drops old modules & context and forces QuickJS GC before allocating the new `Context`
    /// so hot-reloading under tight `vm_memory_limit_bytes` never OOMs.
    fn sync_generation(
        &mut self,
        generation: u64,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<(), PluginError> {
        self.sync_memory_limit(state_store);
        if self.generation == generation && self.context.is_some() {
            return Ok(());
        }
        self.modules.clear();
        self.get_header_fn = None;
        self.context = None;
        self.module_state.reset_loaded_count();
        self.runtime.run_gc();
        let new_ctx =
            Context::full(&self.runtime).map_err(|e| PluginError::Runtime(e.to_string()))?;
        let tag_clone = self.active_plugin.clone();
        let sink_clone = Arc::clone(log_sink);
        let state_clone = state_store.clone();
        let mod_state_clone = self.module_state.clone();
        let get_header_fn = new_ctx
            .with(|ctx| {
                install_host_api(&ctx, tag_clone, sink_clone, state_clone)?;
                install_cjs_bridge(&ctx, mod_state_clone)?;
                let helper = compile_get_header_fn(&ctx)?;
                Ok::<Persistent<Function<'static>>, Error>(Persistent::save(&ctx, helper))
            })
            .map_err(|e| PluginError::Runtime(e.to_string()))?;
        self.context = Some(new_ctx);
        self.get_header_fn = Some(get_header_fn);
        self.generation = generation;
        Ok(())
    }

    fn arm_timeout(&self, timeout_ms: u64) {
        self.timed_out.store(false, Ordering::Release);
        let target = self
            .epoch
            .elapsed()
            .as_millis()
            .saturating_add(u128::from(timeout_ms))
            .max(1) as u64;
        self.deadline_ms.store(target, Ordering::Release);
    }

    fn clear_timeout(&self) {
        self.deadline_ms.store(0, Ordering::Release);
    }

    fn ensure_module_loaded(&mut self, plugin: &CompiledPlugin) -> Result<(), PluginError> {
        if self.modules.contains_key(&plugin.manifest.id) {
            return Ok(());
        }
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Load,
            LOAD_TIMEOUT_MS,
            self.pool_cancel.clone(),
        );
        self.module_state
            .set_active_bundle(plugin.bundle_dir.as_deref());
        self.arm_timeout(LOAD_TIMEOUT_MS);
        let fallback_name = format!("floatsuite:{}:{}", self.generation, plugin.manifest.id);
        let module_name = entry_module_name(
            &plugin.path,
            plugin.bundle_dir.as_deref(),
            &fallback_name,
        );
        let eval_res = self.context().with(|ctx| {
            let declared = Module::declare(ctx.clone(), module_name, plugin.source.clone())
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let (evaluated, promise) = declared
                .eval()
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let (): () = promise.finish().catch(&ctx).map_err(|e| format_caught(&e))?;
            let ns = evaluated
                .namespace()
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let get_fn = |name: &str| -> Option<Persistent<Function<'static>>> {
                ns.get::<_, Value>(name)
                    .ok()
                    .and_then(|v| v.into_function())
                    .map(|f| Persistent::save(&ctx, f))
            };
            let cached = CachedPluginModule {
                on_request: get_fn("onRequest"),
                on_response: get_fn("onResponse"),
                on_ws_message: get_fn("onWsMessage"),
                on_action: get_fn("onAction"),
                render: get_fn("render"),
                on_event: get_fn("onEvent"),
                on_search: get_fn("onSearch"),
                ns: Persistent::save(&ctx, ns),
            };
            Ok::<CachedPluginModule, String>(cached)
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.module_state.clear_active_bundle();
        self.active_plugin.end();

        match eval_res {
            Ok(cached) => {
                self.modules.insert(plugin.manifest.id.clone(), cached);
                Ok(())
            }
            Err(_) if hit_timeout => Err(PluginError::Timeout(LOAD_TIMEOUT_MS)),
            Err(err) => Err(PluginError::Compile(err)),
        }
    }

    pub(crate) fn invoke_request(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &RequestHookInput,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<RequestPatch, PluginError> {
        self.invoke_request_inner(generation, plugin, input, None, log_sink, state_store)
    }

    pub(crate) fn invoke_request_arc(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &Arc<RequestHookInput>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<RequestPatch, PluginError> {
        self.invoke_request_inner(
            generation,
            plugin,
            input.as_ref(),
            Some(input),
            log_sink,
            state_store,
        )
    }

    fn invoke_request_inner(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &RequestHookInput,
        input_arc: Option<&Arc<RequestHookInput>>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<RequestPatch, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().proxy_hook_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Request,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let get_header_fn = self.get_header_fn.as_ref();
        let res = self.context().with(|ctx| {
            let func: Function = if let Some(cached_fn) = &cached_mod.on_request {
                cached_fn.clone().restore(&ctx).map_err(|e| e.to_string())?
            } else {
                let ns = cached_mod
                    .ns
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                ns.get("onRequest")
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?
            };
            let (req_obj, req_body_slot) = if let Some(arc) = input_arc {
                build_js_request_from_arc(&ctx, arc, "proxy", get_header_fn)
            } else {
                build_js_request(
                    &ctx,
                    &input.meta.scheme,
                    &input.meta.host,
                    input.meta.port,
                    &input.meta.method,
                    &input.meta.path,
                    &input.meta.query,
                    "proxy",
                    &input.headers,
                    Arc::clone(&input.body),
                    None,
                    get_header_fn,
                )
            }
            .catch(&ctx)
            .map_err(|e| format_caught(&e))?;
            let orig_req_obj = req_obj.clone();
            let ret: Value = func
                .call((req_obj,))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
            if plugin.manifest.observe_only {
                return Ok(RequestPatch::Pass);
            }
            parse_request_patch(
                &ctx,
                ret,
                &orig_req_obj,
                &req_body_slot,
                &input.meta.method,
                &input.meta.path,
                &input.meta.query,
                &input.headers,
            )
            .catch(&ctx)
            .map_err(|e| format_caught(&e))
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(patch) => Ok(patch),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    pub(crate) fn invoke_response(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &ResponseHookInput,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<ResponsePatch, PluginError> {
        self.invoke_response_inner(generation, plugin, input, None, log_sink, state_store)
    }

    pub(crate) fn invoke_response_arc(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &Arc<ResponseHookInput>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<ResponsePatch, PluginError> {
        self.invoke_response_inner(
            generation,
            plugin,
            input.as_ref(),
            Some(input),
            log_sink,
            state_store,
        )
    }

    fn invoke_response_inner(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &ResponseHookInput,
        input_arc: Option<&Arc<ResponseHookInput>>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<ResponsePatch, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().proxy_hook_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Response,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let get_header_fn = self.get_header_fn.as_ref();
        let res = self.context().with(|ctx| {
            let func: Function = if let Some(cached_fn) = &cached_mod.on_response {
                cached_fn.clone().restore(&ctx).map_err(|e| e.to_string())?
            } else {
                let ns = cached_mod
                    .ns
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                ns.get("onResponse")
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?
            };
            let ((req_obj, _), (resp_obj, resp_body_slot)) = if let Some(arc) = input_arc {
                (
                    build_js_response_req_from_arc(&ctx, arc, get_header_fn)
                        .catch(&ctx)
                        .map_err(|e| format_caught(&e))?,
                    build_js_response_from_arc(&ctx, arc, get_header_fn)
                        .catch(&ctx)
                        .map_err(|e| format_caught(&e))?,
                )
            } else {
                (
                    build_js_request(
                        &ctx,
                        &input.req_meta.scheme,
                        &input.req_meta.host,
                        input.req_meta.port,
                        &input.req_meta.method,
                        &input.req_meta.path,
                        &input.req_meta.query,
                        "proxy",
                        &input.req_headers,
                        Arc::clone(&input.req_body),
                        None,
                        get_header_fn,
                    )
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?,
                    build_js_response(
                        &ctx,
                        input.status,
                        &input.reason,
                        &input.resp_headers,
                        Arc::clone(&input.resp_body),
                        input.content_encoding.clone(),
                        None,
                        get_header_fn,
                    )
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?,
                )
            };
            let orig_resp_obj = resp_obj.clone();
            let ret: Value = func
                .call((req_obj, resp_obj))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
            if plugin.manifest.observe_only {
                return parse_observe_only_response_patch(&ctx, ret, &orig_resp_obj)
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e));
            }
            parse_response_patch(
                &ctx,
                ret,
                &orig_resp_obj,
                &resp_body_slot,
                input.status,
                &input.reason,
                &input.resp_headers,
            )
            .catch(&ctx)
            .map_err(|e| format_caught(&e))
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(patch) => Ok(patch),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    pub(crate) fn invoke_action(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        action_id: &str,
        action_ctx: &ActionContext,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<ActionEffects, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().interactive_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Action,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let get_header_fn = self.get_header_fn.as_ref();
        let res = self.context().with(|ctx| {
            let func: Function = if let Some(cached_fn) = &cached_mod.on_action {
                cached_fn.clone().restore(&ctx).map_err(|e| e.to_string())?
            } else {
                let ns = cached_mod
                    .ns
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                ns.get("onAction")
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?
            };
            let (js_ctx, action_req_handle) =
                build_js_action_context(&ctx, action_ctx, get_header_fn)
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret: Value = func
                .call((action_id.to_string(), js_ctx.clone()))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
            let mut effects = parse_action_effects(
                &ctx,
                ret,
                action_ctx.request.as_ref(),
                action_req_handle.as_ref(),
            )
            .catch(&ctx)
            .map_err(|e| format_caught(&e))?;
            if effects.replace_selection.is_none()
                && let Some(ctx_obj) = js_ctx.as_object()
            {
                effects.replace_selection = get_opt_string(ctx_obj, "__fs_replace_selection")
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?;
            }
            Ok::<ActionEffects, String>(effects)
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(effects) => Ok(effects),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn invoke_render(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        ui_ctx: &PluginUiContext,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<PluginUiPage, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().render_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Render,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let res = self.context().with(|ctx| {
            call_render_on_cached(&ctx, cached_mod, info, logs, ui_ctx, state_store)
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(page) => Ok(page),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    pub(crate) fn invoke_search(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &crate::types::PluginSearchQuery,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<Vec<crate::types::RawPluginSearchHit>, PluginError> {
        self.invoke_search_with_cancel(generation, plugin, query, None, log_sink, state_store)
    }

    pub(crate) fn invoke_search_with_cancel(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        query: &crate::types::PluginSearchQuery,
        cancel: Option<Arc<AtomicBool>>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<Vec<crate::types::RawPluginSearchHit>, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let eff_cancel = cancel.or_else(|| self.pool_cancel.clone());
        let timeout_ms = state_store.runtime_config().search_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Search,
            timeout_ms,
            eff_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let res = self
            .context()
            .with(|ctx| call_search_on_cached(&ctx, cached_mod, query));
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        let hit_cancel = eff_cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire));
        self.clear_timeout();
        self.active_plugin.end();

        if hit_cancel {
            return Err(PluginError::Runtime("operation cancelled".to_owned()));
        }
        match res {
            Ok(hits) => Ok(hits),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    pub(crate) fn invoke_ws_message(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        input: &Arc<crate::types::WsMessageHookInput>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<crate::types::WsMessagePatch, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().proxy_hook_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::WsMessage,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let res = self.context().with(|ctx| {
            let func: Function = if let Some(cached_fn) = &cached_mod.on_ws_message {
                cached_fn.clone().restore(&ctx).map_err(|e| e.to_string())?
            } else {
                let ns = cached_mod
                    .ns
                    .clone()
                    .restore(&ctx)
                    .map_err(|e| e.to_string())?;
                ns.get("onWsMessage")
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?
            };

            let conn = Object::new(ctx.clone()).catch(&ctx).map_err(|e| format_caught(&e))?;
            conn.set("id", input.connection_id as f64).ok();
            conn.set("scheme", input.scheme.as_str()).ok();
            conn.set("host", input.host.as_str()).ok();
            conn.set("port", i32::from(input.port)).ok();
            conn.set("path", input.path.as_str()).ok();
            conn.set("query", input.query.as_str()).ok();
            let url_input = Arc::clone(input);
            let _ = conn.prop(
                "url",
                Accessor::new_get(move || -> String {
                    format_request_url(
                        &url_input.scheme,
                        &url_input.host,
                        url_input.port,
                        &url_input.path,
                        &url_input.query,
                    )
                })
                .configurable()
                .enumerable(),
            );

            let msg = Object::new(ctx.clone()).catch(&ctx).map_err(|e| format_caught(&e))?;
            msg.set(
                "direction",
                match input.direction {
                    floatsuite_core::ws_wire::WsDirection::ClientToServer => "c2s",
                    floatsuite_core::ws_wire::WsDirection::ServerToClient => "s2c",
                },
            )
            .ok();
            msg.set(
                "opcode",
                match input.opcode {
                    floatsuite_core::ws_wire::WsOpcode::Text => "text",
                    floatsuite_core::ws_wire::WsOpcode::Binary => "binary",
                    other => other.label(),
                },
            )
            .ok();
            msg.set("size", input.payload.len() as f64).ok();
            msg.set("truncated", input.truncated).ok();
            let _ = install_lazy_ws_payload_props(&msg, input);

            let ret: Value = func
                .call((conn, msg))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
            if ret.is_undefined() || ret.is_null() {
                return Ok(crate::types::WsMessagePatch::default());
            }
            let Some(obj) = ret.as_object() else {
                return Ok(crate::types::WsMessagePatch::default());
            };
            let mut patch = crate::types::WsMessagePatch::default();
            if let Ok(v) = obj.get::<_, Value>("note")
                && let Some(s) = v.as_string()
            {
                let note = s.to_string().unwrap_or_default();
                if !note.trim().is_empty() {
                    patch.note = Some(note);
                }
            }
            if !plugin.manifest.observe_only {
                if let Ok(v) = obj.get::<_, Value>("drop")
                    && v.as_bool() == Some(true)
                {
                    patch.drop = true;
                }
                if let Ok(v) = obj.get::<_, Value>("bytes")
                    && !v.is_undefined()
                    && !v.is_null()
                    && let Ok(raw) = crate::host_api::value_to_bytes(&ctx, v)
                {
                    patch.payload = Some(raw);
                    patch.opcode = Some(floatsuite_core::ws_wire::WsOpcode::Binary);
                } else if let Ok(v) = obj.get::<_, Value>("text")
                    && let Some(s) = v.as_string()
                    && let Ok(txt) = s.to_string()
                {
                    patch.payload = Some(txt.into_bytes());
                    patch.opcode = Some(floatsuite_core::ws_wire::WsOpcode::Text);
                }
                if let Ok(v) = obj.get::<_, Value>("opcode")
                    && let Some(s) = v.as_string()
                    && let Ok(op_s) = s.to_string()
                {
                    match op_s.trim().to_ascii_lowercase().as_str() {
                        "text" => patch.opcode = Some(floatsuite_core::ws_wire::WsOpcode::Text),
                        "binary" => patch.opcode = Some(floatsuite_core::ws_wire::WsOpcode::Binary),
                        _ => {}
                    }
                }
            }
            Ok(patch)
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(patch) => Ok(patch),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    pub(crate) fn invoke_lifecycle(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        hook_name: &str,
        payload: &serde_json::Value,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<(), PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let timeout_ms = state_store.runtime_config().interactive_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Lifecycle,
            timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(timeout_ms);
        let res = self.context().with(|ctx| {
            let ns = cached_mod
                .ns
                .clone()
                .restore(&ctx)
                .map_err(|e| e.to_string())?;
            let val: Value = ns
                .get(hook_name)
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let Some(func) = val.as_function() else {
                return Ok(());
            };
            let arg = json_value_to_js(&ctx, payload)
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret: Value = func
                .call((arg,))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let _ = resolve_value_and_drain_jobs(&ctx, ret)?;
            Ok(())
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(()) => Ok(()),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn invoke_event(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        info: &PluginInfo,
        logs: &[PluginLogEntry],
        event_id: &str,
        payload: &serde_json::Value,
        ui_ctx: &PluginUiContext,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<PluginEventOutcome, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        let rt_cfg = state_store.runtime_config();
        let event_timeout_ms = rt_cfg.interactive_timeout_ms;
        let render_timeout_ms = rt_cfg.render_timeout_ms;
        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Event,
            event_timeout_ms,
            self.pool_cancel.clone(),
        );
        self.arm_timeout(event_timeout_ms);
        let mut active_timeout_ms = event_timeout_ms;
        let mut next_ui_ctx_seed = ui_ctx.clone();
        let mut js_event_payload = payload.clone();
        if let Some(obj) = js_event_payload.as_object_mut()
            && let Some(sk) = obj
                .remove("__stateKey")
                .and_then(|v| v.as_str().map(str::to_owned))
                .filter(|s| !s.trim().is_empty())
            && let Some(val) = obj.get("value").cloned()
        {
            if let Err(err) = state_store.set_ui_state(&plugin.manifest.id, sk.clone(), val.clone()) {
                log_sink(
                    &plugin.manifest.id,
                    PluginLogLevel::Warn,
                    format!("stateKey '{sk}' persist failed: {err}"),
                );
            }
            if let Some(ctrl_id) = obj.get("id").and_then(|v| v.as_str()) {
                next_ui_ctx_seed.values.insert(ctrl_id.to_owned(), val);
            }
        }
        let is_internal_state_sync = event_id == "__floatsuite_state_sync";

        let event_res = self.context().with(|ctx| {
            let mut effects = ActionEffects::default();
            let mut set_values = HashMap::<String, serde_json::Value>::new();
            let mut next_ui_ctx = next_ui_ctx_seed;

            if !is_internal_state_sync && plugin.has_event_hook {
                let func: Function = if let Some(cached_fn) = &cached_mod.on_event {
                    cached_fn.clone().restore(&ctx).map_err(|e| e.to_string())?
                } else {
                    let ns = cached_mod
                        .ns
                        .clone()
                        .restore(&ctx)
                        .map_err(|e| e.to_string())?;
                    ns.get("onEvent")
                        .catch(&ctx)
                        .map_err(|e| format_caught(&e))?
                };
                let js_payload = json_value_to_js(&ctx, &js_event_payload)
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?;
                let js_ctx = build_js_ui_context(&ctx, info, logs, &next_ui_ctx)
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?;
                let ret: Value = func
                    .call((event_id.to_string(), js_payload, js_ctx))
                    .catch(&ctx)
                    .map_err(|e| format_caught(&e))?;
                let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
                if let Some(obj) = ret.as_object() {
                    if let Ok(sv) = obj.get::<_, Value>("setValues")
                        && !sv.is_undefined()
                        && !sv.is_null()
                        && let Some(json_str) = ctx
                            .json_stringify(sv)
                            .catch(&ctx)
                            .map_err(|e| format_caught(&e))?
                        && let Ok(text) = json_str.to_string()
                        && let Ok(map) =
                            serde_json::from_str::<HashMap<String, serde_json::Value>>(&text)
                    {
                        for (k, v) in map {
                            next_ui_ctx.values.insert(k.clone(), v.clone());
                            set_values.insert(k, v);
                        }
                    }
                    let mut parsed = parse_action_effects(&ctx, ret, None, None)
                        .catch(&ctx)
                        .map_err(|e| format_caught(&e))?;
                    parsed.replace_selection = None;
                    parsed.replace_repeater = None;
                    parsed.replace_proxy = None;
                    effects = parsed;
                }
            }
            Ok::<(ActionEffects, HashMap<String, serde_json::Value>, PluginUiContext), String>((
                effects,
                set_values,
                next_ui_ctx,
            ))
        });

        let res = match event_res {
            Ok((effects, set_values, next_ui_ctx)) => {
                if self.timed_out.load(Ordering::Acquire) {
                    Err("event timed out while draining pending jobs".to_owned())
                } else if plugin.has_render_hook {
                    self.active_plugin
                        .set_hook_phase(HookKind::Render, render_timeout_ms);
                    self.arm_timeout(render_timeout_ms);
                    active_timeout_ms = render_timeout_ms;
                    self.context()
                        .with(|ctx| {
                            call_render_on_cached(
                                &ctx,
                                cached_mod,
                                info,
                                logs,
                                &next_ui_ctx,
                                state_store,
                            )
                        })
                        .map(|page| PluginEventOutcome {
                            effects,
                            set_values,
                            page: Some(page),
                        })
                } else {
                    Ok(PluginEventOutcome {
                        effects,
                        set_values,
                        page: None,
                    })
                }
            }
            Err(err) => Err(err),
        };
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        match res {
            Ok(outcome) => Ok(outcome),
            Err(_) if hit_timeout => Err(PluginError::Timeout(active_timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }

    /// Executes exported `onTask(name, payload, task)` inside a dedicated task worker VM.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn invoke_task(
        &mut self,
        generation: u64,
        plugin: &CompiledPlugin,
        task_id: &str,
        name: &str,
        title: &str,
        task_ref: Option<&str>,
        payload: &serde_json::Value,
        timeout_ms: u64,
        cancel: Arc<AtomicBool>,
        progress_cb: Arc<dyn Fn(u64, u64, String, bool) + Send + Sync>,
        task_log_cb: Arc<dyn Fn(String) + Send + Sync>,
        log_sink: &LogSink,
        state_store: &PluginStateStore,
    ) -> Result<Option<serde_json::Value>, PluginError> {
        self.sync_generation(generation, log_sink, state_store)?;
        self.ensure_module_loaded(plugin)?;
        let Some(cached_mod) = self.modules.get(&plugin.manifest.id) else {
            return Err(PluginError::NotFound(plugin.manifest.id.clone()));
        };

        self.active_plugin.begin(
            &plugin.manifest.id,
            HookKind::Task,
            timeout_ms,
            Some(Arc::clone(&cancel)),
        );
        self.arm_timeout(timeout_ms);
        let pid_for_log = plugin.manifest.id.clone();
        let log_sink_c = Arc::clone(log_sink);
        let cancel_js = Arc::clone(&cancel);
        let res = self.context().with(|ctx| {
            let ns = cached_mod
                .ns
                .clone()
                .restore(&ctx)
                .map_err(|e| e.to_string())?;
            let func: Function = ns
                .get("onTask")
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let js_payload = json_value_to_js(&ctx, payload)
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;

            let task_obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
            task_obj.set("id", task_id).map_err(|e| e.to_string())?;
            task_obj.set("name", name).map_err(|e| e.to_string())?;
            task_obj.set("title", title).map_err(|e| e.to_string())?;
            match task_ref {
                Some(r) => task_obj.set("ref", r).map_err(|e| e.to_string())?,
                None => task_obj
                    .set("ref", Value::new_null(ctx.clone()))
                    .map_err(|e| e.to_string())?,
            }
            {
                let prog = Arc::clone(&progress_cb);
                task_obj
                    .set(
                        "progress",
                        Function::new(
                            ctx.clone(),
                            move |done: f64,
                                  total: f64,
                                  third: rquickjs::function::Opt<Value<'_>>,
                                  fourth: rquickjs::function::Opt<Value<'_>>| {
                                let d = if done.is_finite() && done >= 0.0 {
                                    done as u64
                                } else {
                                    0
                                };
                                let t = if total.is_finite() && total >= 0.0 {
                                    total as u64
                                } else {
                                    0
                                };
                                let mut message = String::new();
                                let mut force = false;
                                if let Some(v) = third.0 {
                                    if let Some(s) = v.as_string() {
                                        if let Ok(ms) = s.to_string() {
                                            message = ms;
                                        }
                                    } else if let Some(obj) = v.as_object() {
                                        if let Ok(mv) = obj.get::<_, Value>("message")
                                            && let Some(ms) = mv.as_string()
                                            && let Ok(s) = ms.to_string()
                                        {
                                            message = s;
                                        }
                                        if let Ok(fv) = obj.get::<_, Value>("force")
                                            && let Some(fb) = fv.as_bool()
                                        {
                                            force = fb;
                                        }
                                    }
                                }
                                if let Some(v) = fourth.0
                                    && let Some(obj) = v.as_object()
                                    && let Ok(fv) = obj.get::<_, Value>("force")
                                    && let Some(fb) = fv.as_bool()
                                {
                                    force = fb;
                                }
                                prog(d, t, message, force);
                            },
                        )
                        .map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
            }
            {
                let c = Arc::clone(&cancel_js);
                task_obj
                    .set(
                        "isCancelled",
                        Function::new(ctx.clone(), move || -> bool { c.load(Ordering::Acquire) })
                            .map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
            }
            {
                let sink = Arc::clone(&log_sink_c);
                let pid = pid_for_log.clone();
                let tlog = Arc::clone(&task_log_cb);
                task_obj
                    .set(
                        "log",
                        Function::new(ctx.clone(), move |msg: String| {
                            sink(&pid, PluginLogLevel::Info, msg.clone());
                            tlog(msg);
                        })
                        .map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
            }

            let ret: Value = func
                .call((name.to_owned(), js_payload, task_obj))
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?;
            let ret = resolve_value_and_drain_jobs(&ctx, ret)?;
            if ret.is_undefined() || ret.is_null() {
                return Ok::<Option<serde_json::Value>, String>(None);
            }
            let Some(json_str) = ctx
                .json_stringify(ret)
                .catch(&ctx)
                .map_err(|e| format_caught(&e))?
            else {
                return Ok(None);
            };
            let text = json_str.to_string().map_err(|e| e.to_string())?;
            let parsed: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok(Some(parsed))
        });
        let hit_timeout = self.timed_out.load(Ordering::Acquire);
        self.clear_timeout();
        self.active_plugin.end();

        if cancel.load(Ordering::Acquire) {
            return Err(PluginError::Runtime("task cancelled".to_owned()));
        }
        match res {
            Ok(val) => Ok(val),
            Err(_) if hit_timeout => Err(PluginError::Timeout(timeout_ms)),
            Err(err) => Err(PluginError::Runtime(err)),
        }
    }
}

/// Converts a `serde_json::Value` directly into a QuickJS `Value` without an intermediate
/// JSON stringify + parse roundtrip.
fn json_value_to_js<'js>(ctx: &Ctx<'js>, val: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
    Ok(match val {
        serde_json::Value::Null => Value::new_null(ctx.clone()),
        serde_json::Value::Bool(b) => Value::new_bool(ctx.clone(), *b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64()
                && let Ok(i32_val) = i32::try_from(i)
            {
                Value::new_int(ctx.clone(), i32_val)
            } else {
                Value::new_float(ctx.clone(), n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => rquickjs::String::from_str(ctx.clone(), s)?.into_value(),
        serde_json::Value::Array(items) => {
            let arr = Array::new(ctx.clone())?;
            for (idx, item) in items.iter().enumerate() {
                arr.set(idx, json_value_to_js(ctx, item)?)?;
            }
            arr.into_value()
        }
        serde_json::Value::Object(map) => {
            let obj = Object::new(ctx.clone())?;
            for (k, v) in map {
                obj.set(k.as_str(), json_value_to_js(ctx, v)?)?;
            }
            obj.into_value()
        }
    })
}

fn build_js_ui_context<'js>(
    ctx: &Ctx<'js>,
    info: &PluginInfo,
    logs: &[PluginLogEntry],
    ui_ctx: &PluginUiContext,
) -> rquickjs::Result<Value<'js>> {
    let root = Object::new(ctx.clone())?;

    let plugin_obj = Object::new(ctx.clone())?;
    let avg_us = info.total_us.checked_div(info.hits).unwrap_or(0);
    plugin_obj.set("id", info.manifest.id.as_str())?;
    plugin_obj.set("name", info.manifest.name.as_str())?;
    plugin_obj.set("version", info.manifest.version.as_str())?;
    plugin_obj.set("description", info.manifest.description.as_str())?;
    plugin_obj.set("enabled", info.enabled)?;
    plugin_obj.set("hits", info.hits as f64)?;
    plugin_obj.set("avgUs", avg_us as f64)?;
    match info.last_error.as_deref() {
        Some(err) => plugin_obj.set("lastError", err)?,
        None => plugin_obj.set("lastError", Value::new_null(ctx.clone()))?,
    }
    root.set("plugin", plugin_obj)?;

    let values_obj = Object::new(ctx.clone())?;
    for (k, v) in &ui_ctx.values {
        values_obj.set(k.as_str(), json_value_to_js(ctx, v)?)?;
    }
    root.set("values", values_obj)?;

    let logs_arr = Array::new(ctx.clone())?;
    for (idx, entry) in logs.iter().rev().take(50).enumerate() {
        let item = Object::new(ctx.clone())?;
        let level = match entry.level {
            PluginLogLevel::Info => "info",
            PluginLogLevel::Warn => "warn",
            PluginLogLevel::Error => "error",
        };
        item.set("timestampMs", entry.timestamp_ms as f64)?;
        item.set("level", level)?;
        item.set("message", entry.message.as_str())?;
        logs_arr.set(idx, item)?;
    }
    root.set("logs", logs_arr)?;

    if ui_ctx.tasks.is_empty() {
        root.set("tasks", Array::new(ctx.clone())?)?;
    } else {
        let text = serde_json::to_string(&ui_ctx.tasks)
            .map_err(|e| rquickjs::Exception::throw_message(ctx, &e.to_string()))?;
        root.set("tasks", ctx.json_parse(text)?)?;
    }

    match ui_ctx.workspace_name.as_deref() {
        Some(name) => {
            let ws = Object::new(ctx.clone())?;
            ws.set("name", name)?;
            root.set("workspace", ws)?;
        }
        None => root.set("workspace", Value::new_null(ctx.clone()))?,
    }

    let page_obj = Object::new(ctx.clone())?;
    let page_id = if ui_ctx.page.id.is_empty() {
        info.manifest.id.as_str()
    } else {
        ui_ctx.page.id.as_str()
    };
    page_obj.set("id", page_id)?;
    page_obj.set("mountId", ui_ctx.page.mount_id as f64)?;
    page_obj.set("isFirstRender", ui_ctx.page.is_first_render)?;
    root.set("page", page_obj)?;

    attach_global_prototype(ctx, &root, "__floatsuite_hook_ctx_proto");
    Ok(root.into_value())
}

/// Resolves a returned `Promise` (if any) and drains all pending QuickJS microtask jobs within
/// the active VM interrupt deadline so `async`/`await` + `fetch()` works reliably in plugin hooks.
fn resolve_value_and_drain_jobs<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
) -> std::result::Result<Value<'js>, String> {
    let resolved = if let Some(promise) = val.as_promise().cloned() {
        match promise.finish::<Value<'js>>().catch(ctx) {
            Ok(v) => v,
            Err(CaughtError::Error(Error::WouldBlock)) => {
                return Err(
                    "async hook returned a Promise that never settled (external async timers are unsupported; use floatsuite.sleep(ms) or fetch()/floatsuite.http.*)".to_owned(),
                );
            }
            Err(e) => return Err(format_caught(&e)),
        }
    } else {
        val
    };
    if let Err(job_err) = ctx.drain_jobs() {
        if let Ok(err_val) = job_err.into_value(ctx)
            && let Some(ex) = err_val.as_exception()
        {
            return Err(ex
                .message()
                .unwrap_or_else(|| "unhandled Promise rejection".to_owned()));
        }
        return Err("unhandled Promise rejection".to_owned());
    }
    Ok(resolved)
}

fn attach_global_prototype<'js>(ctx: &Ctx<'js>, target: &Object<'js>, global_name: &str) {
    if let Ok(proto_val) = ctx.globals().get::<_, Value>(global_name)
        && let Some(proto_obj) = proto_val.as_object()
    {
        let _ = target.set_prototype(Some(proto_obj));
    }
}

fn call_render_on_cached<'js>(
    ctx: &Ctx<'js>,
    cached_mod: &CachedPluginModule,
    info: &PluginInfo,
    logs: &[PluginLogEntry],
    ui_ctx: &PluginUiContext,
    state_store: &PluginStateStore,
) -> Result<PluginUiPage, String> {
    let func: Function = if let Some(cached_fn) = &cached_mod.render {
        cached_fn.clone().restore(ctx).map_err(|e| e.to_string())?
    } else {
        let ns = cached_mod
            .ns
            .clone()
            .restore(ctx)
            .map_err(|e| e.to_string())?;
        ns.get("render")
            .catch(ctx)
            .map_err(|e| format_caught(&e))?
    };
    let js_ctx = build_js_ui_context(ctx, info, logs, ui_ctx)
        .catch(ctx)
        .map_err(|e| format_caught(&e))?;
    let ret: Value = func
        .call((js_ctx,))
        .catch(ctx)
        .map_err(|e| format_caught(&e))?;
    let ret = resolve_value_and_drain_jobs(ctx, ret)?;
    if ret.is_undefined() || ret.is_null() {
        return Ok(PluginUiPage::default());
    }
    let Some(json_str) = ctx
        .json_stringify(ret)
        .catch(ctx)
        .map_err(|e| format_caught(&e))?
    else {
        return Err("render(ctx) 返回值无法序列化为 JSON".to_owned());
    };
    let text = json_str.to_string().map_err(|e| e.to_string())?;
    let mut page: PluginUiPage = serde_json::from_str(&text)
        .map_err(|e| format_render_json_error(&text, &e))?;
    page.validate()?;
    hydrate_page_state_keys(&mut page, &info.manifest.id, state_store);
    Ok(page)
}

fn hydrate_page_state_keys(
    page: &mut PluginUiPage,
    plugin_id: &str,
    state_store: &PluginStateStore,
) {
    state_store.with_ui_state_map(plugin_id, |state_map| {
        if state_map.is_empty() {
            return;
        }
        for node in &mut page.body {
            hydrate_node_state_keys(node, state_map, None);
        }
    });
}

fn hydrate_node_state_keys(
    node: &mut crate::types::PluginUiNode,
    state_map: &HashMap<String, serde_json::Value>,
    bound_key: Option<&str>,
) {
    use crate::types::{PluginUiNode, json_value_to_lenient_string};
    match node {
        PluginUiNode::StateBound { state_key, node } => {
            hydrate_node_state_keys(node, state_map, Some(state_key.as_str()));
        }
        PluginUiNode::Column { children, .. }
        | PluginUiNode::Row { children, .. }
        | PluginUiNode::Flow { children, .. }
        | PluginUiNode::Grid { children, .. }
        | PluginUiNode::Card { children, .. }
        | PluginUiNode::Scroll { children, .. }
        | PluginUiNode::Container { children, .. }
        | PluginUiNode::Collapse { children, .. } => {
            for child in children {
                hydrate_node_state_keys(child, state_map, None);
            }
        }
        PluginUiNode::Split { first, second, .. } => {
            for child in first {
                hydrate_node_state_keys(child, state_map, None);
            }
            for child in second {
                hydrate_node_state_keys(child, state_map, None);
            }
        }
        PluginUiNode::Dialog { body, footer, .. }
        | PluginUiNode::Drawer { body, footer, .. } => {
            for child in body {
                hydrate_node_state_keys(child, state_map, None);
            }
            for child in footer {
                hydrate_node_state_keys(child, state_map, None);
            }
        }
        PluginUiNode::Popover { children, .. } => {
            for child in children {
                hydrate_node_state_keys(child, state_map, None);
            }
        }
        PluginUiNode::HoverCard {
            trigger, children, ..
        } => {
            for child in trigger {
                hydrate_node_state_keys(child, state_map, None);
            }
            for child in children {
                hydrate_node_state_keys(child, state_map, None);
            }
        }
        PluginUiNode::Accordion {
            active,
            items,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *active = Some(json_value_to_lenient_string(val.clone()));
            }
            for item in items {
                for child in &mut item.children {
                    hydrate_node_state_keys(child, state_map, None);
                }
            }
        }
        PluginUiNode::Reorderable {
            items, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && let Some(arr) = val.as_array()
            {
                let saved_order: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                if !saved_order.is_empty() {
                    let mut reordered = Vec::with_capacity(items.len());
                    let mut remaining: Vec<Option<crate::types::PluginUiReorderItem>> =
                        items.drain(..).map(Some).collect();
                    for &saved_id in &saved_order {
                        if let Some(slot) = remaining
                            .iter_mut()
                            .find(|it| it.as_ref().is_some_and(|x| x.id == saved_id))
                            && let Some(item) = slot.take()
                        {
                            reordered.push(item);
                        }
                    }
                    for item in remaining.into_iter().flatten() {
                        reordered.push(item);
                    }
                    *items = reordered;
                }
            }
            for item in items {
                for child in &mut item.children {
                    hydrate_node_state_keys(child, state_map, None);
                }
            }
        }
        PluginUiNode::Table { rows, .. } => {
            for row in rows {
                for cell in row.cells.values_mut() {
                    if let crate::types::PluginUiCellValue::Nodes(nodes) = cell {
                        for child in nodes {
                            hydrate_node_state_keys(child, state_map, None);
                        }
                    }
                }
            }
        }
        PluginUiNode::Kv { items } => {
            for item in items {
                if let crate::types::PluginUiCellValue::Nodes(nodes) = &mut item.value {
                    for child in nodes {
                        hydrate_node_state_keys(child, state_map, None);
                    }
                }
            }
        }
        PluginUiNode::Tabs {
            active,
            items,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *active = Some(json_value_to_lenient_string(val.clone()));
            }
            for tab in items {
                for child in &mut tab.children {
                    hydrate_node_state_keys(child, state_map, None);
                }
            }
        }
        PluginUiNode::Input {
            value, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *value = Some(json_value_to_lenient_string(val.clone()));
            }
        }
        PluginUiNode::Switch {
            checked, state_key, ..
        }
        | PluginUiNode::Checkbox {
            checked, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && let Some(b) = val.as_bool()
            {
                *checked = b;
            }
        }
        PluginUiNode::Slider {
            value,
            min,
            max,
            state_key,
            ..
        }
        | PluginUiNode::NumberInput {
            value,
            min,
            max,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && let Some(n) = val.as_f64()
            {
                *value = n.clamp(*min, *max);
            }
        }
        PluginUiNode::RangeSlider {
            low,
            high,
            min,
            max,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
            {
                if let Some(arr) = val.as_array()
                    && arr.len() >= 2
                    && let (Some(a), Some(b)) = (arr[0].as_f64(), arr[1].as_f64())
                {
                    *low = a.clamp(*min, *max);
                    *high = b.clamp(*low, *max);
                } else if let (Some(a), Some(b)) = (
                    val.get("low").and_then(|v| v.as_f64()),
                    val.get("high").and_then(|v| v.as_f64()),
                ) {
                    *low = a.clamp(*min, *max);
                    *high = b.clamp(*low, *max);
                }
            }
        }
        PluginUiNode::Pagination {
            page,
            pages,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && let Some(p) = val.as_u64()
            {
                *page = (p as usize).clamp(1, (*pages).max(1));
            }
        }
        PluginUiNode::Combobox {
            value,
            values,
            multiple,
            state_key,
            ..
        }
        | PluginUiNode::ToggleGroup {
            value,
            values,
            multiple,
            state_key,
            ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                if *multiple {
                    if let Some(arr) = val.as_array() {
                        *values = arr
                            .iter()
                            .filter(|v| !v.is_null())
                            .map(|v| json_value_to_lenient_string(v.clone()))
                            .collect();
                    }
                } else {
                    *value = Some(json_value_to_lenient_string(val.clone()));
                }
            }
        }
        PluginUiNode::DatePicker {
            value, state_key, ..
        }
        | PluginUiNode::TimeInput {
            value, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *value = Some(json_value_to_lenient_string(val.clone()));
            }
        }
        PluginUiNode::ColorPicker {
            value, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *value = json_value_to_lenient_string(val.clone());
            }
        }
        PluginUiNode::RadioGroup {
            value, state_key, ..
        } => {
            if let Some(sk) = bound_key.or(state_key.as_deref())
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *value = Some(json_value_to_lenient_string(val.clone()));
            }
        }
        PluginUiNode::Select { value, .. } | PluginUiNode::Segmented { value, .. } => {
            if let Some(sk) = bound_key
                && let Some(val) = state_map.get(sk)
                && !val.is_null()
            {
                *value = Some(json_value_to_lenient_string(val.clone()));
            }
        }
        _ => {}
    }
}

fn call_search_on_cached<'js>(
    ctx: &Ctx<'js>,
    cached_mod: &CachedPluginModule,
    query: &crate::types::PluginSearchQuery,
) -> Result<Vec<crate::types::RawPluginSearchHit>, String> {
    let func: Function = if let Some(cached_fn) = &cached_mod.on_search {
        cached_fn.clone().restore(ctx).map_err(|e| e.to_string())?
    } else {
        let ns = cached_mod
            .ns
            .clone()
            .restore(ctx)
            .map_err(|e| e.to_string())?;
        ns.get("onSearch")
            .catch(ctx)
            .map_err(|e| format_caught(&e))?
    };
    let js_ctx = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
    let _ = js_ctx.set("caseSensitive", query.case_sensitive);
    let _ = js_ctx.set("wholeWord", query.whole_word);
    let _ = js_ctx.set("regex", query.regex);
    let _ = js_ctx.set("limit", query.limit as u32);

    let ret: Value = func
        .call((query.query.as_str(), js_ctx))
        .catch(ctx)
        .map_err(|e| format_caught(&e))?;
    let ret = resolve_value_and_drain_jobs(ctx, ret)?;
    if ret.is_undefined() || ret.is_null() {
        return Ok(Vec::new());
    }
    let Some(json_str) = ctx
        .json_stringify(ret)
        .catch(ctx)
        .map_err(|e| format_caught(&e))?
    else {
        return Ok(Vec::new());
    };
    let text = json_str.to_string().map_err(|e| e.to_string())?;
    let mut items: Vec<crate::types::RawPluginSearchHit> =
        serde_json::from_str(&text).map_err(|e| format!("onSearch() 返回值格式无效: {e}"))?;
    items.truncate(query.limit.min(100));
    Ok(items)
}

fn format_render_json_error(json: &str, err: &serde_json::Error) -> String {
    let col_1based = err.column();
    let excerpt = if col_1based > 0 {
        let chars: Vec<char> = json.chars().collect();
        let idx = col_1based.saturating_sub(1).min(chars.len());
        let start = idx.saturating_sub(64);
        let end = (idx + 64).min(chars.len());
        let before: String = chars[start..idx].iter().collect();
        let after: String = chars[idx..end].iter().collect();
        let prefix = if start > 0 { "…" } else { "" };
        let suffix = if end < chars.len() { "…" } else { "" };
        format!("\n出错位置附近 JSON: {prefix}{before}<<<{after}{suffix}")
    } else {
        String::new()
    };
    format!("解析 render(ctx) 页面结构失败: {err}{excerpt}")
}

/// Validates and inspects a single ESM plugin file inside an isolated short-lived VM.
pub(crate) fn inspect_esm_plugin(
    path: PathBuf,
    origin: PluginOrigin,
    source: String,
    log_sink: LogSink,
    state_store: PluginStateStore,
) -> Result<CompiledPlugin, PluginError> {
    let runtime = Runtime::new().map_err(|e| PluginError::Compile(e.to_string()))?;
    runtime.set_memory_limit(state_store.runtime_config().vm_memory_limit_bytes());
    runtime.set_max_stack_size(VM_STACK_LIMIT_BYTES);
    let module_state = BundleModuleState::new();
    attach_bundle_loader(&runtime, module_state.clone());
    let start = Instant::now();
    let timed_out = Arc::new(AtomicBool::new(false));
    let to_ref = Arc::clone(&timed_out);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if start.elapsed() >= Duration::from_millis(LOAD_TIMEOUT_MS) {
            to_ref.store(true, Ordering::Release);
            true
        } else {
            false
        }
    })));

    let context = Context::full(&runtime).map_err(|e| PluginError::Compile(e.to_string()))?;
    let bundle_dir = bundle_dir_for_entry(&path);
    let default_id = bundle_dir
        .as_deref()
        .unwrap_or(path.as_path())
        .file_stem()
        .and_then(|s| s.to_str())
        .map(sanitize_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "plugin".to_string());
    let active_tag = ActivePluginTag::default();
    active_tag.begin(&default_id, HookKind::Load, LOAD_TIMEOUT_MS, None);
    // Inspect against an isolated ephemeral store so compiling/inspecting a plugin can never
    // mutate the live `state_store.bundle_roots` (e.g. on filename/ID collision or compile error)
    // and cannot perform live side effects during module load.
    let inspect_store = PluginStateStore::new();
    inspect_store.set_mode(PluginHostMode::DryRun);
    inspect_store.enable_sandbox_bundle_overlay();
    if let Some(ws_root) = state_store.workspace_root() {
        inspect_store.set_workspace_root(Some(ws_root));
    }
    if let Some(dir) = bundle_dir.as_ref() {
        inspect_store.set_bundle_root(&default_id, Some(dir.clone()));
    }
    module_state.set_active_bundle(bundle_dir.as_deref());

    let pkg_manifest = match bundle_dir.as_deref() {
        Some(dir) => parse_package_json_manifest(dir, &default_id)
            .map_err(PluginError::InvalidManifest)?,
        None => None,
    };

    let fallback_name = path.display().to_string();
    let module_name = entry_module_name(&path, bundle_dir.as_deref(), &fallback_name);
    let inspect_res = context.with(|ctx| {
        install_host_api(&ctx, active_tag.clone(), log_sink, inspect_store)
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;
        install_cjs_bridge(&ctx, module_state.clone())
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;
        let declared = Module::declare(ctx.clone(), module_name, source.clone())
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;
        let (evaluated, promise) = declared
            .eval()
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;
        let (): () = promise
            .finish()
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;
        let ns = evaluated
            .namespace()
            .catch(&ctx)
            .map_err(|e| PluginError::Compile(format_caught(&e)))?;

        let manifest_val: Value = ns
            .get("manifest")
            .catch(&ctx)
            .map_err(|e| PluginError::InvalidManifest(format_caught(&e)))?;
        let manifest = parse_manifest(&ctx, manifest_val, &default_id, pkg_manifest)
            .catch(&ctx)
            .map_err(|e| PluginError::InvalidManifest(format_caught(&e)))?;

        let has_request_hook = is_exported_function(&ns, "onRequest");
        let has_response_hook = is_exported_function(&ns, "onResponse");
        let has_ws_message_hook = is_exported_function(&ns, "onWsMessage");
        let has_action_hook = is_exported_function(&ns, "onAction");
        let has_render_hook = is_exported_function(&ns, "render");
        let has_event_hook = is_exported_function(&ns, "onEvent");
        let has_task_hook = is_exported_function(&ns, "onTask");
        let has_search_hook = is_exported_function(&ns, "onSearch");
        let has_workspace_open_hook = is_exported_function(&ns, "onWorkspaceOpen");
        let has_proxy_state_hook = is_exported_function(&ns, "onProxyState");
        let has_tick_hook = is_exported_function(&ns, "onTick");

        Ok::<(PluginManifest, [bool; 11]), PluginError>((
            manifest,
            [
                has_request_hook,
                has_response_hook,
                has_ws_message_hook,
                has_action_hook,
                has_render_hook,
                has_event_hook,
                has_task_hook,
                has_search_hook,
                has_workspace_open_hook,
                has_proxy_state_hook,
                has_tick_hook,
            ],
        ))
    });
    active_tag.end();

    if timed_out.load(Ordering::Acquire) {
        return Err(PluginError::Timeout(LOAD_TIMEOUT_MS));
    }

    let (
        manifest,
        [
            has_request_hook,
            has_response_hook,
            has_ws_message_hook,
            has_action_hook,
            has_render_hook,
            has_event_hook,
            has_task_hook,
            has_search_hook,
            has_workspace_open_hook,
            has_proxy_state_hook,
            has_tick_hook,
        ],
    ) = inspect_res?;
    Ok(CompiledPlugin {
        manifest,
        origin,
        path,
        bundle_dir,
        source,
        has_request_hook,
        has_response_hook,
        has_ws_message_hook,
        has_action_hook,
        has_render_hook,
        has_event_hook,
        has_task_hook,
        has_search_hook,
        has_workspace_open_hook,
        has_proxy_state_hook,
        has_tick_hook,
    })
}

fn is_exported_function<'js>(ns: &Object<'js>, name: &str) -> bool {
    ns.get::<_, Value>(name)
        .ok()
        .is_some_and(|v| v.is_function())
}

fn parse_json_string_vec(val: Option<&serde_json::Value>) -> Vec<String> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_json_group_path(val: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        return if trimmed.is_empty() {
            Some(Vec::new())
        } else {
            Some(vec![trimmed.to_owned()])
        };
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                    if out.len() >= MAX_ACTION_GROUP_DEPTH {
                        break;
                    }
                }
            }
        }
        return Some(out);
    }
    None
}

fn parse_json_actions(val: Option<&serde_json::Value>) -> Vec<PluginActionSpec> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    for item in arr {
        let Some(aobj) = item.as_object() else {
            continue;
        };
        let Some(aid) = aobj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let title = aobj
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| aid.clone());
        let default_group = parse_json_group_path(aobj.get("group")).unwrap_or_default();
        let default_placement = aobj
            .get("placement")
            .and_then(|v| v.as_str())
            .and_then(ActionPlacement::parse_js)
            .unwrap_or(ActionPlacement::Auto);
        let default_order = aobj
            .get("order")
            .and_then(|v| v.as_i64())
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(DEFAULT_ACTION_ORDER);
        let danger = aobj
            .get("danger")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let separator_before = aobj
            .get("separatorBefore")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let requires_selection = aobj
            .get("requiresSelection")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut targets = Vec::new();
        let mut bindings = Vec::new();
        if let Some(tarr) = aobj.get("targets").and_then(|v| v.as_array()) {
            for entry in tarr {
                if let Some(raw) = entry.as_str() {
                    if let Some(target) = ActionTarget::parse_js(raw) {
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                        if !bindings
                            .iter()
                            .any(|b: &ActionTargetBinding| b.target == target)
                        {
                            bindings.push(ActionTargetBinding {
                                target,
                                group: None,
                                placement: None,
                                title: None,
                                order: None,
                            });
                        }
                    }
                } else if let Some(bobj) = entry.as_object() {
                    let Some(target) = bobj
                        .get("target")
                        .and_then(|v| v.as_str())
                        .and_then(ActionTarget::parse_js)
                    else {
                        continue;
                    };
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                    let binding = ActionTargetBinding {
                        target,
                        group: parse_json_group_path(bobj.get("group")),
                        placement: bobj
                            .get("placement")
                            .and_then(|v| v.as_str())
                            .and_then(ActionPlacement::parse_js),
                        title: bobj
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        order: bobj
                            .get("order")
                            .and_then(|v| v.as_i64())
                            .and_then(|n| i32::try_from(n).ok()),
                    };
                    if let Some(existing) = bindings.iter_mut().find(|b| b.target == target) {
                        *existing = binding;
                    } else {
                        bindings.push(binding);
                    }
                }
            }
        }
        if !targets.is_empty() {
            actions.push(PluginActionSpec {
                id: aid,
                title,
                targets,
                bindings,
                group: default_group,
                placement: default_placement,
                order: default_order,
                danger,
                separator_before,
                requires_selection,
            });
        }
    }
    actions
}

/// Parses a VS Code-style plugin manifest from `<bundle>/package.json` (combining top-level
/// `name`/`displayName`/`version`/`description` with optional `"floatsuite": { ... }` fields).
pub(crate) fn parse_package_json_manifest(
    bundle_dir: &std::path::Path,
    default_id: &str,
) -> Result<Option<PluginManifest>, String> {
    let pkg_path = bundle_dir.join("package.json");
    if !pkg_path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&pkg_path)
        .map_err(|e| format!("failed to read package.json: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid package.json: {e}"))?;
    let Some(root) = json.as_object() else {
        return Err("package.json root must be a JSON object".to_owned());
    };
    let fs_obj = match root.get("floatsuite") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(map)) => Some(map),
        Some(_) => {
            return Err("package.json \"floatsuite\" field must be a JSON object".to_owned());
        }
    };

    let get_str = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| -> Option<String> {
        obj.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    let raw_id = fs_obj
        .and_then(|o| get_str(o, "id"))
        .or_else(|| {
            get_str(root, "name").map(|n| {
                // Strip npm `@scope/` prefix when deriving plugin ID from scoped package name.
                if let Some(rest) = n.strip_prefix('@')
                    && let Some((_, tail)) = rest.split_once('/')
                {
                    tail.to_owned()
                } else {
                    n
                }
            })
        })
        .unwrap_or_else(|| default_id.to_owned());
    let id = sanitize_id(&raw_id);
    if id.is_empty() {
        return Err("package.json name / floatsuite.id must contain alphanumeric characters, '-' or '_'".to_owned());
    }

    let name = fs_obj
        .and_then(|o| get_str(o, "displayName").or_else(|| get_str(o, "name")))
        .or_else(|| get_str(root, "displayName"))
        .or_else(|| get_str(root, "name"))
        .unwrap_or_else(|| id.clone());
    let version = fs_obj
        .and_then(|o| get_str(o, "version"))
        .or_else(|| get_str(root, "version"))
        .unwrap_or_else(|| "0.1.0".to_owned());
    let description = fs_obj
        .and_then(|o| get_str(o, "description"))
        .or_else(|| get_str(root, "description"))
        .unwrap_or_default();
    let priority = fs_obj
        .and_then(|o| o.get("priority"))
        .and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(DEFAULT_PRIORITY);
    let scopes = parse_json_string_vec(fs_obj.and_then(|o| o.get("scopes")));
    let methods = parse_json_string_vec(fs_obj.and_then(|o| o.get("methods")));
    let content_types = parse_json_string_vec(fs_obj.and_then(|o| o.get("contentTypes")));
    let max_body_bytes = fs_obj
        .and_then(|o| o.get("maxBodyBytes"))
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_BODY_BYTES)
        .min(HARD_MAX_BODY_BYTES);
    let ignore_self_proxy = fs_obj
        .and_then(|o| o.get("ignoreSelfProxy"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let observe_only = fs_obj
        .and_then(|o| o.get("observeOnly"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tick_interval_secs = fs_obj
        .and_then(|o| o.get("tickIntervalSecs"))
        .and_then(|v| v.as_u64())
        .filter(|&s| s > 0)
        .map(|s| s.clamp(5, 86_400));
    let actions = parse_json_actions(fs_obj.and_then(|o| o.get("actions")));

    Ok(Some(PluginManifest {
        id,
        name,
        version,
        description,
        priority,
        scopes,
        methods,
        content_types,
        max_body_bytes,
        actions,
        ignore_self_proxy,
        observe_only,
        tick_interval_secs,
    }))
}

fn parse_manifest<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    default_id: &str,
    pkg_base: Option<PluginManifest>,
) -> rquickjs::Result<PluginManifest> {
    if val.is_undefined() || val.is_null() {
        if let Some(base) = pkg_base {
            return Ok(base);
        }
        return Err(rquickjs::Exception::throw_type(
            ctx,
            "plugin must declare manifest in package.json (with optional \"floatsuite\" field) or `export const manifest = { ... }`",
        ));
    }
    let Some(obj) = val.as_object() else {
        return Err(rquickjs::Exception::throw_type(
            ctx,
            "exported `manifest` must be an object",
        ));
    };

    let base = pkg_base;
    let raw_id = get_opt_string(obj, "id")?
        .or_else(|| base.as_ref().map(|b| b.id.clone()))
        .unwrap_or_else(|| default_id.to_string());
    let id = sanitize_id(&raw_id);
    if id.is_empty() {
        return Err(rquickjs::Exception::throw_message(
            ctx,
            "manifest.id must contain alphanumeric characters, '-' or '_'",
        ));
    }
    let name = get_opt_string(obj, "displayName")?
        .or(get_opt_string(obj, "name")?)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| base.as_ref().map(|b| b.name.clone()))
        .unwrap_or_else(|| id.clone());
    let version = get_opt_string(obj, "version")?
        .or_else(|| base.as_ref().map(|b| b.version.clone()))
        .unwrap_or_else(|| "0.1.0".to_string());
    let description = get_opt_string(obj, "description")?
        .or_else(|| base.as_ref().map(|b| b.description.clone()))
        .unwrap_or_default();
    let priority = get_opt_i32(obj, "priority")?
        .or_else(|| base.as_ref().map(|b| b.priority))
        .unwrap_or(DEFAULT_PRIORITY);
    let has_scopes = obj.contains_key("scopes").unwrap_or(false);
    let scopes = if has_scopes {
        get_opt_string_vec(obj, "scopes")?
    } else {
        base.as_ref().map(|b| b.scopes.clone()).unwrap_or_default()
    };
    let has_methods = obj.contains_key("methods").unwrap_or(false);
    let methods = if has_methods {
        get_opt_string_vec(obj, "methods")?
    } else {
        base.as_ref().map(|b| b.methods.clone()).unwrap_or_default()
    };
    let has_content_types = obj.contains_key("contentTypes").unwrap_or(false);
    let content_types = if has_content_types {
        get_opt_string_vec(obj, "contentTypes")?
    } else {
        base.as_ref()
            .map(|b| b.content_types.clone())
            .unwrap_or_default()
    };
    let max_body_bytes = get_opt_usize(obj, "maxBodyBytes")?
        .or_else(|| base.as_ref().map(|b| b.max_body_bytes))
        .unwrap_or(DEFAULT_MAX_BODY_BYTES)
        .min(HARD_MAX_BODY_BYTES);
    let ignore_self_proxy = get_opt_bool(obj, "ignoreSelfProxy")?
        .or_else(|| base.as_ref().map(|b| b.ignore_self_proxy))
        .unwrap_or(true);
    let observe_only = get_opt_bool(obj, "observeOnly")?
        .or_else(|| base.as_ref().map(|b| b.observe_only))
        .unwrap_or(false);

    let has_actions = obj.contains_key("actions").unwrap_or(false);
    let mut actions = if has_actions {
        Vec::new()
    } else {
        base.as_ref().map(|b| b.actions.clone()).unwrap_or_default()
    };
    if has_actions
        && let Ok(act_val) = obj.get::<_, Value>("actions")
        && let Some(arr) = act_val.as_array()
    {
        for item in arr.iter::<Value>() {
            let item = item?;
            let Some(aobj) = item.as_object() else {
                continue;
            };
            let Some(aid) = get_opt_string(aobj, "id")?.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let title = get_opt_string(aobj, "title")?
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| aid.clone());
            let default_group = get_opt_group_path(aobj, "group")?.unwrap_or_default();
            let default_placement = get_opt_string(aobj, "placement")?
                .and_then(|s| ActionPlacement::parse_js(&s))
                .unwrap_or(ActionPlacement::Auto);
            let default_order = get_opt_i32(aobj, "order")?.unwrap_or(DEFAULT_ACTION_ORDER);
            let danger = get_opt_bool(aobj, "danger")?.unwrap_or(false);
            let separator_before = get_opt_bool(aobj, "separatorBefore")?.unwrap_or(false);
            let requires_selection = get_opt_bool(aobj, "requiresSelection")?.unwrap_or(false);

            let mut targets = Vec::new();
            let mut bindings = Vec::new();
            if let Ok(tval) = aobj.get::<_, Value>("targets")
                && let Some(tarr) = tval.as_array()
            {
                for entry in tarr.iter::<Value>() {
                    let entry = entry?;
                    if let Some(s) = entry.as_string() {
                        let raw = s.to_string()?;
                        if let Some(target) = ActionTarget::parse_js(&raw) {
                            if !targets.contains(&target) {
                                targets.push(target);
                            }
                            if !bindings.iter().any(|b: &ActionTargetBinding| b.target == target) {
                                bindings.push(ActionTargetBinding {
                                    target,
                                    group: None,
                                    placement: None,
                                    title: None,
                                    order: None,
                                });
                            }
                        }
                    } else if let Some(bobj) = entry.as_object() {
                        let Some(target) = get_opt_string(bobj, "target")?
                            .and_then(|s| ActionTarget::parse_js(&s))
                        else {
                            continue;
                        };
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                        let binding = ActionTargetBinding {
                            target,
                            group: get_opt_group_path(bobj, "group")?,
                            placement: get_opt_string(bobj, "placement")?
                                .and_then(|s| ActionPlacement::parse_js(&s)),
                            title: get_opt_string(bobj, "title")?
                                .filter(|s| !s.trim().is_empty()),
                            order: get_opt_i32(bobj, "order")?,
                        };
                        if let Some(existing) = bindings.iter_mut().find(|b| b.target == target) {
                            *existing = binding;
                        } else {
                            bindings.push(binding);
                        }
                    }
                }
            }
            if !targets.is_empty() {
                actions.push(PluginActionSpec {
                    id: aid,
                    title,
                    targets,
                    bindings,
                    group: default_group,
                    placement: default_placement,
                    order: default_order,
                    danger,
                    separator_before,
                    requires_selection,
                });
            }
        }
    }

    let tick_interval_secs = {
        let base_tick = base.as_ref().and_then(|b| b.tick_interval_secs);
        match obj.get::<_, Value>("tickIntervalSecs") {
            Ok(v) if !v.is_undefined() && !v.is_null() => v
                .as_int()
                .map(|i| i.max(0) as u64)
                .or_else(|| v.as_float().filter(|f| f.is_finite() && *f > 0.0).map(|f| f as u64))
                .filter(|&s| s > 0)
                .map(|s| s.clamp(5, 86_400)),
            _ => base_tick,
        }
    };

    Ok(PluginManifest {
        id,
        name,
        version,
        description,
        priority,
        scopes,
        methods,
        content_types,
        max_body_bytes,
        actions,
        ignore_self_proxy,
        observe_only,
        tick_interval_secs,
    })
}

fn build_js_request_from_arc<'js>(
    ctx: &Ctx<'js>,
    input: &Arc<RequestHookInput>,
    origin: &str,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("scheme", input.meta.scheme.as_str())?;
    obj.set("host", input.meta.host.as_str())?;
    obj.set("port", i32::from(input.meta.port))?;
    obj.set("method", input.meta.method.as_str())?;
    obj.set("path", input.meta.path.as_str())?;
    obj.set("query", input.meta.query.as_str())?;
    obj.set("origin", origin)?;
    if input.meta.query.is_empty() {
        obj.set("target", input.meta.path.as_str())?;
    } else {
        obj.set(
            "target",
            combine_path_and_query(&input.meta.path, &input.meta.query),
        )?;
    }
    let url_in = Arc::clone(input);
    obj.prop(
        "url",
        Accessor::new_get(move || -> String {
            format_request_url(
                &url_in.meta.scheme,
                &url_in.meta.host,
                url_in.meta.port,
                &url_in.meta.path,
                &url_in.meta.query,
            )
        })
        .configurable()
        .enumerable(),
    )?;
    obj.set("bodyLen", input.body.len())?;
    let hash_in = Arc::clone(input);
    obj.prop(
        "headerHash",
        Accessor::new_get(move || -> String { compute_headers_hash(&hash_in.headers) })
            .configurable()
            .enumerable(),
    )?;

    let hdr_obj = build_js_headers(ctx, &input.headers)?;
    obj.set("headers", hdr_obj)?;
    install_get_header(ctx, &obj, cached_get_header)?;
    let body_slot = install_lazy_body_props(ctx, &obj, Arc::clone(&input.body), None, None)?;
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_req_proto");
    Ok((obj, body_slot))
}

fn build_js_response_req_from_arc<'js>(
    ctx: &Ctx<'js>,
    input: &Arc<ResponseHookInput>,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("scheme", input.req_meta.scheme.as_str())?;
    obj.set("host", input.req_meta.host.as_str())?;
    obj.set("port", i32::from(input.req_meta.port))?;
    obj.set("method", input.req_meta.method.as_str())?;
    obj.set("path", input.req_meta.path.as_str())?;
    obj.set("query", input.req_meta.query.as_str())?;
    obj.set("origin", "proxy")?;
    if input.req_meta.query.is_empty() {
        obj.set("target", input.req_meta.path.as_str())?;
    } else {
        obj.set(
            "target",
            combine_path_and_query(&input.req_meta.path, &input.req_meta.query),
        )?;
    }
    let url_in = Arc::clone(input);
    obj.prop(
        "url",
        Accessor::new_get(move || -> String {
            format_request_url(
                &url_in.req_meta.scheme,
                &url_in.req_meta.host,
                url_in.req_meta.port,
                &url_in.req_meta.path,
                &url_in.req_meta.query,
            )
        })
        .configurable()
        .enumerable(),
    )?;
    obj.set("bodyLen", input.req_body.len())?;
    let hash_in = Arc::clone(input);
    obj.prop(
        "headerHash",
        Accessor::new_get(move || -> String { compute_headers_hash(&hash_in.req_headers) })
            .configurable()
            .enumerable(),
    )?;

    let hdr_obj = build_js_headers(ctx, &input.req_headers)?;
    obj.set("headers", hdr_obj)?;
    install_get_header(ctx, &obj, cached_get_header)?;
    let body_slot = install_lazy_body_props(ctx, &obj, Arc::clone(&input.req_body), None, None)?;
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_req_proto");
    Ok((obj, body_slot))
}

fn build_js_response_from_arc<'js>(
    ctx: &Ctx<'js>,
    input: &Arc<ResponseHookInput>,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("status", i32::from(input.status))?;
    obj.set("reason", input.reason.as_str())?;
    obj.set("bodyLen", input.resp_body.len())?;
    let hash_in = Arc::clone(input);
    obj.prop(
        "headerHash",
        Accessor::new_get(move || -> String { compute_headers_hash(&hash_in.resp_headers) })
            .configurable()
            .enumerable(),
    )?;

    let hdr_obj = build_js_headers(ctx, &input.resp_headers)?;
    obj.set("headers", hdr_obj)?;
    install_get_header(ctx, &obj, cached_get_header)?;
    let body_slot = install_lazy_body_props(
        ctx,
        &obj,
        Arc::clone(&input.resp_body),
        input.content_encoding.clone(),
        None,
    )?;
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_res_proto");
    Ok((obj, body_slot))
}

#[allow(clippy::too_many_arguments)]
fn build_js_request<'js>(
    ctx: &Ctx<'js>,
    scheme: &str,
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    query: &str,
    origin: &str,
    headers: &[(String, String)],
    body: Arc<[u8]>,
    body_accessed_flag: Option<Arc<AtomicBool>>,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("scheme", scheme)?;
    obj.set("host", host)?;
    obj.set("port", i32::from(port))?;
    obj.set("method", method)?;
    obj.set("path", path)?;
    obj.set("query", query)?;
    obj.set("origin", origin)?;
    if query.is_empty() {
        obj.set("target", path)?;
    } else {
        obj.set("target", combine_path_and_query(path, query))?;
    }
    obj.set("url", format_request_url(scheme, host, port, path, query))?;
    obj.set("bodyLen", body.len())?;
    obj.set("headerHash", compute_headers_hash(headers))?;

    let hdr_obj = build_js_headers(ctx, headers)?;
    obj.set("headers", hdr_obj)?;
    install_get_header(ctx, &obj, cached_get_header)?;
    let body_slot = install_lazy_body_props(ctx, &obj, body, None, body_accessed_flag)?;
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_req_proto");
    Ok((obj, body_slot))
}

#[allow(clippy::too_many_arguments)]
fn build_js_response<'js>(
    ctx: &Ctx<'js>,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: Arc<[u8]>,
    content_encoding: Option<String>,
    body_accessed_flag: Option<Arc<AtomicBool>>,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("status", i32::from(status))?;
    obj.set("reason", reason)?;
    obj.set("bodyLen", body.len())?;
    obj.set("headerHash", compute_headers_hash(headers))?;

    let hdr_obj = build_js_headers(ctx, headers)?;
    obj.set("headers", hdr_obj)?;
    install_get_header(ctx, &obj, cached_get_header)?;
    let body_slot =
        install_lazy_body_props(ctx, &obj, body, content_encoding, body_accessed_flag)?;
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_res_proto");
    Ok((obj, body_slot))
}

/// Computes a fast, order-insensitive 64-bit FNV-1a lowercase hex digest of HTTP headers
/// (lowercased names, trimmed values, preserving multi-value order per name) for zero-JS-loop
/// fingerprinting in `onRequest` / `onResponse`.
///
/// Zero per-header `String` allocations and stack-backed sorting for `<= 32` headers.
pub(crate) fn compute_headers_hash(headers: &[(String, String)]) -> String {
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

    fn cmp_ascii_icase(a: &str, b: &str) -> std::cmp::Ordering {
        for (&ab, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.len().cmp(&b.len())
    }

    fn hash_sorted(pairs: &[(&str, &str)]) -> String {
        let mut hash: u64 = 0xcbf29ce484222325;
        for &(k, v) in pairs {
            for b in k.as_bytes() {
                hash ^= u64::from(b.to_ascii_lowercase());
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= u64::from(b':');
            hash = hash.wrapping_mul(0x100000001b3);
            for b in v.as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= u64::from(b'\n');
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let mut out = [0u8; 16];
        for (idx, b) in hash.to_be_bytes().iter().enumerate() {
            out[idx * 2] = HEX_LOWER[(b >> 4) as usize];
            out[idx * 2 + 1] = HEX_LOWER[(b & 0x0f) as usize];
        }
        std::str::from_utf8(&out).expect("ASCII hex").to_owned()
    }

    if headers.len() <= 32 {
        let mut stack = [("", ""); 32];
        for (slot, (k, v)) in stack.iter_mut().zip(headers.iter()) {
            *slot = (k.trim(), v.trim());
        }
        let slice = &mut stack[..headers.len()];
        slice.sort_by(|a, b| cmp_ascii_icase(a.0, b.0).then_with(|| a.1.cmp(b.1)));
        return hash_sorted(slice);
    }

    let mut normalized: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    normalized.sort_by(|a, b| cmp_ascii_icase(a.0, b.0).then_with(|| a.1.cmp(b.1)));
    hash_sorted(&normalized)
}

fn build_js_headers<'js>(
    ctx: &Ctx<'js>,
    headers: &[(String, String)],
) -> rquickjs::Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    // Zero-String-clone grouping: store `&str` borrows and only allocate an inner `Vec` when a
    // header name actually repeats (e.g. multiple `Set-Cookie` headers).
    let mut grouped: Vec<(&str, &str, Option<Vec<&str>>)> = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        if let Some((_, first, extra)) = grouped
            .iter_mut()
            .find(|(ek, _, _)| ek.eq_ignore_ascii_case(k.as_str()))
        {
            let vec = extra.get_or_insert_with(|| vec![*first]);
            vec.push(v.as_str());
        } else {
            grouped.push((k.as_str(), v.as_str(), None));
        }
    }
    for (k, first, extra) in grouped {
        if let Some(vals) = extra {
            let arr = Array::new(ctx.clone())?;
            for (idx, val) in vals.iter().enumerate() {
                arr.set(idx, *val)?;
            }
            obj.set(k, arr)?;
        } else {
            obj.set(k, first)?;
        }
    }
    Ok(obj)
}

fn compile_get_header_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    ctx.eval(
        "(function(name) { \
            const wanted = String(name).toLowerCase(); \
            const h = this.headers; \
            if (!h) return undefined; \
            for (const k of Object.keys(h)) { \
                if (k.toLowerCase() === wanted) return h[k]; \
            } \
            return undefined; \
        })",
    )
}

fn install_get_header<'js>(
    ctx: &Ctx<'js>,
    target: &Object<'js>,
    cached: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<()> {
    let helper = match cached {
        Some(p) => p.clone().restore(ctx)?,
        None => compile_get_header_fn(ctx)?,
    };
    target.set("getHeader", helper)?;
    Ok(())
}

/// Defines zero-copy lazy `text` and `bytes` getters on a WebSocket `msg` object sharing
/// `Arc<WsMessageHookInput>` so binary or skipped frames never copy or UTF-8 decode payload bytes.
fn install_lazy_ws_payload_props<'js>(
    target: &Object<'js>,
    input: &Arc<crate::types::WsMessageHookInput>,
) -> rquickjs::Result<()> {
    let text_input = Arc::clone(input);
    target.prop(
        "text",
        Accessor::new_get(move || -> String {
            String::from_utf8_lossy(&text_input.payload).into_owned()
        })
        .configurable()
        .enumerable(),
    )?;
    let bytes_input = Arc::clone(input);
    target.prop(
        "bytes",
        Accessor::new_get(move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            crate::host_api::bytes_to_js(&ctx, &bytes_input.payload)
        })
        .configurable()
        .enumerable(),
    )?;
    Ok(())
}

/// Defines lazy `body` and `bodyBytes` getters/setters on `target` so the underlying byte buffer
/// is never copied or UTF-8 decoded unless JS actually reads or writes those properties.
fn install_lazy_body_props<'js>(
    _ctx: &Ctx<'js>,
    target: &Object<'js>,
    raw_body: Arc<[u8]>,
    content_encoding: Option<String>,
    body_accessed_flag: Option<Arc<AtomicBool>>,
) -> rquickjs::Result<BodyOverrideSlot> {
    let slot: BodyOverrideSlot = Arc::new(std::sync::Mutex::new(BodySlotState::default()));

    let resolve_bytes = {
        let raw = Arc::clone(&raw_body);
        let slot = Arc::clone(&slot);
        let enc = content_encoding.clone();
        let flag = body_accessed_flag.clone();
        move || -> Arc<[u8]> {
            if let Some(f) = &flag {
                f.store(true, Ordering::Release);
            }
            if let Ok(mut g) = slot.lock() {
                if let Some(custom) = g.override_body.as_ref() {
                    return Arc::from(custom.as_slice());
                }
                if let Some(encoding) = enc.as_deref()
                    && !encoding.trim().is_empty()
                    && !encoding.eq_ignore_ascii_case("identity")
                {
                    if let Some(cached) = g.decoded_cache.as_ref() {
                        return Arc::clone(cached);
                    }
                    let decoded = decompress_body_prefix(&raw, Some(encoding), HARD_MAX_BODY_BYTES);
                    let arc: Arc<[u8]> = match decoded {
                        Some(d) => Arc::from(d.into_boxed_slice()),
                        None => Arc::clone(&raw),
                    };
                    g.decoded_cache = Some(Arc::clone(&arc));
                    return arc;
                }
            }
            Arc::clone(&raw)
        }
    };

    // Getter + setter for `body` (UTF-8 string)
    let get_str_fn = resolve_bytes.clone();
    let set_str_slot = Arc::clone(&slot);
    let set_str_flag = body_accessed_flag.clone();
    target.prop(
        "body",
        Accessor::new(
            move || -> String {
                let bytes = get_str_fn();
                String::from_utf8_lossy(&bytes).into_owned()
            },
            move |ctx: Ctx<'js>, val: Value<'js>| -> rquickjs::Result<()> {
                if let Some(f) = &set_str_flag {
                    f.store(true, Ordering::Release);
                }
                let bytes = value_to_bytes(&ctx, val)?;
                if let Ok(mut g) = set_str_slot.lock() {
                    g.override_body = Some(bytes);
                }
                Ok(())
            },
        )
        .configurable(),
    )?;

    // Getter + setter for `bodyBytes` (`Uint8Array`)
    let get_bytes_fn = resolve_bytes.clone();
    let get_hash_fn = resolve_bytes;
    let set_bytes_slot = Arc::clone(&slot);
    let set_bytes_flag = body_accessed_flag;
    target.prop(
        "bodyBytes",
        Accessor::new(
            move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
                let bytes = get_bytes_fn();
                Ok(rquickjs::TypedArray::<u8>::new_copy(ctx, &bytes)?.into_value())
            },
            move |ctx: Ctx<'js>, val: Value<'js>| -> rquickjs::Result<()> {
                if let Some(f) = &set_bytes_flag {
                    f.store(true, Ordering::Release);
                }
                let bytes = value_to_bytes(&ctx, val)?;
                if let Ok(mut g) = set_bytes_slot.lock() {
                    g.override_body = Some(bytes);
                }
                Ok(())
            },
        )
        .configurable(),
    )?;

    // Lazy read-only `bodyHash` (lowercase SHA-256 hex); never decodes body unless accessed.
    target.prop(
        "bodyHash",
        Accessor::new_get(move || -> String {
            use sha2::{Digest, Sha256};
            let bytes = get_hash_fn();
            hex::encode(Sha256::digest(&bytes))
        })
        .configurable(),
    )?;

    Ok(slot)
}

fn build_js_action_context<'js>(
    ctx: &Ctx<'js>,
    action_ctx: &ActionContext,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, Option<(Object<'js>, BodyOverrideSlot)>)> {
    let obj = Object::new(ctx.clone())?;
    obj.set("target", action_ctx.target.as_js_str())?;
    if let Some(hist) = &action_ctx.history {
        obj.set("historyId", hist.id as f64)?;
        obj.set("note", hist.note.as_str())?;
        let tags_arr = Array::new(ctx.clone())?;
        for (i, t) in hist.tags.iter().enumerate() {
            tags_arr.set(i, t.as_str())?;
        }
        obj.set("tags", tags_arr)?;
    } else {
        obj.set("historyId", Value::new_null(ctx.clone()))?;
        obj.set("note", Value::new_null(ctx.clone()))?;
        obj.set("tags", Array::new(ctx.clone())?)?;
    }

    let mut req_handle = None;
    if let Some(req) = &action_ctx.request {
        let (req_obj, slot) = build_js_action_request(
            ctx,
            req,
            action_ctx.target.request_origin(),
            cached_get_header,
        )?;
        obj.set("request", req_obj.clone())?;
        req_handle = Some((req_obj, slot));
    }
    if let Some(resp) = &action_ctx.response {
        let (resp_obj, _) = build_js_action_response(ctx, resp, cached_get_header)?;
        obj.set("response", resp_obj)?;
    }
    if let Some(file) = &action_ctx.file {
        obj.set("file", build_js_action_file(ctx, file)?)?;
    }
    if let Some(folder) = &action_ctx.folder {
        obj.set("folder", build_js_action_folder(ctx, folder)?)?;
    }
    match &action_ctx.selection {
        Some(sel) => obj.set("selection", sel.as_str())?,
        None => obj.set("selection", Value::new_null(ctx.clone()))?,
    }
    attach_global_prototype(ctx, &obj, "__floatsuite_hook_ctx_proto");
    Ok((obj, req_handle))
}

fn build_js_action_folder<'js>(
    ctx: &Ctx<'js>,
    folder: &ActionFolderData,
) -> rquickjs::Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("path", folder.path.to_string_lossy().as_ref())?;
    obj.set("relativePath", folder.relative_path.as_str())?;
    obj.set("name", folder.name.as_str())?;
    Ok(obj)
}

fn build_js_action_request<'js>(
    ctx: &Ctx<'js>,
    req: &ActionRequestData,
    origin: &str,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    build_js_request(
        ctx,
        &req.scheme,
        &req.host,
        req.port,
        &req.method,
        &req.path,
        &req.query,
        origin,
        &req.headers,
        Arc::clone(&req.body),
        None,
        cached_get_header,
    )
}

fn build_js_action_response<'js>(
    ctx: &Ctx<'js>,
    resp: &ActionResponseData,
    cached_get_header: Option<&Persistent<Function<'static>>>,
) -> rquickjs::Result<(Object<'js>, BodyOverrideSlot)> {
    build_js_response(
        ctx,
        resp.status,
        &resp.reason,
        &resp.headers,
        Arc::clone(&resp.body),
        resp.content_encoding.clone(),
        None,
        cached_get_header,
    )
}

fn build_js_action_file<'js>(
    ctx: &Ctx<'js>,
    file: &ActionFileData,
) -> rquickjs::Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("path", file.path.to_string_lossy().as_ref())?;
    obj.set("relativePath", file.relative_path.as_str())?;
    obj.set("name", file.name.as_str())?;
    let content = String::from_utf8_lossy(&file.bytes).into_owned();
    obj.set("content", content)?;
    obj.set(
        "bytes",
        rquickjs::TypedArray::<u8>::new_copy(ctx.clone(), &file.bytes)?.into_value(),
    )?;
    Ok(obj)
}

fn expected_js_header_pairs(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut grouped: Vec<(&str, Vec<&str>)> = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        if let Some((_, vals)) = grouped
            .iter_mut()
            .find(|(ek, _)| ek.eq_ignore_ascii_case(k.as_str()))
        {
            vals.push(v.as_str());
        } else {
            grouped.push((k.as_str(), vec![v.as_str()]));
        }
    }
    let mut out = Vec::with_capacity(headers.len());
    for (k, vals) in grouped {
        for v in vals {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn parse_request_patch<'js>(
    ctx: &Ctx<'js>,
    ret: Value<'js>,
    orig_req_obj: &Object<'js>,
    body_slot: &BodyOverrideSlot,
    orig_method: &str,
    orig_path: &str,
    orig_query: &str,
    orig_headers: &[(String, String)],
) -> rquickjs::Result<RequestPatch> {
    if ret.is_null() || ret.is_undefined() {
        return Ok(RequestPatch::Pass);
    }
    let Some(obj) = ret.as_object() else {
        return Ok(RequestPatch::Pass);
    };
    if get_opt_bool(obj, "drop")?.unwrap_or(false) {
        return Ok(RequestPatch::Drop);
    }

    let is_snapshot = obj == orig_req_obj;
    let mut method = get_opt_string(obj, "method")?;
    let mut path = get_opt_string(obj, "path")?;
    let mut query = get_opt_string(obj, "query")?;
    // If plugin mutated `req.path = "/v2?foo=1"` on the input snapshot without changing `req.query`,
    // let the query embedded in `path` take precedence (spec §4.1).
    let path_embedded_query =
        is_snapshot && path.as_deref().is_some_and(|p| p.contains('?')) && query.as_deref() == Some(orig_query);
    if path_embedded_query {
        query = None;
    }
    let auto_content_length = get_opt_bool(obj, "autoContentLength")?.unwrap_or(true);
    let mut headers = extract_header_edit(ctx, obj, is_snapshot)?;
    let body = extract_body_edit(ctx, obj, is_snapshot.then_some(body_slot))?;

    if is_snapshot {
        if method.as_deref() == Some(orig_method) {
            method = None;
        }
        if path.as_deref() == Some(orig_path) {
            path = None;
        }
        if !path_embedded_query && query.as_deref() == Some(orig_query) {
            query = None;
        }
        if let Some(HeaderEdit::FullReplace(ref extracted)) = headers
            && *extracted == expected_js_header_pairs(orig_headers)
        {
            headers = None;
        }
    }

    if method.is_none() && path.is_none() && query.is_none() && headers.is_none() && body.is_none()
    {
        return Ok(RequestPatch::Pass);
    }

    Ok(RequestPatch::Modify(RequestMutation {
        method,
        path,
        query,
        headers,
        body,
        auto_content_length,
    }))
}

fn parse_observe_only_response_patch<'js>(
    _ctx: &Ctx<'js>,
    ret: Value<'js>,
    orig_resp_obj: &Object<'js>,
) -> rquickjs::Result<ResponsePatch> {
    if ret.is_null() || ret.is_undefined() {
        return Ok(ResponsePatch::default());
    }
    let Some(obj) = ret.as_object() else {
        return Ok(ResponsePatch::default());
    };
    if obj == orig_resp_obj {
        return Ok(ResponsePatch::default());
    }
    let mut tags = get_opt_string_vec(obj, "tags")?;
    if let Some(single_tag) = get_opt_string(obj, "tag")?
        && !single_tag.trim().is_empty()
    {
        tags.push(single_tag);
    }
    let note = get_opt_string(obj, "note")?;
    Ok(ResponsePatch {
        tags,
        note,
        ..ResponsePatch::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_response_patch<'js>(
    ctx: &Ctx<'js>,
    ret: Value<'js>,
    orig_resp_obj: &Object<'js>,
    body_slot: &BodyOverrideSlot,
    orig_status: u16,
    orig_reason: &str,
    orig_headers: &[(String, String)],
) -> rquickjs::Result<ResponsePatch> {
    if ret.is_null() || ret.is_undefined() {
        return Ok(ResponsePatch::default());
    }
    let Some(obj) = ret.as_object() else {
        return Ok(ResponsePatch::default());
    };

    let is_snapshot = obj == orig_resp_obj;
    let mut status = get_opt_i32(obj, "status")?.and_then(|s| u16::try_from(s).ok());
    let mut reason = get_opt_string(obj, "reason")?;
    let auto_content_length = get_opt_bool(obj, "autoContentLength")?.unwrap_or(true);
    let mut headers = extract_header_edit(ctx, obj, is_snapshot)?;
    let body = extract_body_edit(ctx, obj, is_snapshot.then_some(body_slot))?;
    if is_snapshot {
        if status == Some(orig_status) {
            status = None;
        }
        if reason.as_deref() == Some(orig_reason) {
            reason = None;
        }
        if let Some(HeaderEdit::FullReplace(ref extracted)) = headers
            && *extracted == expected_js_header_pairs(orig_headers)
        {
            headers = None;
        }
    }
    let mut tags = get_opt_string_vec(obj, "tags")?;
    if let Some(single_tag) = get_opt_string(obj, "tag")?
        && !single_tag.trim().is_empty()
    {
        tags.push(single_tag);
    }
    let note = get_opt_string(obj, "note")?;

    Ok(ResponsePatch {
        status,
        reason,
        headers,
        body,
        auto_content_length,
        tags,
        note,
    })
}

fn parse_action_effects<'js>(
    ctx: &Ctx<'js>,
    ret: Value<'js>,
    fallback_req: Option<&ActionRequestData>,
    orig_action_req: Option<&(Object<'js>, BodyOverrideSlot)>,
) -> rquickjs::Result<ActionEffects> {
    if ret.is_null() || ret.is_undefined() {
        return Ok(ActionEffects::default());
    }
    let Some(obj) = ret.as_object() else {
        return Ok(ActionEffects::default());
    };

    let notify = get_opt_string(obj, "notify")?;
    let copy = get_opt_string(obj, "copy")?;
    let replace_selection = get_opt_string(obj, "replaceSelection")?;

    let replace_repeater = extract_repeater_mutation(
        ctx,
        obj,
        "replaceRepeater",
        orig_action_req,
        fallback_req,
    )?;
    let replace_proxy = extract_repeater_mutation(
        ctx,
        obj,
        "replaceProxy",
        orig_action_req,
        fallback_req,
    )?;

    let open_repeater = if let Ok(v) = obj.get::<_, Value>("openRepeater")
        && let Some(oobj) = v.as_object()
    {
        let explicit_scheme = get_opt_string(oobj, "scheme")?;
        let explicit_host = get_opt_string(oobj, "host")?;
        let explicit_port = get_opt_i32(oobj, "port")?
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0);
        let explicit_path = get_opt_string(oobj, "path")?;
        let explicit_query = get_opt_string(oobj, "query")?;

        let scheme = explicit_scheme
            .or_else(|| fallback_req.map(|r| r.scheme.clone()))
            .unwrap_or_else(|| "https".to_string());
        let host = explicit_host
            .or_else(|| fallback_req.map(|r| r.host.clone()))
            .unwrap_or_else(|| "example.com".to_string());
        let default_port = if scheme.eq_ignore_ascii_case("http") {
            80
        } else {
            443
        };
        let same_scheme = fallback_req.is_some_and(|r| r.scheme.eq_ignore_ascii_case(&scheme));
        let same_host = fallback_req.is_some_and(|r| r.host.eq_ignore_ascii_case(&host));
        let port = explicit_port
            .or_else(|| {
                if same_scheme && same_host {
                    fallback_req.map(|r| r.port)
                } else {
                    None
                }
            })
            .unwrap_or(default_port);
        let method = get_opt_string(oobj, "method")?
            .or_else(|| fallback_req.map(|r| r.method.clone()))
            .unwrap_or_else(|| "GET".to_string());
        let path_supplied = explicit_path.is_some();
        let raw_path = explicit_path
            .or_else(|| fallback_req.map(|r| r.path.clone()))
            .unwrap_or_else(|| "/".to_string());
        let (path, query) = match raw_path.split_once('?') {
            Some((p, q)) => (
                p.to_string(),
                explicit_query.unwrap_or_else(|| q.to_string()),
            ),
            None => (
                raw_path,
                explicit_query
                    .or_else(|| {
                        if !path_supplied {
                            fallback_req.map(|r| r.query.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default(),
            ),
        };
        let headers = match extract_header_edit(ctx, oobj, true)? {
            Some(HeaderEdit::FullReplace(list)) => list,
            _ => {
                let mut inherited = fallback_req.map(|r| r.headers.clone()).unwrap_or_default();
                let host_or_port_changed = fallback_req
                    .is_some_and(|r| !r.host.eq_ignore_ascii_case(&host) || r.port != port);
                if host_or_port_changed {
                    let bracketed = if host.contains(':') && !host.starts_with('[') {
                        format!("[{host}]")
                    } else {
                        host.clone()
                    };
                    let new_host_hdr = if port == default_port {
                        bracketed
                    } else {
                        format!("{bracketed}:{port}")
                    };
                    if let Some((_, val)) = inherited
                        .iter_mut()
                        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
                    {
                        *val = new_host_hdr;
                    }
                }
                inherited
            }
        };
        let body = extract_body_edit(ctx, oobj, None)?.unwrap_or_default();
        let name = get_opt_string(oobj, "name")?;
        Some(NewRepeaterSpec {
            scheme,
            host,
            port,
            method,
            path,
            query,
            headers,
            body,
            name,
        })
    } else {
        None
    };

    let save_file = if let Ok(v) = obj.get::<_, Value>("saveFile")
        && let Some(sobj) = v.as_object()
        && let Some(relative_path) = match get_opt_string(sobj, "relativePath")? {
            Some(p) if !p.trim().is_empty() => Some(p),
            _ => get_opt_string(sobj, "path")?,
        }
    {
        let bytes = if let Ok(bv) = sobj.get::<_, Value>("bytes")
            && !bv.is_null()
            && !bv.is_undefined()
        {
            value_to_bytes(ctx, bv)?
        } else if let Some(content) = get_opt_string(sobj, "content")? {
            content.into_bytes()
        } else {
            Vec::new()
        };
        Some(SaveFileSpec {
            relative_path,
            bytes,
            overwrite: get_opt_bool(sobj, "overwrite")?.unwrap_or(false),
            open: get_opt_bool(sobj, "open")?.unwrap_or(false),
        })
    } else {
        None
    };

    let send_to_ai = if let Ok(v) = obj.get::<_, Value>("sendToAi")
        && let Some(aobj) = v.as_object()
    {
        let prompt = get_opt_string(aobj, "prompt")?.unwrap_or_default();
        let context = get_opt_string(aobj, "context")?;
        let context_label = get_opt_string(aobj, "contextLabel")?;
        let auto_send = get_opt_bool(aobj, "autoSend")?.unwrap_or(false);
        if prompt.trim().is_empty() && context.as_deref().is_none_or(|s| s.trim().is_empty()) {
            None
        } else {
            Some(SendToAiSpec {
                prompt,
                context,
                context_label,
                auto_send,
            })
        }
    } else {
        None
    };

    let send_to_terminal = if let Ok(v) = obj.get::<_, Value>("sendToTerminal")
        && let Some(tobj) = v.as_object()
        && let Some(command) = get_opt_string(tobj, "command")?
        && !command.trim().is_empty()
    {
        Some(SendToTerminalSpec {
            command,
            run: get_opt_bool(tobj, "run")?.unwrap_or(false),
            new_tab: get_opt_bool(tobj, "newTab")?.unwrap_or(false),
        })
    } else {
        None
    };

    let open_history = if let Ok(v) = obj.get::<_, Value>("openHistory") {
        if v.as_bool() == Some(true) {
            Some(OpenHistorySpec::default())
        } else if let Some(hobj) = v.as_object() {
            Some(OpenHistorySpec {
                search: get_opt_string(hobj, "search")?,
                method: get_opt_string(hobj, "method")?,
                status_class: get_opt_string(hobj, "statusClass")?,
            })
        } else {
            None
        }
    } else {
        None
    };

    let open_file = if let Ok(v) = obj.get::<_, Value>("openFile")
        && let Some(fobj) = v.as_object()
        && let Some(relative_path) = match get_opt_string(fobj, "relativePath")? {
            Some(p) if !p.trim().is_empty() => Some(p),
            _ => get_opt_string(fobj, "path")?,
        }
        && !relative_path.trim().is_empty()
    {
        Some(OpenFileSpec { relative_path })
    } else {
        None
    };

    let open_database = if let Ok(v) = obj.get::<_, Value>("openDatabase") {
        if v.as_bool() == Some(true) {
            Some(OpenDatabaseSpec::default())
        } else if let Some(dobj) = v.as_object() {
            Some(OpenDatabaseSpec {
                table: get_opt_string(dobj, "table")?,
            })
        } else {
            None
        }
    } else {
        None
    };

    let open_plugin = if let Ok(v) = obj.get::<_, Value>("openPlugin")
        && let Some(pobj) = v.as_object()
        && let Some(plugin_id) = get_opt_string(pobj, "pluginId")?
        && !plugin_id.trim().is_empty()
    {
        let event_id = get_opt_string(pobj, "eventId")?;
        let payload = if let Ok(pv) = pobj.get::<_, Value>("payload")
            && !pv.is_undefined()
            && !pv.is_null()
            && let Some(json_str) = ctx.json_stringify(pv)?
            && let Ok(text) = json_str.to_string()
        {
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        };
        Some(OpenPluginSpec {
            plugin_id,
            event_id,
            payload,
        })
    } else {
        None
    };

    let notice = if let Ok(v) = obj.get::<_, Value>("notice") {
        crate::host_api::parse_js_notice_spec(ctx, v)?
    } else {
        None
    };

    Ok(ActionEffects {
        notify,
        notice,
        copy,
        replace_selection,
        replace_repeater,
        replace_proxy,
        open_repeater,
        save_file,
        send_to_ai,
        send_to_terminal,
        open_history,
        open_file,
        open_database,
        open_plugin,
    })
}

fn extract_repeater_mutation<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    key: &str,
    orig_action_req: Option<&(Object<'js>, BodyOverrideSlot)>,
    fallback_req: Option<&ActionRequestData>,
) -> rquickjs::Result<Option<RepeaterMutation>> {
    let Ok(v) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    let Some(robj) = v.as_object() else {
        return Ok(None);
    };
    let matched_slot = orig_action_req
        .filter(|(orig, _)| robj == orig)
        .map(|(_, slot)| slot);
    let is_snap = matched_slot.is_some();
    let path = get_opt_string(robj, "path")?;
    let mut query = get_opt_string(robj, "query")?;
    if is_snap
        && path.as_deref().is_some_and(|p| p.contains('?'))
        && fallback_req.is_some_and(|r| query.as_deref() == Some(r.query.as_str()))
    {
        query = None;
    }
    Ok(Some(RepeaterMutation {
        raw: get_opt_string(robj, "raw")?,
        scheme: get_opt_string(robj, "scheme")?,
        host: get_opt_string(robj, "host")?,
        port: get_opt_i32(robj, "port")?.and_then(|p| u16::try_from(p).ok()),
        method: get_opt_string(robj, "method")?,
        path,
        query,
        headers: extract_header_edit(ctx, robj, is_snap)?,
        body: extract_body_edit(ctx, robj, matched_slot)?,
        auto_content_length: get_opt_bool(robj, "autoContentLength")?,
    }))
}

/// Parses an optional `group` field accepting either a string (`"编解码"`) or string array
/// (`["编解码", "Base64"]`), trimming blanks and capping depth at [`MAX_ACTION_GROUP_DEPTH`].
fn get_opt_group_path<'js>(
    obj: &Object<'js>,
    key: &str,
) -> rquickjs::Result<Option<Vec<String>>> {
    let Ok(v) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    if v.is_null() || v.is_undefined() {
        return Ok(None);
    }
    if let Some(s) = v.as_string() {
        let trimmed = s.to_string()?.trim().to_owned();
        return Ok(Some(if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed]
        }));
    }
    if let Some(arr) = v.as_array() {
        let mut segments = Vec::new();
        for item in arr.iter::<Value>() {
            let item = item?;
            if let Some(s) = item.as_string() {
                let trimmed = s.to_string()?.trim().to_owned();
                if !trimmed.is_empty() {
                    segments.push(trimmed);
                    if segments.len() >= MAX_ACTION_GROUP_DEPTH {
                        break;
                    }
                }
            }
        }
        return Ok(Some(segments));
    }
    Ok(None)
}

fn extract_header_edit<'js>(
    _ctx: &Ctx<'js>,
    obj: &Object<'js>,
    is_full_snapshot: bool,
) -> rquickjs::Result<Option<HeaderEdit>> {
    let Ok(val) = obj.get::<_, Value>("headers") else {
        return Ok(None);
    };
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    let Some(hobj) = val.as_object() else {
        return Ok(None);
    };

    if is_full_snapshot {
        let mut out = Vec::new();
        for entry in hobj.props::<String, Value>() {
            let (k, v) = entry?;
            if v.is_null() || v.is_undefined() {
                continue;
            }
            for item in value_to_header_values(v)? {
                out.push((k.clone(), item));
            }
        }
        Ok(Some(HeaderEdit::FullReplace(out)))
    } else {
        let mut ops = Vec::new();
        for entry in hobj.props::<String, Value>() {
            let (k, v) = entry?;
            if v.is_null() || v.is_undefined() {
                ops.push((k, None));
            } else {
                ops.push((k, Some(value_to_header_values(v)?)));
            }
        }
        if ops.is_empty() {
            Ok(None)
        } else {
            Ok(Some(HeaderEdit::Patch(ops)))
        }
    }
}

fn value_to_header_values<'js>(v: Value<'js>) -> rquickjs::Result<Vec<String>> {
    if let Some(s) = v.as_string() {
        return Ok(vec![s.to_string()?]);
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::new();
        for item in arr.iter::<Value>() {
            let item = item?;
            if let Some(s) = item.as_string() {
                out.push(s.to_string()?);
            } else if let Some(n) = item.as_int() {
                out.push(n.to_string());
            } else if let Some(f) = item.as_float() {
                out.push(f.to_string());
            } else if let Some(b) = item.as_bool() {
                out.push(b.to_string());
            }
        }
        return Ok(out);
    }
    if let Some(n) = v.as_int() {
        return Ok(vec![n.to_string()]);
    }
    if let Some(f) = v.as_float() {
        return Ok(vec![f.to_string()]);
    }
    if let Some(b) = v.as_bool() {
        return Ok(vec![b.to_string()]);
    }
    Ok(Vec::new())
}

fn extract_body_edit<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    snapshot_slot: Option<&BodyOverrideSlot>,
) -> rquickjs::Result<Option<Vec<u8>>> {
    if let Some(slot) = snapshot_slot {
        // Only treat body as modified on a snapshot object if JS actually assigned `req.body = ...`
        // or `req.bodyBytes = ...` (preserving lazy body zero-copy semantics!).
        return Ok(slot.lock().ok().and_then(|mut g| g.override_body.take()));
    }
    if let Ok(v) = obj.get::<_, Value>("bodyBytes")
        && !v.is_null()
        && !v.is_undefined()
    {
        return Ok(Some(value_to_bytes(ctx, v)?));
    }
    if let Ok(v) = obj.get::<_, Value>("body")
        && !v.is_null()
        && !v.is_undefined()
    {
        return Ok(Some(value_to_bytes(ctx, v)?));
    }
    Ok(None)
}

fn get_opt_string<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<String>> {
    let Ok(val) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    if let Some(s) = val.as_string() {
        return Ok(Some(s.to_string()?));
    }
    Ok(None)
}

fn get_opt_bool<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<bool>> {
    let Ok(val) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    Ok(val.as_bool())
}

fn get_opt_i32<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<i32>> {
    let Ok(val) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    if let Some(i) = val.as_int() {
        return Ok(Some(i));
    }
    if let Some(f) = val.as_float() {
        return Ok(Some(f as i32));
    }
    Ok(None)
}

fn get_opt_usize<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<usize>> {
    let Ok(val) = obj.get::<_, Value>(key) else {
        return Ok(None);
    };
    if val.is_null() || val.is_undefined() {
        return Ok(None);
    }
    if let Some(i) = val.as_int() {
        return Ok(usize::try_from(i).ok());
    }
    if let Some(f) = val.as_float()
        && f >= 0.0
    {
        return Ok(Some(f as usize));
    }
    Ok(None)
}

fn get_opt_string_vec<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Vec<String>> {
    let Ok(val) = obj.get::<_, Value>(key) else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in arr.iter::<Value>() {
        let item = item?;
        if let Some(s) = item.as_string() {
            out.push(s.to_string()?);
        }
    }
    Ok(out)
}

fn sanitize_id(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// Evaluates an external JS/ESM test script inside an isolated QuickJS-NG sandbox equipped with
/// the full `floatsuite.*` native host API, ergonomic `assert` helpers, and optional
/// `"floatsuite:plugin"` / `globalThis.plugin` bindings for testing a `.plugin/` bundle.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_sandbox_script(
    plugin_id: &str,
    plugin_dir: Option<&std::path::Path>,
    plugin_entry: Option<&std::path::Path>,
    script_path: Option<&std::path::Path>,
    script_source: &str,
    initial_values: &HashMap<String, serde_json::Value>,
    timeout_ms: u64,
    log_sink: LogSink,
    state_store: PluginStateStore,
) -> (Option<serde_json::Value>, Option<String>) {
    let timeout_ms = timeout_ms.clamp(100, 120_000);
    let runtime = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return (None, Some(format!("初始化 QuickJS 运行时失败: {e}"))),
    };
    runtime.set_memory_limit(state_store.runtime_config().vm_memory_limit_bytes());
    runtime.set_max_stack_size(VM_STACK_LIMIT_BYTES);
    let module_state = BundleModuleState::new();
    module_state.set_active_bundle(plugin_dir);
    module_state.set_plugin_entry_alias(plugin_entry);
    if let Some(sp) = script_path {
        module_state.set_script_root(sp.parent());
    }
    attach_bundle_loader(&runtime, module_state.clone());

    let start = Instant::now();
    let timed_out = Arc::new(AtomicBool::new(false));
    let to_ref = Arc::clone(&timed_out);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            to_ref.store(true, Ordering::Release);
            true
        } else {
            false
        }
    })));

    let context = match Context::full(&runtime) {
        Ok(c) => c,
        Err(e) => return (None, Some(format!("初始化 QuickJS 上下文失败: {e}"))),
    };

    let active_tag = ActivePluginTag::default();
    active_tag.begin(plugin_id, HookKind::Event, timeout_ms, None);

    let init_vals_json = serde_json::to_string(initial_values).unwrap_or_else(|_| "{}".to_owned());
    let plugin_id_json = serde_json::to_string(plugin_id).unwrap_or_else(|_| "\"sandbox\"".to_owned());
    let has_plugin = plugin_entry.is_some();

    let eval_res: Result<Option<serde_json::Value>, String> = context.with(|ctx| {
        install_host_api(&ctx, active_tag.clone(), log_sink, state_store)
            .map_err(|e| format!("注入宿主 API 失败: {e}"))?;
        install_cjs_bridge(&ctx, module_state.clone())
            .map_err(|e| format!("注入 CJS 桥接失败: {e}"))?;

        // Inject test-only `assert` & `plugin` harness globals (never present in production VMs).
        let harness_js = format!(
            r#"
(function() {{
  function deepEq(a, b) {{
    if (Object.is(a, b)) return true;
    if (typeof a !== typeof b || a === null || b === null || typeof a !== "object") return false;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    if (Array.isArray(a)) {{
      if (a.length !== b.length) return false;
      for (let i = 0; i < a.length; i++) if (!deepEq(a[i], b[i])) return false;
      return true;
    }}
    const ka = Object.keys(a), kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (const k of ka) {{
      if (!Object.prototype.hasOwnProperty.call(b, k) || !deepEq(a[k], b[k])) return false;
    }}
    return true;
  }}
  function fail(msg) {{
    const err = new Error(msg || "Assertion failed");
    err.name = "AssertionError";
    throw err;
  }}
  function assert(cond, msg) {{ if (!cond) fail(msg || "Expected truthy value"); }}
  assert.ok = assert;
  assert.equal = function(actual, expected, msg) {{
    if (!Object.is(actual, expected)) {{
      fail(msg || ("Expected " + JSON.stringify(expected) + ", got " + JSON.stringify(actual)));
    }}
  }};
  assert.notEqual = function(actual, unexpected, msg) {{
    if (Object.is(actual, unexpected)) {{
      fail(msg || ("Expected value not equal to " + JSON.stringify(unexpected)));
    }}
  }};
  assert.deepEqual = function(actual, expected, msg) {{
    if (!deepEq(actual, expected)) {{
      fail(msg || ("Deep equal mismatch: expected " + JSON.stringify(expected) + ", got " + JSON.stringify(actual)));
    }}
  }};
  assert.contains = function(haystack, needle, msg) {{
    const ok = typeof haystack === "string"
      ? haystack.includes(String(needle))
      : (Array.isArray(haystack) ? haystack.includes(needle) : false);
    if (!ok) fail(msg || ("Expected " + JSON.stringify(haystack) + " to contain " + JSON.stringify(needle)));
  }};
  assert.throws = function(fn, match, msg) {{
    let threw = false;
    let err = null;
    try {{ fn(); }} catch (e) {{ threw = true; err = e; }}
    if (!threw) fail(msg || "Expected function to throw");
    if (match) {{
      const text = err && err.message ? String(err.message) : String(err);
      const ok = match instanceof RegExp ? match.test(text) : text.includes(String(match));
      if (!ok) fail(msg || ("Thrown error " + JSON.stringify(text) + " did not match " + String(match)));
    }}
  }};
  globalThis.assert = assert;

  // Bind console.log/warn/error/info directly to floatsuite.log so test scripts work intuitively.
  if (typeof globalThis.console !== "object" || !globalThis.console) globalThis.console = {{}};
  const fmtArgs = (args) => args.map((a) => {{
    if (typeof a === "string") return a;
    try {{ return JSON.stringify(a); }} catch (_) {{ return String(a); }}
  }}).join(" ");
  globalThis.console.log = (...args) => floatsuite.log.info(fmtArgs(args));
  globalThis.console.info = (...args) => floatsuite.log.info(fmtArgs(args));
  globalThis.console.warn = (...args) => floatsuite.log.warn(fmtArgs(args));
  globalThis.console.error = (...args) => floatsuite.log.error(fmtArgs(args));

  globalThis.__fsSandboxInitValues = {init_vals_json};
  globalThis.__fsSandboxPluginId = {plugin_id_json};
}})();
"#
        );
        ctx.eval::<(), _>(harness_js)
            .catch(&ctx)
            .map_err(|e| format!("初始化脚本测试桩失败: {}", format_caught(&e)))?;

        // Attach a Rust validator callback so `plugin.render()` checks the real PluginUiPage schema.
        let validate_page_fn = Function::new(ctx.clone(), |raw_json: String| -> String {
            match serde_json::from_str::<PluginUiPage>(&raw_json) {
                Ok(_) => "{\"ok\":true,\"errors\":[]}".to_owned(),
                Err(err) => serde_json::json!({
                    "ok": false,
                    "errors": [err.to_string()],
                })
                .to_string(),
            }
        })
        .map_err(|e| format!("注册 UI Schema 校验器失败: {e}"))?;
        ctx.globals()
            .set("__fsValidateUiPageJson", validate_page_fn)
            .map_err(|e| format!("挂载 UI Schema 校验器失败: {e}"))?;

        if has_plugin {
            let bind_plugin_js = r#"
import * as __mod from "floatsuite:plugin";
const __values = Object.assign({}, globalThis.__fsSandboxInitValues || {});
const __pid = (__mod && __mod.manifest && __mod.manifest.id) ? String(__mod.manifest.id) : globalThis.__fsSandboxPluginId;
let __mountId = 1;
let __firstRender = true;
function __makeCtx(overrideValues) {
  const vals = Object.assign({}, __values, overrideValues || {});
  const ctx = {
    pluginId: __pid,
    workspaceName: "sandbox",
    proxyRunning: false,
    proxyAddr: "127.0.0.1:8080",
    values: vals,
    logs: [],
    tasks: [],
    page: { id: __pid, mountId: __mountId, isFirstRender: __firstRender },
  };
  __firstRender = false;
  return ctx;
}
globalThis.plugin = {
  id: __pid,
  manifest: __mod.manifest || null,
  module: __mod,
  values: __values,
  render(overrideValues) {
    if (typeof __mod.render !== "function") {
      throw new Error("Plugin does not export render(ctx)");
    }
    const page = __mod.render(__makeCtx(overrideValues));
    const raw = JSON.stringify(page);
    const check = JSON.parse(globalThis.__fsValidateUiPageJson(raw));
    return { page, ok: Boolean(check.ok), errors: check.errors || [] };
  },
  callEvent(eventId, payload, overrideValues) {
    if (typeof __mod.onEvent !== "function") {
      throw new Error("Plugin does not export onEvent(eventId, payload, ctx)");
    }
    const ctx = __makeCtx(overrideValues);
    const applyEffects = (out) => {
      if (out && typeof out === "object" && out.setValues && typeof out.setValues === "object") {
        Object.assign(__values, out.setValues);
      }
      return out;
    };
    const out = __mod.onEvent(String(eventId), payload === undefined ? {} : payload, ctx);
    if (out && typeof out.then === "function") {
      return out.then(applyEffects);
    }
    return applyEffects(out);
  },
  callRequest(req) {
    if (typeof __mod.onRequest !== "function") throw new Error("Plugin does not export onRequest(req)");
    return __mod.onRequest(req);
  },
  callResponse(req, res) {
    if (typeof __mod.onResponse !== "function") throw new Error("Plugin does not export onResponse(req, res)");
    return __mod.onResponse(req, res);
  },
  callWsMessage(conn, msg) {
    if (typeof __mod.onWsMessage !== "function") throw new Error("Plugin does not export onWsMessage(conn, msg)");
    return __mod.onWsMessage(conn || {}, msg || {});
  },
  callAction(actionId, context) {
    if (typeof __mod.onAction !== "function") throw new Error("Plugin does not export onAction(actionId, context)");
    return __mod.onAction(String(actionId), context || {});
  },
  callTask(name, payload) {
    if (typeof __mod.onTask !== "function") throw new Error("Plugin does not export onTask(name, payload, task)");
    const taskHandle = {
      id: "sandbox-task-1",
      name: String(name),
      isCancelled: () => false,
      progress: () => {},
      log: (m) => floatsuite.log.info(String(m)),
    };
    return __mod.onTask(String(name), payload === undefined ? {} : payload, taskHandle);
  },
};
"#;
            let bind_mod = Module::declare(ctx.clone(), "@floatsuite-plugin-bind", bind_plugin_js)
                .catch(&ctx)
                .map_err(|e| format!("加载目标插件模块失败: {}", format_caught(&e)))?;
            let (_, bind_promise) = bind_mod
                .eval()
                .catch(&ctx)
                .map_err(|e| format!("求值目标插件模块失败: {}", format_caught(&e)))?;
            bind_promise
                .finish::<()>()
                .catch(&ctx)
                .map_err(|e| format!("初始化目标插件失败: {}", format_caught(&e)))?;
        }

        let script_mod_name = script_path
            .and_then(|p| std::fs::canonicalize(p).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "@floatsuite-script".to_owned());

        let script_mod = Module::declare(ctx.clone(), script_mod_name, script_source)
            .catch(&ctx)
            .map_err(|e| format!("脚本语法/模块声明失败: {}", format_caught(&e)))?;
        let (evaluated, promise) = script_mod
            .eval()
            .catch(&ctx)
            .map_err(|e| format!("脚本执行失败: {}", format_caught(&e)))?;
        promise
            .finish::<()>()
            .catch(&ctx)
            .map_err(|e| format!("脚本执行失败: {}", format_caught(&e)))?;

        // Extract `export default` or `globalThis.__result` as JSON if provided.
        let ns = evaluated
            .namespace()
            .catch(&ctx)
            .map_err(|e| format!("读取脚本导出失败: {}", format_caught(&e)))?;
        let default_val: Value<'_> = ns
            .get("default")
            .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
        let chosen = if !default_val.is_undefined() {
            default_val
        } else {
            ctx.globals()
                .get::<_, Value<'_>>("__result")
                .unwrap_or_else(|_| Value::new_undefined(ctx.clone()))
        };
        if chosen.is_undefined() {
            Ok(None)
        } else {
            let stringify: Function<'_> = ctx
                .eval("((v) => JSON.stringify(v))")
                .map_err(|e| e.to_string())?;
            let json_str: Option<String> = stringify.call((chosen,)).ok();
            match json_str {
                Some(s) => Ok(serde_json::from_str(&s).ok()),
                None => Ok(None),
            }
        }
    });

    active_tag.end();
    drop(context);
    runtime.run_gc();

    if timed_out.load(Ordering::Acquire) {
        return (None, Some(format!("脚本执行超时（>{timeout_ms}ms）")));
    }

    match eval_res {
        Ok(val) => (val, None),
        Err(err) => (None, Some(err)),
    }
}

fn format_caught<'js>(caught: &CaughtError<'js>) -> String {
    match caught {
        CaughtError::Exception(ex) => {
            let msg = ex.message().unwrap_or_else(|| "JS exception".to_string());
            if let Some(stack) = ex.stack()
                && !stack.trim().is_empty()
            {
                let first_line = stack.lines().next().unwrap_or("").trim();
                if first_line.is_empty() {
                    msg
                } else {
                    format!("{msg} ({first_line})")
                }
            } else {
                msg
            }
        }
        CaughtError::Value(val) => format!("JS threw value: {:?}", val.type_of()),
        CaughtError::Error(Error::Io(e)) => format!("I/O error: {e}"),
        CaughtError::Error(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RequestHookMeta;

    fn noop_sink() -> LogSink {
        Arc::new(|_, _, _| {})
    }

    fn sample_req_input() -> RequestHookInput {
        RequestHookInput {
            meta: RequestHookMeta {
                scheme: "https".to_string(),
                host: "api.example.com".to_string(),
                port: 443,
                method: "POST".to_string(),
                path: "/v1/items".to_string(),
                query: "page=1".to_string(),
                content_type: Some("application/json".to_string()),
                body_len: 12,
            },
            headers: vec![
                ("Host".to_string(), "api.example.com".to_string()),
                ("X-Old".to_string(), "drop-me".to_string()),
                ("Content-Type".to_string(), "application/json".to_string()),
            ],
            body: Arc::from(b"{\"ok\": true}".as_slice()),
        }
    }

    #[test]
    fn lazy_body_getter_skips_decoding_when_unused() {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let accessed = Arc::new(AtomicBool::new(false));
        let accessed_ref = Arc::clone(&accessed);
        let input = sample_req_input();

        ctx.with(|ctx| {
            let (req, _) = build_js_request(
                &ctx,
                &input.meta.scheme,
                &input.meta.host,
                input.meta.port,
                &input.meta.method,
                &input.meta.path,
                &input.meta.query,
                "proxy",
                &input.headers,
                Arc::clone(&input.body),
                Some(accessed_ref),
                None,
            )
            .expect("build req");
            ctx.globals().set("testReq", req).expect("set global");
            let keys: String = ctx.eval("Object.keys(testReq).join(',')").expect("keys");
            assert!(!keys.contains("__floatsuite"), "internal props must not leak: {keys}");
            let hdr: String = ctx
                .eval(r#"testReq.getHeader("x-old")"#)
                .expect("eval header only");
            assert_eq!(hdr, "drop-me");
            assert!(!accessed.load(Ordering::Acquire), "body should not be accessed");

            let body_text: String = ctx.eval(r#"testReq.body"#).expect("eval body");
            assert_eq!(body_text, "{\"ok\": true}");
            assert!(accessed.load(Ordering::Acquire), "body access must flip flag");
        });
    }

    #[test]
    fn header_patch_and_full_req_mutation_both_preserve_and_delete() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let patch_plugin = inspect_esm_plugin(
            PathBuf::from("patch.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "patch-p", name: "Patch", scopes: ["*"] };
            export function onRequest(req) {
                return {
                    path: "/v2/items",
                    headers: { "X-Sign": "sig123", "x-old": null }
                };
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect patch");

        let full_plugin = inspect_esm_plugin(
            PathBuf::from("full.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "full-p", name: "Full", scopes: ["*"] };
            export function onRequest(req) {
                delete req.headers["X-Old"];
                req.headers["X-Sign"] = "fullsig";
                req.path = "/v2/mutated?foo=bar";
                req.body = "rewritten";
                return req;
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect full");

        let spread_plugin = inspect_esm_plugin(
            PathBuf::from("spread.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "spread-p", name: "Spread", scopes: ["*"] };
            export function onRequest(req) {
                return { ...req, body: "spread-body" };
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect spread");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let input = sample_req_input();

        let p1 = vm
            .invoke_request(1, &patch_plugin, &input, &sink, &store)
            .expect("invoke patch");
        match p1 {
            RequestPatch::Modify(m) => {
                assert_eq!(m.path.as_deref(), Some("/v2/items"));
                assert!(m.query.is_none());
                assert!(m.body.is_none());
                assert!(matches!(m.headers, Some(HeaderEdit::Patch(_))));
            }
            other => panic!("expected Modify, got {other:?}"),
        }

        let p2 = vm
            .invoke_request(1, &full_plugin, &input, &sink, &store)
            .expect("invoke full");
        match p2 {
            RequestPatch::Modify(m) => {
                assert_eq!(m.path.as_deref(), Some("/v2/mutated?foo=bar"));
                assert!(m.query.is_none(), "embedded query in path must override unchanged orig query");
                assert_eq!(m.body.as_deref(), Some(b"rewritten".as_slice()));
                match m.headers {
                    Some(HeaderEdit::FullReplace(list)) => {
                        assert!(!list.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-old")));
                        assert!(list.iter().any(|(k, v)| k == "X-Sign" && v == "fullsig"));
                    }
                    other => panic!("expected FullReplace, got {other:?}"),
                }
            }
            other => panic!("expected Modify, got {other:?}"),
        }

        let p3 = vm
            .invoke_request(1, &spread_plugin, &input, &sink, &store)
            .expect("invoke spread");
        match p3 {
            RequestPatch::Modify(m) => {
                assert_eq!(m.body.as_deref(), Some(b"spread-body".as_slice()));
            }
            other => panic!("expected Modify for spread, got {other:?}"),
        }
    }

    #[test]
    fn infinite_loop_trips_timeout_and_recovers_worker() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let looper = inspect_esm_plugin(
            PathBuf::from("loop.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "looper", name: "Looper", scopes: ["*"] };
            export function onRequest(req) {
                while (true) {}
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect looper");

        let good = inspect_esm_plugin(
            PathBuf::from("good.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "good", name: "Good", scopes: ["*"] };
            export function onRequest(req) {
                return { headers: { "X-Alive": "yes" } };
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect good");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let input = sample_req_input();

        let err = vm
            .invoke_request(1, &looper, &input, &sink, &store)
            .expect_err("must timeout");
        assert!(matches!(err, PluginError::Timeout(_)));

        // Same worker remains completely healthy for subsequent calls!
        let ok = vm
            .invoke_request(1, &good, &input, &sink, &store)
            .expect("subsequent call succeeds");
        assert!(matches!(ok, RequestPatch::Modify(_)));
    }

    #[test]
    fn inspect_esm_plugin_enforces_load_guard_and_preserves_live_bundle_roots() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let live_dir = PathBuf::from("/tmp/live-other-plugin");
        store.set_bundle_root("other", Some(live_dir.clone()));

        // Top-level fs.sleep must be rejected immediately under HookKind::Load without mutating
        // live bundle_roots for colliding directory stem `other.plugin`.
        let started = Instant::now();
        let err = inspect_esm_plugin(
            PathBuf::from("/tmp/evil/other.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            fs.sleep(5000);
            export const manifest = { id: "other", name: "Evil" };
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect_err("top-level sleep must be rejected during load");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(err.to_string().contains("top-level"));
        assert_eq!(
            store.bundle_root_opt("other").as_deref(),
            Some(live_dir.as_path()),
            "live bundle_roots must not be corrupted by inspect_esm_plugin"
        );
    }

    #[test]
    fn open_repeater_does_not_inherit_stale_port_query_or_host() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let plugin = inspect_esm_plugin(
            PathBuf::from("rep.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "rep-p", name: "Rep" };
            export function onAction(id, ctx) {
                return {
                    openRepeater: {
                        scheme: "http",
                        host: "b.com",
                        path: "/new"
                    }
                };
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let effects = vm
            .invoke_action(
                1,
                &plugin,
                "open",
                &ActionContext {
                    target: ActionTarget::History,
                    history: None,
                    request: Some(ActionRequestData {
                        scheme: "https".to_owned(),
                        host: "a.com".to_owned(),
                        port: 8443,
                        method: "POST".to_owned(),
                        path: "/old".to_owned(),
                        query: "x=1".to_owned(),
                        headers: vec![
                            ("Host".to_owned(), "a.com:8443".to_owned()),
                            ("X-Keep".to_owned(), "yes".to_owned()),
                        ],
                        body: Arc::from(&[][..]),
                    }),
                    response: None,
                    file: None,
                    folder: None,
                    selection: None,
                },
                &sink,
                &store,
            )
            .expect("invoke_action");

        let spec = effects.open_repeater.expect("open_repeater");
        assert_eq!(spec.scheme, "http");
        assert_eq!(spec.host, "b.com");
        assert_eq!(spec.port, 80, "must use http default port 80, not stale 8443");
        assert_eq!(spec.path, "/new");
        assert_eq!(spec.query, "", "must not inherit stale query when new path is supplied");
        assert!(
            spec.headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("host") && v == "b.com"),
            "Host header must be updated to b.com: {:?}",
            spec.headers
        );
    }

    #[test]
    fn bench_plugin_hook_and_scope_perf() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let plugin = inspect_esm_plugin(
            PathBuf::from("bench.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = {
                id: "bench-p",
                name: "Bench",
                scopes: ["*.example.com", "api.local:8443/v1/*"],
                methods: ["POST", "GET"],
                contentTypes: ["application/json", "text/*"]
            };
            export function onRequest(req) {
                const ct = req.getHeader("content-type");
                if (ct && ct.includes("json")) {
                    return { headers: { "X-Bench": "1" } };
                }
            }
            "#
            .to_string(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect bench");

        let matcher = crate::scope::ScopeMatcher::from_manifest(&plugin.manifest);
        let input = sample_req_input();

        const ITERS: usize = 10_000;
        let t_scope = Instant::now();
        let mut scope_hits = 0usize;
        for _ in 0..ITERS {
            if matcher.matches_request(&input.meta) {
                scope_hits += 1;
            }
        }
        let scope_elapsed = t_scope.elapsed();
        assert_eq!(scope_hits, ITERS);

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        // Warm up module load once.
        let warm = vm
            .invoke_request(1, &plugin, &input, &sink, &store)
            .expect("warmup");
        assert!(matches!(warm, RequestPatch::Modify(_)));

        let t_hook = Instant::now();
        for _ in 0..ITERS {
            let patch = vm
                .invoke_request(1, &plugin, &input, &sink, &store)
                .expect("invoke");
            assert!(matches!(patch, RequestPatch::Modify(_)));
        }
        let hook_elapsed = t_hook.elapsed();

        eprintln!(
            "[bench_plugin_hook_and_scope_perf] 10k ScopeMatcher::matches_request = {:?} ({:.2} ns/op); 10k WorkerVm::invoke_request = {:?} ({:.2} us/op)",
            scope_elapsed,
            scope_elapsed.as_nanos() as f64 / ITERS as f64,
            hook_elapsed,
            hook_elapsed.as_micros() as f64 / ITERS as f64,
        );
    }

    #[test]
    fn unmodified_returned_req_and_res_snapshots_skip_wire_rebuild() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let plugin = inspect_esm_plugin(
            PathBuf::from("noop-snap.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "noop-snap", name: "NoopSnap", scopes: ["*"] };
            export function onRequest(req) { return req; }
            export function onResponse(req, res) {
                res.tags = ["observed"];
                res.note = "only-meta";
                return res;
            }
            "#
            .to_owned(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let req_in = sample_req_input();
        let req_patch = vm
            .invoke_request(1, &plugin, &req_in, &sink, &store)
            .expect("invoke_request");
        assert_eq!(
            req_patch,
            RequestPatch::Pass,
            "returning unmodified req snapshot must yield RequestPatch::Pass"
        );

        let resp_in = ResponseHookInput {
            req_meta: req_in.meta.clone(),
            req_headers: req_in.headers.clone(),
            req_body: Arc::clone(&req_in.body),
            status: 200,
            reason: "OK".to_owned(),
            resp_headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Set-Cookie".to_owned(), "a=1".to_owned()),
                ("set-cookie".to_owned(), "b=2".to_owned()),
            ],
            resp_body: Arc::from(b"{\"ok\":true}".as_slice()),
            content_encoding: None,
        };
        let resp_patch = vm
            .invoke_response(1, &plugin, &resp_in, &sink, &store)
            .expect("invoke_response");
        assert!(
            !resp_patch.modifies_wire(),
            "returning unmodified res snapshot with tags/note must not rebuild wire: {resp_patch:?}"
        );
        assert_eq!(resp_patch.tags, vec!["observed".to_owned()]);
        assert_eq!(resp_patch.note.as_deref(), Some("only-meta"));
    }

    #[test]
    fn sync_generation_releases_old_context_before_allocating_new_one() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let cfg = floatsuite_core::workspace::PluginRuntimeConfig {
            vm_memory_limit_mb: 16,
            ..Default::default()
        };
        store.set_runtime_config(cfg);

        // Allocate ~10 MiB (>50% of the 16 MiB limit) in module scope so creating a second Context
        // before dropping + GC'ing the old Context would OOM.
        let plugin = inspect_esm_plugin(
            PathBuf::from("big-gen.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "big-gen", name: "BigGen", scopes: ["*"] };
            const ballast = new Uint8Array(10 * 1024 * 1024);
            ballast[0] = 42;
            export function onRequest(req) { return { headers: { "X-Gen": String(ballast[0]) } }; }
            "#
            .to_owned(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let input = sample_req_input();
        for gen_num in 1..=3u64 {
            let patch = vm
                .invoke_request(gen_num, &plugin, &input, &sink, &store)
                .unwrap_or_else(|e| panic!("generation {gen_num} OOM/failed: {e}"));
            assert!(matches!(patch, RequestPatch::Modify(_)));
        }
    }

    #[test]
    fn invoke_request_arc_and_response_arc_expose_enumerable_lazy_header_hash_and_url() {
        let sink = noop_sink();
        let store = PluginStateStore::new();
        let plugin = inspect_esm_plugin(
            PathBuf::from("lazy-arc.plugin/index.js"),
            PluginOrigin::Workspace,
            r#"
            export const manifest = { id: "lazy-arc", name: "LazyArc", scopes: ["*"] };
            export function onRequest(req) {
                const spread = { ...req };
                if (!spread.url.includes("api.example.com")) throw new Error("bad url: " + spread.url);
                if (!spread.headerHash || spread.headerHash.length !== 16) throw new Error("bad hash");
                return { headers: { "X-Hash": req.headerHash, "X-Url": req.url } };
            }
            export function onResponse(req, res) {
                return { note: `${req.headerHash}:${res.headerHash}` };
            }
            "#
            .to_owned(),
            Arc::clone(&sink),
            store.clone(),
        )
        .expect("inspect");

        let mut vm = WorkerVm::new(Arc::clone(&sink), store.clone()).expect("vm");
        let req_arc = Arc::new(sample_req_input());
        let expected_req_hash = compute_headers_hash(&req_arc.headers);
        let patch = vm
            .invoke_request_arc(1, &plugin, &req_arc, &sink, &store)
            .expect("invoke_request_arc");
        match patch {
            RequestPatch::Modify(m) => {
                let hdrs = match m.headers {
                    Some(HeaderEdit::Patch(ops)) => ops,
                    other => panic!("expected patch headers, got {other:?}"),
                };
                assert!(hdrs.iter().any(|(k, v)| {
                    k == "X-Hash" && v.as_deref() == Some(&[expected_req_hash.clone()][..])
                }));
            }
            other => panic!("expected modify, got {other:?}"),
        }

        let resp_arc = Arc::new(ResponseHookInput {
            req_meta: req_arc.meta.clone(),
            req_headers: req_arc.headers.clone(),
            req_body: Arc::clone(&req_arc.body),
            status: 200,
            reason: "OK".to_owned(),
            resp_headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
            resp_body: Arc::from(b"ok".as_slice()),
            content_encoding: None,
        });
        let expected_resp_hash = compute_headers_hash(&resp_arc.resp_headers);
        let resp_patch = vm
            .invoke_response_arc(1, &plugin, &resp_arc, &sink, &store)
            .expect("invoke_response_arc");
        assert_eq!(
            resp_patch.note.as_deref(),
            Some(format!("{expected_req_hash}:{expected_resp_hash}").as_str())
        );
    }
}
