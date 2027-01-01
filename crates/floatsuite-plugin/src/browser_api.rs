//! Rust-native `floatsuite.browser.*` (and `fs.browser.*`) browser runtime bridge for plugins.
//!
//! - Read-only inspection (`status`, `isAvailable`, `list`) is safe in `render()`.
//! - Headless dynamic page rendering (`fetch` / `render`) uses on-demand **Moli** inside `onTask`
//!   (or bounded `onEvent`/`onAction`) with cooperative cancellation and optional FloatSuite proxy
//!   routing (`proxy: "self"`).
//! - GUI browser launching (`openGui` / `open`) delegates to the host workbench so users can pick
//!   or reuse their installed Chrome / Edge / Brave pre-wired to FloatSuite's proxy.
//! - In `DryRun` mode (`check_plugin`), real subprocesses are never spawned; queued `test_browser`
//!   mocks (`PluginStateStore::pop_dry_run_browser_mock`) are consumed deterministically.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use floatsuite_core::browser::{
    BrowserKind, MoliFetchRequest, MoliFetchResult, normalize_proxy_url_for_browser, run_moli_fetch,
};
use floatsuite_core::browser_cdp::{
    CdpHttpFetchSpec, CdpHttpTransport, ManagedMoliServer, cdp_create_target, cdp_eval_js,
    cdp_fetch_in_page, cdp_list_targets, cdp_navigate, cdp_send_raw_command,
    validate_local_cdp_url,
};
use floatsuite_core::proxy_rules::UpstreamProxyKind;
use rquickjs::function::Opt;
use rquickjs::{Ctx, Function, Object, Result, Value};
use serde_json::{Value as JsonValue, json};

use crate::host_api::{
    ActiveInvocationContext, HookKind, PluginBrowserHostConfig, PluginHostEvent, PluginStateStore,
    throw_err,
};

fn effective_browser_config(state: &PluginStateStore) -> PluginBrowserHostConfig {
    state.browser_config()
}

fn build_status_json(state: &PluginStateStore) -> JsonValue {
    let cfg = effective_browser_config(state);
    let moli = cfg.browsers.iter().find(|b| b.kind == BrowserKind::Moli);
    let moli_available = moli.is_some() || (state.is_dry_run() && state.has_dry_run_browser_mocks());
    let gui_browsers: Vec<JsonValue> = cfg
        .browsers
        .iter()
        .filter(|b| b.supports_gui)
        .map(|b| {
            let is_default = !cfg.preferred_browser.trim().is_empty()
                && b.id.eq_ignore_ascii_case(cfg.preferred_browser.trim());
            json!({
                "id": b.id,
                "name": b.name,
                "path": b.path.display().to_string(),
                "isDefault": is_default,
            })
        })
        .collect();
    let all: Vec<JsonValue> = cfg
        .browsers
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "name": b.name,
                "kind": match b.kind {
                    BrowserKind::Moli => "moli",
                    BrowserKind::Chromium => "chromium",
                },
                "path": b.path.display().to_string(),
                "version": b.version,
                "supportsGui": b.supports_gui,
                "supportsHeadless": b.supports_headless,
                "managed": b.managed,
            })
        })
        .collect();
    json!({
        "moliAvailable": moli_available,
        "moliPath": moli.map(|b| b.path.display().to_string()),
        "moliVersion": moli.and_then(|b| b.version.clone()),
        "preferredBrowser": cfg.preferred_browser,
        "consoleConnected": cfg.active_cdp_url.is_some(),
        "activeCdpUrl": cfg.active_cdp_url,
        "activeTargetId": cfg.active_cdp_target_id,
        "activeTargetTitle": (!cfg.active_cdp_target_title.is_empty()).then_some(cfg.active_cdp_target_title),
        "guiBrowsers": gui_browsers,
        "all": all,
    })
}

fn ensure_browser_session_allowed(
    inv: &ActiveInvocationContext,
    api: &str,
) -> std::result::Result<(), String> {
    match inv.hook_kind() {
        HookKind::Render => Err(format!(
            "{api} cannot be called inside render(); use floatsuite.task.spawn()"
        )),
        HookKind::Search => Err(format!("{api} cannot be called inside onSearch()")),
        HookKind::Load => Err(format!(
            "{api} cannot be called during plugin load; call inside onTask()"
        )),
        HookKind::Request | HookKind::Response | HookKind::WsMessage => Err(format!(
            "{api} cannot be called inside onRequest/onResponse/onWsMessage; use floatsuite.task.spawn()"
        )),
        HookKind::Task | HookKind::Event | HookKind::Action | HookKind::Lifecycle => Ok(()),
    }
}

fn block_on_cdp_val_cancellable<F, T>(
    inv: &ActiveInvocationContext,
    requested_timeout_ms: u64,
    build_fut: impl FnOnce(Duration) -> F,
) -> std::result::Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    let (eff_timeout, _, _) = inv.remaining_timeout_detailed(requested_timeout_ms)?;
    let cancel = inv.cancel_flag();
    let fut = build_fut(eff_timeout);
    crate::net_api::shared_tokio_runtime().block_on(async move {
        let cancel_wait = async {
            loop {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        };
        tokio::select! {
            biased;
            () = cancel_wait => Err("operation cancelled".to_owned()),
            res = tokio::time::timeout(eff_timeout, fut) => match res {
                Ok(val) => Ok(val),
                Err(_) => Err(format!("CDP 操作超时 ({}ms)", eff_timeout.as_millis())),
            }
        }
    })
}

fn block_on_cdp_cancellable<F, T>(
    inv: &ActiveInvocationContext,
    requested_timeout_ms: u64,
    build_fut: impl FnOnce(Duration) -> F,
) -> std::result::Result<T, String>
where
    F: std::future::Future<Output = std::result::Result<T, String>>,
{
    block_on_cdp_val_cancellable(inv, requested_timeout_ms, build_fut)?
}

struct PluginCdpSessionInner {
    cdp_http_url: String,
    target_id: Option<String>,
    ws_url: Option<String>,
    target_title: String,
    managed_moli: Option<ManagedMoliServer>,
    closed: bool,
    dry_run: bool,
    dry_run_url: String,
    mirror_to_console: bool,
}

impl PluginCdpSessionInner {
    fn resolve_ws_url(
        &mut self,
        inv: &ActiveInvocationContext,
    ) -> std::result::Result<(String, String), String> {
        if self.closed {
            return Err("floatsuite.browser.session 已关闭".to_owned());
        }
        if let Some(ws) = self.ws_url.clone() {
            return Ok((ws, self.target_title.clone()));
        }
        let targets = block_on_cdp_cancellable(inv, 4_000, |dur| {
            cdp_list_targets(&self.cdp_http_url, dur)
        })?;
        let chosen = if let Some(tid) = self.target_id.as_deref() {
            targets.into_iter().find(|t| t.id == tid)
        } else {
            targets.into_iter().next()
        };
        let target = match chosen {
            Some(t) => t,
            None => block_on_cdp_cancellable(inv, 5_000, |dur| {
                cdp_create_target(&self.cdp_http_url, "about:blank", dur)
            })?,
        };
        if target.ws_debugger_url.trim().is_empty() {
            return Err("浏览器标签页缺少 webSocketDebuggerUrl".to_owned());
        }
        let ws = target.ws_debugger_url.clone();
        let title = if !target.title.is_empty() {
            target.title.clone()
        } else {
            target.url.clone()
        };
        self.target_id = Some(target.id);
        self.ws_url = Some(ws.clone());
        self.target_title = title.clone();
        Ok((ws, title))
    }
}

fn build_plugin_session_object<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    st: PluginStateStore,
    inner: Arc<Mutex<PluginCdpSessionInner>>,
) -> Result<Object<'js>> {
    let sess_obj = Object::new(ctx.clone())?;

    // session.targets()
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        sess_obj.set(
            "targets",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                ensure_browser_session_allowed(&inv, "browser.session.targets")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (dry_run, dry_url, cdp_url, cur_id) = {
                    let g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    (
                        g.dry_run,
                        g.dry_run_url.clone(),
                        g.cdp_http_url.clone(),
                        g.target_id.clone(),
                    )
                };
                let arr: Vec<JsonValue> = if dry_run {
                    vec![json!({
                        "id": cur_id.unwrap_or_else(|| "dry-run-tab-1".to_owned()),
                        "title": "DryRun Page",
                        "url": dry_url,
                        "isActive": true,
                    })]
                } else {
                    let list = block_on_cdp_cancellable(&inv, 4_000, |dur| {
                        cdp_list_targets(&cdp_url, dur)
                    })
                    .map_err(|e| throw_err(&ctx, e))?;
                    list.into_iter()
                        .map(|t| {
                            let is_active = cur_id.as_deref() == Some(t.id.as_str());
                            json!({
                                "id": t.id,
                                "title": t.title,
                                "url": t.url,
                                "isActive": is_active,
                            })
                        })
                        .collect()
                };
                let text = serde_json::to_string(&arr)
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    // session.useTarget(targetId)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        sess_obj.set(
            "useTarget",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, target_id: String| -> Result<bool> {
                    ensure_browser_session_allowed(&inv, "browser.session.useTarget")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    if g.dry_run {
                        g.target_id = Some(target_id);
                        return Ok(true);
                    }
                    let cdp_url = g.cdp_http_url.clone();
                    let list = block_on_cdp_cancellable(&inv, 4_000, |dur| {
                        cdp_list_targets(&cdp_url, dur)
                    })
                    .map_err(|e| throw_err(&ctx, e))?;
                    if let Some(found) = list.into_iter().find(|t| t.id == target_id) {
                        g.target_id = Some(found.id);
                        g.ws_url = (!found.ws_debugger_url.trim().is_empty())
                            .then_some(found.ws_debugger_url);
                        g.target_title = if !found.title.is_empty() {
                            found.title
                        } else {
                            found.url
                        };
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                },
            )?,
        )?;
    }

    // session.newTab(url?)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        sess_obj.set(
            "newTab",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, url_opt: Opt<String>| -> Result<Value<'js>> {
                    ensure_browser_session_allowed(&inv, "browser.session.newTab")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    let url = url_opt.0.filter(|s| !s.trim().is_empty());
                    let out = if g.dry_run {
                        let u = url.unwrap_or_else(|| "about:blank".to_owned());
                        g.dry_run_url = u.clone();
                        g.target_id = Some("dry-run-tab-new".to_owned());
                        json!({ "id": "dry-run-tab-new", "title": "DryRun Page", "url": u })
                    } else {
                        let cdp_url = g.cdp_http_url.clone();
                        let created = block_on_cdp_cancellable(&inv, 6_000, |dur| {
                            cdp_create_target(
                                &cdp_url,
                                url.as_deref().unwrap_or("about:blank"),
                                dur,
                            )
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                        g.target_id = Some(created.id.clone());
                        g.ws_url = (!created.ws_debugger_url.trim().is_empty())
                            .then_some(created.ws_debugger_url.clone());
                        g.target_title = if !created.title.is_empty() {
                            created.title.clone()
                        } else {
                            created.url.clone()
                        };
                        json!({
                            "id": created.id,
                            "title": created.title,
                            "url": created.url,
                        })
                    };
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // session.goto(url, opts?)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        let st = st.clone();
        sess_obj.set(
            "goto",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      url: String,
                      opts_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    ensure_browser_session_allowed(&inv, "browser.session.goto")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut timeout_ms = 15_000u64;
                    if let Some(v) = opts_val.0
                        && v.is_object()
                        && let Ok(ms) = v.into_object().expect("obj").get::<_, u64>("timeoutMs")
                    {
                        timeout_ms = ms.clamp(1_000, 120_000);
                    }
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    let out = if g.dry_run {
                        g.dry_run_url = url.clone();
                        json!({ "ok": true, "url": url })
                    } else {
                        let (ws, title) =
                            g.resolve_ws_url(&inv).map_err(|e| throw_err(&ctx, e))?;
                        let mirror = g.mirror_to_console;
                        drop(g);
                        let nav = block_on_cdp_val_cancellable(&inv, timeout_ms, |dur| {
                            cdp_navigate(&ws, &url, dur)
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                        if !nav.ok {
                            return Err(throw_err(
                                &ctx,
                                nav.error.unwrap_or_else(|| "页面导航失败".to_owned()),
                            ));
                        }
                        if mirror {
                            let pid = inv.get();
                            st.emit_host_event(PluginHostEvent::BrowserConsoleLog {
                                source_label: format!("插件 · {pid}"),
                                target_title: title,
                                code: format!("session.goto({url})"),
                                result_text: format!("已跳转 → {}", nav.url),
                                ok: true,
                                elapsed_ms: nav.elapsed_ms,
                            });
                        }
                        json!({ "ok": true, "url": nav.url, "title": nav.title })
                    };
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // session.eval(js, opts?)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        let st = st.clone();
        sess_obj.set(
            "eval",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      code: String,
                      opts_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    ensure_browser_session_allowed(&inv, "browser.session.eval")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut await_promise = true;
                    let mut timeout_ms = 20_000u64;
                    if let Some(v) = opts_val.0
                        && v.is_object()
                    {
                        let obj = v.into_object().expect("obj");
                        if let Ok(ap) = obj.get::<_, bool>("awaitPromise") {
                            await_promise = ap;
                        }
                        if let Ok(ms) = obj.get::<_, u64>("timeoutMs") {
                            timeout_ms = ms.clamp(1_000, 120_000);
                        }
                    }
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    let out = if g.dry_run {
                        json!({
                            "ok": true,
                            "value": "dry-run",
                            "valueType": "string",
                            "exception": null,
                            "consoleLogs": [],
                            "dialogs": [],
                            "elapsedMs": 1,
                        })
                    } else {
                        let (ws, title) =
                            g.resolve_ws_url(&inv).map_err(|e| throw_err(&ctx, e))?;
                        let mirror = g.mirror_to_console;
                        drop(g);
                        let res = block_on_cdp_val_cancellable(&inv, timeout_ms, |dur| {
                            cdp_eval_js(&ws, &code, await_promise, dur)
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                        let ok = res.ok && res.exception.is_none();
                        if mirror {
                            let pid = inv.get();
                            st.emit_host_event(PluginHostEvent::BrowserConsoleLog {
                                source_label: format!("插件 · {pid}"),
                                target_title: title,
                                code,
                                result_text: res
                                    .exception
                                    .clone()
                                    .unwrap_or_else(|| res.value_text.clone()),
                                ok,
                                elapsed_ms: res.elapsed_ms,
                            });
                        }
                        let console_logs: Vec<String> = res
                            .console_logs
                            .iter()
                            .map(|c| format!("[{}] {}", c.level, c.text))
                            .collect();
                        let dialogs: Vec<String> = res
                            .dialogs
                            .iter()
                            .map(|d| format!("[{}] {}", d.dialog_type, d.message))
                            .collect();
                        json!({
                            "ok": ok,
                            "value": res.value_text,
                            "valueJson": res.value_json,
                            "valueType": res.value_type,
                            "exception": res.exception,
                            "consoleLogs": console_logs,
                            "dialogs": dialogs,
                            "elapsedMs": res.elapsed_ms,
                        })
                    };
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // session.fetch(url, opts?)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        let st = st.clone();
        sess_obj.set(
            "fetch",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      url: String,
                      opts_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    ensure_browser_session_allowed(&inv, "browser.session.fetch")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut method = "GET".to_owned();
                    let mut headers: Vec<(String, String)> = Vec::new();
                    let mut body: Option<String> = None;
                    let mut pre_script: Option<String> = None;
                    let mut timeout_ms = 25_000u64;
                    let mut transport = CdpHttpTransport::Fetch;
                    if let Some(v) = opts_val.0
                        && v.is_object()
                    {
                        let obj = v.into_object().expect("obj");
                        if let Ok(m) = obj.get::<_, String>("method")
                            && !m.trim().is_empty()
                        {
                            method = m.trim().to_ascii_uppercase();
                        }
                        if let Ok(b) = obj.get::<_, String>("body") {
                            body = Some(b);
                        }
                        if let Ok(p) = obj.get::<_, String>("preScript")
                            && !p.trim().is_empty()
                        {
                            pre_script = Some(p);
                        }
                        if let Ok(tr) = obj.get::<_, String>("transport")
                            && tr.trim().eq_ignore_ascii_case("xhr")
                        {
                            transport = CdpHttpTransport::Xhr;
                        }
                        if let Ok(ms) = obj.get::<_, u64>("timeoutMs") {
                            timeout_ms = ms.clamp(1_000, 120_000);
                        }
                        if let Ok(hval) = obj.get::<_, Value<'js>>("headers")
                            && hval.is_object()
                        {
                            let hobj = hval.into_object().expect("obj");
                            for key in hobj.keys::<String>().flatten() {
                                if let Ok(val) = hobj.get::<_, String>(&key) {
                                    headers.push((key, val));
                                }
                            }
                        }
                    }
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    let out = if g.dry_run {
                        let mock = st.pop_dry_run_browser_mock(&url);
                        match mock {
                            Some(m) => json!({
                                "status": m.status.unwrap_or(200),
                                "statusText": "OK",
                                "headers": {},
                                "body": m.content.or(m.html).unwrap_or_default(),
                                "elapsedMs": 1,
                            }),
                            None => json!({
                                "status": 200,
                                "statusText": "OK",
                                "headers": {},
                                "body": "",
                                "elapsedMs": 1,
                            }),
                        }
                    } else {
                        let (ws, title) =
                            g.resolve_ws_url(&inv).map_err(|e| throw_err(&ctx, e))?;
                        let mirror = g.mirror_to_console;
                        drop(g);
                        let req = CdpHttpFetchSpec {
                            method: method.clone(),
                            url: url.clone(),
                            headers,
                            body,
                            body_base64: None,
                            transport,
                        };
                        let res = block_on_cdp_val_cancellable(&inv, timeout_ms, |dur| {
                            cdp_fetch_in_page(&ws, &req, pre_script.as_deref(), dur)
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                        if !res.ok {
                            return Err(throw_err(
                                &ctx,
                                res.error.unwrap_or_else(|| "浏览器 fetch 失败".to_owned()),
                            ));
                        }
                        if mirror {
                            let pid = inv.get();
                            st.emit_host_event(PluginHostEvent::BrowserConsoleLog {
                                source_label: format!("插件 · {pid}"),
                                target_title: title,
                                code: format!("session.fetch({method} {url})"),
                                result_text: format!(
                                    "HTTP {} {} ({} B, {} ms)",
                                    res.status,
                                    res.status_text,
                                    res.body.len(),
                                    res.elapsed_ms
                                ),
                                ok: res.status > 0 && res.status < 500,
                                elapsed_ms: res.elapsed_ms,
                            });
                        }
                        let mut hdr_map = serde_json::Map::new();
                        for (k, v) in res.headers {
                            hdr_map.insert(k, JsonValue::String(v));
                        }
                        json!({
                            "status": res.status,
                            "statusText": res.status_text,
                            "headers": JsonValue::Object(hdr_map),
                            "body": res.body,
                            "elapsedMs": res.elapsed_ms,
                        })
                    };
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // session.cdp(method, params?)
    {
        let inner = Arc::clone(&inner);
        let inv = inv.clone();
        sess_obj.set(
            "cdp",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      method: String,
                      params_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    ensure_browser_session_allowed(&inv, "browser.session.cdp")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let params = if let Some(v) = params_val.0 {
                        let s = ctx
                            .json_stringify(v)?
                            .and_then(|js| js.to_string().ok())
                            .unwrap_or_else(|| "{}".to_owned());
                        serde_json::from_str::<JsonValue>(&s).unwrap_or_else(|_| json!({}))
                    } else {
                        json!({})
                    };
                    let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.closed {
                        return Err(throw_err(&ctx, "browser.session 已关闭"));
                    }
                    let out = if g.dry_run {
                        json!({ "dryRun": true, "method": method })
                    } else {
                        let (ws, _title) =
                            g.resolve_ws_url(&inv).map_err(|e| throw_err(&ctx, e))?;
                        drop(g);
                        block_on_cdp_cancellable(&inv, 15_000, |dur| {
                            cdp_send_raw_command(&ws, &method, params, dur)
                        })
                        .map_err(|e| throw_err(&ctx, e))?
                    };
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    // session.close()
    {
        let inner = Arc::clone(&inner);
        sess_obj.set(
            "close",
            Function::new(ctx.clone(), move || -> Result<bool> {
                let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                g.closed = true;
                g.managed_moli = None;
                Ok(true)
            })?,
        )?;
    }

    Ok(sess_obj)
}

fn result_to_json(res: MoliFetchResult) -> JsonValue {
    let headers: Vec<JsonValue> = res
        .headers
        .into_iter()
        .map(|(n, v)| json!({ "name": n, "value": v }))
        .collect();
    json!({
        "ok": res.ok,
        "engine": res.engine,
        "format": res.format,
        "status": res.status,
        "finalUrl": res.final_url,
        "title": res.title,
        "content": res.content,
        "html": res.html,
        "headers": headers,
        "network": res.network,
        "screenshotBase64": res.screenshot_base64,
        "elapsedMs": res.elapsed_ms,
        "error": res.error,
    })
}

fn execute_browser_fetch(
    url: String,
    opts: &JsonValue,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> std::result::Result<JsonValue, String> {
    let hook = inv.hook_kind();
    match hook {
        HookKind::Render => {
            return Err(
                "floatsuite.browser.fetch cannot be called inside render(); use floatsuite.task.spawn()"
                    .to_owned(),
            );
        }
        HookKind::Search => {
            return Err("floatsuite.browser.fetch cannot be called inside onSearch()".to_owned());
        }
        HookKind::Load => {
            return Err(
                "floatsuite.browser.fetch cannot be called during plugin load; call inside onTask()"
                    .to_owned(),
            );
        }
        HookKind::Request | HookKind::Response | HookKind::WsMessage => {
            return Err(
                "floatsuite.browser.fetch cannot be called inside onRequest/onResponse/onWsMessage; use floatsuite.task.spawn()"
                    .to_owned(),
            );
        }
        HookKind::Task | HookKind::Event | HookKind::Action | HookKind::Lifecycle => {}
    }

    let started = Instant::now();
    let throw_on_error = opts
        .get("throwOnError")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let format = opts
        .get("format")
        .or_else(|| opts.get("dump"))
        .and_then(JsonValue::as_str)
        .unwrap_or("markdown")
        .trim()
        .to_ascii_lowercase();
    let effective_fmt = if format.is_empty() {
        "markdown".to_owned()
    } else {
        format
    };

    if state.is_dry_run() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if let Some(mock) = state.pop_dry_run_browser_mock(&url) {
            if let Some(err) = mock.error {
                if throw_on_error {
                    return Err(err);
                }
                return Ok(result_to_json(MoliFetchResult {
                    ok: false,
                    engine: "moli".to_owned(),
                    format: effective_fmt,
                    status: mock.status,
                    final_url: mock.final_url.or(Some(url)),
                    title: mock.title,
                    content: String::new(),
                    html: None,
                    headers: Vec::new(),
                    network: None,
                    screenshot_base64: None,
                    elapsed_ms,
                    error: Some(err),
                }));
            }
            return Ok(result_to_json(MoliFetchResult {
                ok: true,
                engine: "moli".to_owned(),
                format: effective_fmt,
                status: Some(mock.status.unwrap_or(200)),
                final_url: mock.final_url.or(Some(url)),
                title: mock.title,
                content: mock.content.unwrap_or_default(),
                html: mock.html,
                headers: Vec::new(),
                network: mock.network,
                screenshot_base64: mock.screenshot_base64,
                elapsed_ms,
                error: None,
            }));
        }
        return Ok(result_to_json(MoliFetchResult {
            ok: true,
            engine: "moli".to_owned(),
            format: effective_fmt,
            status: Some(200),
            final_url: Some(url),
            title: Some("Dry-Run Page".to_owned()),
            content: "[dry-run] Moli browser render stub".to_owned(),
            html: Some("<html><body>dry-run</body></html>".to_owned()),
            headers: Vec::new(),
            network: Some(json!({ "requests": [] })),
            screenshot_base64: None,
            elapsed_ms,
            error: None,
        }));
    }

    let cfg = effective_browser_config(state);
    let Some(moli) = cfg.browsers.iter().find(|b| b.kind == BrowserKind::Moli) else {
        let err = "未安装 Moli 无头浏览器引擎，请前往「设置 → 浏览器」一键下载或指定本地路径".to_owned();
        if throw_on_error {
            return Err(err);
        }
        return Ok(result_to_json(MoliFetchResult {
            ok: false,
            engine: "moli".to_owned(),
            format: effective_fmt,
            status: None,
            final_url: Some(url),
            title: None,
            content: String::new(),
            html: None,
            headers: Vec::new(),
            network: None,
            screenshot_base64: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: Some(err),
        }));
    };

    let requested_timeout = opts
        .get("timeoutMs")
        .and_then(JsonValue::as_u64)
        .unwrap_or(30_000)
        .clamp(2_000, 180_000);
    let capped_timeout = if matches!(hook, HookKind::Event | HookKind::Action) {
        requested_timeout.min(30_000)
    } else {
        requested_timeout
    };
    let (eff_dur, _, _) = inv.remaining_timeout_detailed(capped_timeout)?;

    let use_proxy_bool = opts
        .get("useProxy")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let proxy_opt = opts.get("proxy");
    let mut insecure = opts
        .get("insecure")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let proxy_url = if let Some(s) = proxy_opt.and_then(JsonValue::as_str) {
        let low = s.trim().to_ascii_lowercase();
        if low == "self" {
            insecure = true;
            state
                .proxy_addr()
                .as_deref()
                .and_then(normalize_proxy_url_for_browser)
        } else if low == "direct" || low.is_empty() {
            None
        } else if low == "upstream" {
            let host = url
                .split_once("://")
                .map(|(_, r)| r)
                .unwrap_or(&url)
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("");
            state
                .network_rules()
                .resolve_upstream(host)
                .and_then(|u| match u.kind {
                    UpstreamProxyKind::Http => {
                        Some(format!("http://{}:{}", u.proxy_host, u.proxy_port))
                    }
                    UpstreamProxyKind::Socks5 => {
                        Some(format!("socks5://{}:{}", u.proxy_host, u.proxy_port))
                    }
                    UpstreamProxyKind::Direct => None,
                })
        } else {
            normalize_proxy_url_for_browser(s)
        }
    } else if proxy_opt.and_then(JsonValue::as_bool) == Some(true) || use_proxy_bool {
        insecure = true;
        state
            .proxy_addr()
            .as_deref()
            .and_then(normalize_proxy_url_for_browser)
    } else {
        None
    };

    let mut headers = Vec::new();
    if let Some(hobj) = opts.get("headers").and_then(JsonValue::as_object) {
        for (k, v) in hobj {
            if let Some(s) = v.as_str() {
                headers.push((k.clone(), s.to_owned()));
            } else if !v.is_null() {
                headers.push((k.clone(), v.to_string()));
            }
        }
    }

    let req = MoliFetchRequest {
        url,
        format: effective_fmt,
        wait: opts
            .get("wait")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned),
        wait_selector: opts
            .get("waitSelector")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned),
        eval: opts
            .get("eval")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned),
        trace_network: opts
            .get("traceNetwork")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        headers,
        proxy_url,
        insecure,
        timeout_ms: eff_dur.as_millis() as u64,
        delay_ms: opts.get("delayMs").and_then(JsonValue::as_u64),
        with_frames: opts
            .get("withFrames")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        disable_js: opts
            .get("disableJs")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        resources: opts
            .get("resources")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
    };

    let res = run_moli_fetch(&moli.path, &req, inv.cancel_flag());
    if !res.ok && throw_on_error {
        return Err(res.error.unwrap_or_else(|| "Moli 执行失败".to_owned()));
    }
    Ok(result_to_json(res))
}

/// Installs the Rust-native `floatsuite.browser` (and `fs.browser`) namespace onto `api_obj`.
pub(crate) fn install_browser_api<'js>(
    ctx: &Ctx<'js>,
    api_obj: &Object<'js>,
    active_plugin: ActiveInvocationContext,
    state_store: PluginStateStore,
) -> Result<()> {
    let browser_obj = Object::new(ctx.clone())?;

    {
        let st = state_store.clone();
        browser_obj.set(
            "isAvailable",
            Function::new(ctx.clone(), move || -> Result<bool> {
                let cfg = effective_browser_config(&st);
                let has_moli = cfg.browsers.iter().any(|b| b.kind == BrowserKind::Moli);
                Ok(has_moli || (st.is_dry_run() && st.has_dry_run_browser_mocks()))
            })?,
        )?;
    }

    {
        let st = state_store.clone();
        browser_obj.set(
            "status",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let text = serde_json::to_string(&build_status_json(&st))
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    {
        let st = state_store.clone();
        browser_obj.set(
            "list",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let status = build_status_json(&st);
                let text = serde_json::to_string(&status["all"])
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    for alias in ["fetch", "render"] {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        browser_obj.set(
            alias,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, url: String, opts_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    let opts_json = match opts_val.0 {
                        Some(v) if !v.is_undefined() && !v.is_null() => {
                            let s = ctx
                                .json_stringify(v)?
                                .and_then(|js| js.to_string().ok())
                                .ok_or_else(|| throw_err(&ctx, "browser options 无法序列化为 JSON"))?;
                            serde_json::from_str::<JsonValue>(&s)
                                .map_err(|e| throw_err(&ctx, format!("browser options 解析失败: {e}")))?
                        }
                        _ => JsonValue::Object(serde_json::Map::new()),
                    };
                    let out = execute_browser_fetch(url, &opts_json, &inv, &st)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    for alias in ["openGui", "open"] {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        browser_obj.set(
            alias,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      url_opt: Opt<String>,
                      opts_val: Opt<Value<'js>>|
                      -> Result<bool> {
                    inv.ensure_not_render("floatsuite.browser.openGui")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut browser_id = None;
                    let mut use_proxy = true;
                    if let Some(v) = opts_val.0
                        && v.is_object()
                    {
                        let obj = v.into_object().expect("checked object");
                        if let Ok(b) = obj.get::<_, String>("browser")
                            && !b.trim().is_empty()
                        {
                            browser_id = Some(b);
                        }
                        if let Ok(up) = obj.get::<_, bool>("useProxy") {
                            use_proxy = up;
                        }
                    }
                    st.emit_host_event(PluginHostEvent::OpenBrowser {
                        url: url_opt.0.filter(|s| !s.trim().is_empty()),
                        browser: browser_id,
                        use_proxy,
                    });
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let inv = active_plugin.clone();
        let st = state_store.clone();
        browser_obj.set(
            "session",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, opts_val: Opt<Value<'js>>| -> Result<Object<'js>> {
                    ensure_browser_session_allowed(&inv, "floatsuite.browser.session")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let mut mode = "active".to_owned();
                    let mut cdp_url_opt: Option<String> = None;
                    let mut target_id_opt: Option<String> = None;
                    let mut proxy_opt: Option<String> = None;
                    if let Some(v) = opts_val.0
                        && v.is_object()
                    {
                        let obj = v.into_object().expect("obj");
                        if let Ok(m) = obj.get::<_, String>("mode")
                            && !m.trim().is_empty()
                        {
                            mode = m.trim().to_ascii_lowercase();
                        }
                        if let Ok(u) = obj.get::<_, String>("cdpUrl")
                            && !u.trim().is_empty()
                        {
                            cdp_url_opt = Some(u.trim().to_owned());
                        }
                        if let Ok(tid) = obj.get::<_, String>("targetId")
                            && !tid.trim().is_empty()
                        {
                            target_id_opt = Some(tid.trim().to_owned());
                        }
                        if let Ok(p) = obj.get::<_, String>("proxy")
                            && !p.trim().is_empty()
                        {
                            proxy_opt = Some(p.trim().to_owned());
                        }
                    }

                    if let Some(ref cdp_url) = cdp_url_opt {
                        validate_local_cdp_url(cdp_url).map_err(|e| throw_err(&ctx, e))?;
                    }

                    if st.is_dry_run() {
                        let inner = Arc::new(Mutex::new(PluginCdpSessionInner {
                            cdp_http_url: "http://127.0.0.1:0".to_owned(),
                            target_id: target_id_opt.or_else(|| Some("dry-run-tab-1".to_owned())),
                            ws_url: Some("ws://127.0.0.1:0/dry-run".to_owned()),
                            target_title: "DryRun Page".to_owned(),
                            managed_moli: None,
                            closed: false,
                            dry_run: true,
                            dry_run_url: "about:blank".to_owned(),
                            mirror_to_console: false,
                        }));
                        return build_plugin_session_object(&ctx, inv.clone(), st.clone(), inner);
                    }

                    let cfg = effective_browser_config(&st);
                    let inner = match mode.as_str() {
                        "moli" => {
                            let Some(moli) =
                                cfg.browsers.iter().find(|b| b.kind == BrowserKind::Moli)
                            else {
                                return Err(throw_err(
                                    &ctx,
                                    "未安装 Moli 无头引擎：请改用 mode: 'active' 复用已打开的 Chrome，或在「设置 → 浏览器」按需下载 Moli",
                                ));
                            };
                            let proxy_addr = match proxy_opt.as_deref() {
                                Some("self") => st.proxy_addr(),
                                Some("none") | None => None,
                                Some(other) => normalize_proxy_url_for_browser(other),
                            };
                            let server = block_on_cdp_cancellable(&inv, 12_000, |dur| {
                                ManagedMoliServer::start(
                                    &moli.path,
                                    proxy_addr.as_deref(),
                                    false,
                                    dur,
                                )
                            })
                            .map_err(|e| throw_err(&ctx, e))?;
                            let url = server.http_endpoint().to_owned();
                            PluginCdpSessionInner {
                                cdp_http_url: url,
                                target_id: target_id_opt,
                                ws_url: None,
                                target_title: "Moli Session".to_owned(),
                                managed_moli: Some(server),
                                closed: false,
                                dry_run: false,
                                dry_run_url: String::new(),
                                mirror_to_console: false,
                            }
                        }
                        "cdp" => {
                            let cdp_url = cdp_url_opt.ok_or_else(|| {
                                throw_err(
                                    &ctx,
                                    "floatsuite.browser.session({ mode: 'cdp' }) 需要 cdpUrl 参数",
                                )
                            })?;
                            validate_local_cdp_url(&cdp_url).map_err(|e| throw_err(&ctx, e))?;
                            PluginCdpSessionInner {
                                cdp_http_url: cdp_url,
                                target_id: target_id_opt,
                                ws_url: None,
                                target_title: String::new(),
                                managed_moli: None,
                                closed: false,
                                dry_run: false,
                                dry_run_url: String::new(),
                                mirror_to_console: false,
                            }
                        }
                        _ => {
                            let cdp_url = cdp_url_opt
                                .or(cfg.active_cdp_url.clone())
                                .ok_or_else(|| {
                                    throw_err(
                                        &ctx,
                                        "当前工作台未连接 Browser Console：请先在 console.browser 中启动浏览器或连接 CDP，或传入 mode: 'moli' / mode: 'cdp'",
                                    )
                                })?;
                            validate_local_cdp_url(&cdp_url).map_err(|e| throw_err(&ctx, e))?;
                            let ws_url = if target_id_opt.is_none() {
                                cfg.active_cdp_ws_url.clone()
                            } else {
                                None
                            };
                            PluginCdpSessionInner {
                                cdp_http_url: cdp_url,
                                target_id: target_id_opt.or(cfg.active_cdp_target_id.clone()),
                                ws_url,
                                target_title: cfg.active_cdp_target_title.clone(),
                                managed_moli: None,
                                closed: false,
                                dry_run: false,
                                dry_run_url: String::new(),
                                mirror_to_console: true,
                            }
                        }
                    };
                    build_plugin_session_object(
                        &ctx,
                        inv.clone(),
                        st.clone(),
                        Arc::new(Mutex::new(inner)),
                    )
                },
            )?,
        )?;
    }

    api_obj.set("browser", browser_obj)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::host_api::{DryRunBrowserMock, PluginHostMode, install_host_api};
    use crate::runtime::LogSink;
    use floatsuite_core::browser::DetectedBrowser;
    use rquickjs::{Context, Runtime};

    fn run_js_with_state<T: for<'js> rquickjs::FromJs<'js>>(
        state: PluginStateStore,
        hook: HookKind,
        timeout_ms: u64,
        script: &str,
    ) -> std::result::Result<T, String> {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("browser-test", hook, timeout_ms, None);
        let log_sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), log_sink, state).expect("install");
            let res: rquickjs::Result<T> = c.eval(script);
            res.map_err(|e| {
                let exc = c.catch();
                if let Some(obj) = exc.as_object()
                    && let Ok(msg) = obj.get::<_, String>("message")
                {
                    return msg;
                }
                e.to_string()
            })
        })
    }

    #[test]
    fn browser_status_works_in_render_and_fetch_blocks_render_and_uses_dry_run_mocks() {
        let state = PluginStateStore::new();
        state.set_browser_config(PluginBrowserHostConfig {
            browsers: vec![DetectedBrowser {
                id: "chrome".to_owned(),
                name: "Google Chrome".to_owned(),
                kind: BrowserKind::Chromium,
                path: PathBuf::from("/usr/bin/google-chrome"),
                version: None,
                supports_gui: true,
                supports_headless: true,
                managed: false,
            }],
            preferred_browser: "chrome".to_owned(),
            ..Default::default()
        });

        let status_str: String = run_js_with_state(
            state.clone(),
            HookKind::Render,
            5_000,
            r#"JSON.stringify(floatsuite.browser.status())"#,
        )
        .expect("status in render()");
        let status: JsonValue = serde_json::from_str(&status_str).unwrap();
        assert_eq!(status["moliAvailable"], false);
        assert_eq!(status["guiBrowsers"][0]["id"], "chrome");
        assert_eq!(status["guiBrowsers"][0]["isDefault"], true);

        let err = run_js_with_state::<String>(
            state.clone(),
            HookKind::Render,
            5_000,
            r#"floatsuite.browser.fetch("https://app.test").content"#,
        )
        .expect_err("fetch must fail inside render()");
        assert!(err.contains("render()"));

        state.set_mode(PluginHostMode::DryRun);
        state.set_dry_run_browser_mocks(vec![DryRunBrowserMock {
            url_pattern: Some("spa.test".to_owned()),
            status: Some(200),
            final_url: Some("https://spa.test/dashboard".to_owned()),
            title: Some("SPA Dashboard".to_owned()),
            content: Some("# Dashboard".to_owned()),
            html: Some("<html><body>Dashboard</body></html>".to_owned()),
            network: Some(json!({ "requests": [{ "url": "https://spa.test/api/me" }] })),
            screenshot_base64: None,
            error: None,
        }]);
        let fetched_str: String = run_js_with_state(
            state,
            HookKind::Task,
            5_000,
            r#"JSON.stringify(floatsuite.browser.fetch("https://spa.test", { format: "json", traceNetwork: true }))"#,
        )
        .expect("dry-run browser fetch");
        let fetched: JsonValue = serde_json::from_str(&fetched_str).unwrap();
        assert_eq!(fetched["ok"], true);
        assert_eq!(fetched["title"], "SPA Dashboard");
        assert_eq!(
            fetched["network"]["requests"][0]["url"],
            "https://spa.test/api/me"
        );
    }

    #[test]
    fn browser_session_exposes_cdp_status_and_runs_cleanly_in_dry_run_mode() {
        let state = PluginStateStore::new();
        state.set_browser_config(PluginBrowserHostConfig {
            browsers: Vec::new(),
            preferred_browser: String::new(),
            active_cdp_url: Some("http://127.0.0.1:49152".to_owned()),
            active_cdp_target_id: Some("tab-1".to_owned()),
            active_cdp_ws_url: Some("ws://127.0.0.1:49152/devtools/page/tab-1".to_owned()),
            active_cdp_target_title: "Admin Portal".to_owned(),
        });

        let status_str: String = run_js_with_state(
            state.clone(),
            HookKind::Render,
            5_000,
            r#"JSON.stringify(floatsuite.browser.status())"#,
        )
        .expect("status in render()");
        let status: JsonValue = serde_json::from_str(&status_str).unwrap();
        assert_eq!(status["consoleConnected"], true);
        assert_eq!(status["activeCdpUrl"], "http://127.0.0.1:49152");
        assert_eq!(status["activeTargetTitle"], "Admin Portal");

        state.set_mode(PluginHostMode::DryRun);
        state.set_dry_run_browser_mocks(vec![DryRunBrowserMock {
            url_pattern: Some("/api/profile".to_owned()),
            status: Some(200),
            content: Some("{\"user\":\"admin\"}".to_owned()),
            ..Default::default()
        }]);
        let sess_str: String = run_js_with_state(
            state,
            HookKind::Task,
            5_000,
            r#"
                const s = floatsuite.browser.session({ mode: "active" });
                const t = s.targets();
                const nav = s.goto("https://app.test/dashboard");
                const ev = s.eval("document.title");
                const f = s.fetch("https://app.test/api/profile", { method: "GET" });
                const raw = s.cdp("Network.getCookies", {});
                const closed = s.close();
                JSON.stringify({ t, nav, ev, f, raw, closed });
            "#,
        )
        .expect("dry-run browser.session()");
        let out: JsonValue = serde_json::from_str(&sess_str).unwrap();
        assert_eq!(out["t"][0]["isActive"], true);
        assert_eq!(out["nav"]["ok"], true);
        assert_eq!(out["ev"]["ok"], true);
        assert_eq!(out["f"]["status"], 200);
        assert!(out["f"]["body"].as_str().unwrap().contains("admin"));
        assert_eq!(out["raw"]["dryRun"], true);
        assert_eq!(out["closed"], true);
    }

    #[test]
    fn browser_session_rejects_fast_lane_hooks_and_aborts_promptly_on_cancel() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as B64_STD;
        use sha1::{Digest as _, Sha1};
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::AtomicBool;

        let state = PluginStateStore::new();
        state.set_mode(PluginHostMode::DryRun);
        for blocked_hook in [
            HookKind::Render,
            HookKind::Search,
            HookKind::Load,
            HookKind::Request,
            HookKind::Response,
        ] {
            let err = run_js_with_state::<bool>(
                state.clone(),
                blocked_hook,
                5_000,
                r#"Boolean(floatsuite.browser.session({ mode: "active" }))"#,
            )
            .expect_err("browser.session() must be rejected in fast-lane/read-only hooks");
            assert!(
                err.contains("cannot be called"),
                "unexpected error for {blocked_hook:?}: {err}"
            );
        }

        // Mock stalled CDP WebSocket server: accepts in a non-blocking loop (never deadlocks
        // on early client exit), completes the 101 WS handshake, then flips `cancel` 50ms AFTER
        // the handshake so we deterministically test aborting an in-flight CDP call even under
        // heavy parallel test CPU load.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock ws");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking mock ws");
        let addr = listener.local_addr().expect("addr");
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_bg = Arc::clone(&stop_srv);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let cancelled_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let cancelled_at_srv = Arc::clone(&cancelled_at);
        let srv = std::thread::spawn(move || {
            let mut stream = loop {
                if stop_srv_bg.load(Ordering::Acquire) {
                    return;
                }
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let key = req
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap_or_default();
            let mut h = Sha1::new();
            h.update(key.as_bytes());
            h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            let accept = B64_STD.encode(h.finalize());
            let hs = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            let _ = stream.write_all(hs.as_bytes());
            let _ = stream.flush();

            // Trigger cancellation 50ms after handshake while the client is stalled waiting on CDP.
            std::thread::sleep(Duration::from_millis(50));
            *cancelled_at_srv.lock().unwrap() = Some(Instant::now());
            cancel_trigger.store(true, Ordering::Release);

            // Hold socket open until test signals stop so client only exits via cancellation.
            while !stop_srv_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let live_state = PluginStateStore::new();
        live_state.set_browser_config(PluginBrowserHostConfig {
            browsers: Vec::new(),
            preferred_browser: String::new(),
            active_cdp_url: Some(format!("http://{addr}")),
            active_cdp_target_id: Some("tab-stall".to_owned()),
            active_cdp_ws_url: Some(format!("ws://{addr}/devtools/page/tab-stall")),
            active_cdp_target_title: "Stalled Tab".to_owned(),
        });

        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("browser-cancel-test", HookKind::Task, 30_000, Some(cancel));
        let log_sink: LogSink = Arc::new(|_, _, _| {});
        let err = ctx.with(|c| {
            install_host_api(&c, inv.clone(), log_sink, live_state).expect("install");
            let res: rquickjs::Result<String> = c.eval(
                r#"
                    const s = floatsuite.browser.session({ mode: "active" });
                    JSON.stringify(s.eval("1 + 1", { timeoutMs: 20000 }))
                "#,
            );
            res.map_err(|e| {
                let exc = c.catch();
                if let Some(obj) = exc.as_object()
                    && let Ok(msg) = obj.get::<_, String>("message")
                {
                    return msg;
                }
                e.to_string()
            })
        })
        .expect_err("cancelled session.eval must abort");
        let cancel_instant = cancelled_at
            .lock()
            .unwrap()
            .expect("mock WS server must have completed handshake and triggered cancel");
        let abort_latency = cancel_instant.elapsed();

        stop_srv.store(true, Ordering::Release);
        let _ = srv.join();

        assert!(
            err.contains("cancelled"),
            "expected cancellation error, got: {err}"
        );
        assert!(
            abort_latency < Duration::from_millis(250),
            "cancelled session.eval took too long to abort after cancel signal: {abort_latency:?}"
        );
    }

    #[test]
    fn browser_session_rejects_non_loopback_cdp_urls() {
        let live_state = PluginStateStore::new();
        for bad_url in [
            "http://169.254.169.254:80",
            "http://192.168.1.50:9222",
            "http://evil.example:9222",
            "http://0.0.0.0:9222",
            "http://[::]:9222",
        ] {
            let script = format!(
                r#"floatsuite.browser.session({{ mode: "cdp", cdpUrl: {bad_url:?} }}); true"#
            );
            let err = run_js_with_state::<bool>(live_state.clone(), HookKind::Task, 5_000, &script)
                .expect_err("non-loopback cdpUrl must be rejected");
            assert!(
                err.contains("回环") || err.contains("localhost"),
                "expected loopback error for {bad_url}, got: {err}"
            );
        }

        // Non-loopback cdpUrl must also be rejected in mode: "active" and DryRun mode.
        let dry_state = PluginStateStore::new();
        dry_state.set_mode(PluginHostMode::DryRun);
        let err = run_js_with_state::<bool>(
            dry_state.clone(),
            HookKind::Task,
            5_000,
            r#"floatsuite.browser.session({ mode: "active", cdpUrl: "http://169.254.169.254:80" }); true"#,
        )
        .expect_err("non-loopback cdpUrl in active/dry-run mode must be rejected");
        assert!(err.contains("回环") || err.contains("localhost"));

        // Loopback URLs are accepted cleanly.
        for ok_url in [
            "http://127.0.0.1:9222",
            "http://localhost:9222",
            "http://[::1]:9222",
        ] {
            let script = format!(
                r#"const s = floatsuite.browser.session({{ mode: "cdp", cdpUrl: {ok_url:?} }}); s.close()"#
            );
            let closed =
                run_js_with_state::<bool>(live_state.clone(), HookKind::Task, 5_000, &script)
                    .expect("loopback cdpUrl must be accepted");
            assert!(closed);
        }
    }
}
