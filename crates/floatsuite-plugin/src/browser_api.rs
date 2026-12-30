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

use std::time::Instant;

use floatsuite_core::browser::{
    BrowserKind, MoliFetchRequest, MoliFetchResult, normalize_proxy_url_for_browser, run_moli_fetch,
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
        "guiBrowsers": gui_browsers,
        "all": all,
    })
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
        HookKind::Request | HookKind::Response => {
            return Err(
                "floatsuite.browser.fetch cannot be called inside onRequest/onResponse; use floatsuite.task.spawn()"
                    .to_owned(),
            );
        }
        HookKind::Task | HookKind::Event | HookKind::Action => {}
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
        let err = "未安装 Moli 无头浏览器引擎，请前往「设置 → 工作台与快捷键 → 浏览器与 Moli 无头引擎」一键下载或指定本地路径".to_owned();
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
}
