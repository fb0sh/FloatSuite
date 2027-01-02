//! Active streaming HTTP / SSE client (`floatsuite.http.stream`) and RFC 6455 WebSocket client
//! (`floatsuite.ws.connect`) for QuickJS plugins.
//!
//! - Reuses `floatsuite_core::repeater::send_raw_request_streaming_with_head`,
//!   `floatsuite_core::sse::SseParser`, and `floatsuite_core::ws_wire::connect_ws_raw`.
//! - Blocked on fast/UI hooks (`render`, `onSearch`, `load`, `onRequest`, `onResponse`,
//!   `onWsMessage`); designed for `onTask` and bounded `onEvent`/`onAction` calls.
//! - Fully isolated in `DryRun` mode (`test_http` / `test_ws` mocks).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use floatsuite_core::http_wire::TargetEndpoint;
use floatsuite_core::repeater::{SendOptions, send_raw_request_streaming_with_head};
use floatsuite_core::sse::{SseEvent, SseParser};
use floatsuite_core::ws_wire::{
    MAX_WS_CAPTURE_BYTES, MaybeTlsStream, WsOpcode, connect_ws_raw, read_ws_frame, write_ws_frame,
};
use rquickjs::function::Opt;
use rquickjs::{Ctx, Function, Object, Result, Value};
use tokio::io::BufReader;
use tokio::sync::Mutex as AsyncMutex;

use crate::host_api::{ActiveInvocationContext, PluginStateStore, bytes_to_js, throw_err, value_to_bytes};
use crate::net_api::shared_tokio_runtime;

const DEFAULT_STREAM_TIMEOUT_MS: u64 = 60_000;
const MAX_STREAM_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_WS_CONNECT_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_WS_RECV_TIMEOUT_MS: u64 = 10_000;
const MAX_WS_CONTROL_PAYLOAD_BYTES: usize = 125;

struct CancelOnDrop(tokio::sync::watch::Sender<bool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

fn parse_url_parts(raw: &str) -> std::result::Result<(String, String, u16, String), String> {
    let trimmed = raw.trim();
    if trimmed.contains('\r') || trimmed.contains('\n') || trimmed.contains('\0') {
        return Err(format!("URL contains illegal control characters: '{raw}'"));
    }
    let (scheme_raw, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| format!("URL missing scheme://: '{raw}'"))?;
    let scheme = scheme_raw.to_ascii_lowercase();
    let before_frag = rest.split_once('#').map_or(rest, |(a, _)| a);
    let (authority, path_q) = match before_frag.find(['/', '?']) {
        Some(idx) => (&before_frag[..idx], &before_frag[idx..]),
        None => (before_frag, "/"),
    };
    let auth_clean = authority.rsplit('@').next().unwrap_or(authority);
    let default_port: u16 = match scheme.as_str() {
        "https" | "wss" => 443,
        "http" | "ws" => 80,
        other => return Err(format!("unsupported URL scheme '{other}'")),
    };
    let (host, port) = if let Some(after) = auth_clean.strip_prefix('[') {
        let end = after
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 host in URL '{raw}'"))?;
        let h = after[..end].to_owned();
        let tail = &after[end + 1..];
        let p = if tail.is_empty() {
            default_port
        } else if let Some(port_s) = tail.strip_prefix(':') {
            let parsed = port_s
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{port_s}' in URL '{raw}'"))?;
            if parsed == 0 {
                return Err(format!("invalid port 0 in URL '{raw}'"));
            }
            parsed
        } else {
            return Err(format!("invalid IPv6 authority in URL '{raw}'"));
        };
        (h, p)
    } else if let Some((h, p)) = auth_clean.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{p}' in URL '{raw}'"))?;
        if port == 0 {
            return Err(format!("invalid port 0 in URL '{raw}'"));
        }
        (h.to_owned(), port)
    } else {
        (auth_clean.to_owned(), default_port)
    };
    if host.is_empty() {
        return Err(format!("URL has empty host: '{raw}'"));
    }
    let target_path = if path_q.starts_with('?') {
        format!("/{path_q}")
    } else if path_q.is_empty() {
        "/".to_owned()
    } else {
        path_q.to_owned()
    };
    Ok((scheme, host, port, target_path))
}

fn opt_str<'js>(obj: &Object<'js>, key: &str) -> Result<Option<String>> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_string() {
        Ok(Some(s.to_string()?))
    } else {
        Ok(None)
    }
}

fn opt_bool<'js>(obj: &Object<'js>, key: &str, default: bool) -> Result<bool> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(default);
    }
    Ok(v.as_bool().unwrap_or(default))
}

fn opt_u64<'js>(obj: &Object<'js>, key: &str, default: u64) -> Result<u64> {
    let v: Value = obj.get(key)?;
    if v.is_undefined() || v.is_null() {
        return Ok(default);
    }
    if let Some(i) = v.as_int() {
        return Ok(i.max(0) as u64);
    }
    if let Some(f) = v.as_float()
        && f.is_finite()
        && f >= 0.0
    {
        return Ok(f as u64);
    }
    Ok(default)
}

fn collect_headers<'js>(obj: &Object<'js>) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    let hv: Value = obj.get("headers")?;
    if let Some(arr) = hv.as_array() {
        for i in 0..arr.len() {
            if let Ok(pair) = arr.get::<Value>(i)
                && let Some(pa) = pair.as_array()
                && pa.len() >= 2
                && let (Some(k), Some(v)) = (
                    pa.get::<Value>(0).ok().and_then(|x| x.as_string().and_then(|s| s.to_string().ok())),
                    pa.get::<Value>(1).ok().and_then(|x| x.as_string().and_then(|s| s.to_string().ok())),
                )
            {
                headers.push((k, v));
            }
        }
    } else if let Some(hobj) = hv.as_object() {
        for prop in hobj.props::<String, Value>() {
            let (k, v) = prop?;
            if v.is_undefined() || v.is_null() {
                continue;
            }
            if let Some(s) = v.as_string() {
                headers.push((k, s.to_string()?));
            } else if let Some(n) = v.as_int() {
                headers.push((k, n.to_string()));
            } else if let Some(f) = v.as_float() {
                headers.push((k, f.to_string()));
            } else if let Some(b) = v.as_bool() {
                headers.push((k, b.to_string()));
            }
        }
    }
    Ok(headers)
}

fn build_sse_event_js<'js>(ctx: &Ctx<'js>, ev: &SseEvent) -> Result<Value<'js>> {
    let o = Object::new(ctx.clone())?;
    o.set("seq", ev.seq as f64)?;
    o.set("event", ev.event_type.as_str())?;
    o.set("data", ev.data.as_str())?;
    match ev.id.as_deref() {
        Some(id) => o.set("id", id)?,
        None => o.set("id", Value::new_null(ctx.clone()))?,
    }
    match ev.retry_ms {
        Some(r) => o.set("retry", r as f64)?,
        None => o.set("retry", Value::new_null(ctx.clone()))?,
    }
    o.set("elapsedMs", ev.elapsed_ms as f64)?;
    Ok(o.into_value())
}

fn headers_to_js_obj<'js>(ctx: &Ctx<'js>, headers: &[(String, String)]) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    for (k, v) in headers {
        let _ = obj.set(k.to_ascii_lowercase().as_str(), v.as_str());
    }
    Ok(obj)
}

fn parse_raw_head_reason_and_headers(raw_head: &[u8]) -> (String, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(raw_head);
    let mut lines = text.lines();
    let reason = lines
        .next()
        .map(|first| {
            let mut parts = first.trim_end_matches('\r').splitn(3, ' ');
            let _ver = parts.next();
            let _code = parts.next();
            parts.next().unwrap_or("").to_owned()
        })
        .unwrap_or_default();
    let mut headers = Vec::new();
    for line in lines {
        let trimmed = line.trim_end_matches('\r');
        if let Some((k, v)) = trimmed.split_once(':') {
            let k_t = k.trim();
            if !k_t.is_empty() {
                headers.push((k_t.to_owned(), v.trim().to_owned()));
            }
        }
    }
    (reason, headers)
}

enum StreamMsg {
    Head {
        status: u16,
        reason: String,
        headers: Vec<(String, String)>,
    },
    Chunk(Vec<u8>),
    Done(std::result::Result<(), String>),
}

/// Implements `floatsuite.http.stream(urlOrOpts, opts?)`.
fn run_http_stream<'js>(
    ctx: &Ctx<'js>,
    first: Value<'js>,
    second: Option<Value<'js>>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    inv.ensure_exec_hook_allowed("floatsuite.http.stream")
        .map_err(|e| throw_err(ctx, e))?;

    let (url, opts_obj) = if let Some(s) = first.as_string() {
        let u = s.to_string()?;
        let o = match second {
            Some(v) if v.is_object() => v.into_object().expect("obj"),
            _ => Object::new(ctx.clone())?,
        };
        (u, o)
    } else if let Some(o) = first.as_object() {
        let u = opt_str(o, "url")?.unwrap_or_default();
        (u, o.clone())
    } else {
        return Err(throw_err(
            ctx,
            "floatsuite.http.stream expects (url, opts?) or ({ url, ... })",
        ));
    };

    if url.trim().is_empty() {
        return Err(throw_err(ctx, "floatsuite.http.stream: url must not be empty"));
    }

    let method = opt_str(&opts_obj, "method")?
        .unwrap_or_else(|| "GET".to_owned())
        .to_ascii_uppercase();
    let headers = collect_headers(&opts_obj)?;
    let body_bytes: Vec<u8> = {
        let jv: Value = opts_obj.get("json")?;
        if !jv.is_undefined() && !jv.is_null() {
            let json_fn: Function = ctx
                .globals()
                .get::<_, Object>("JSON")?
                .get("stringify")?;
            let s: String = json_fn.call((jv,))?;
            s.into_bytes()
        } else {
            let bv: Value = opts_obj.get("body")?;
            if bv.is_undefined() || bv.is_null() {
                Vec::new()
            } else {
                value_to_bytes(ctx, bv)?
            }
        }
    };
    let has_json = {
        let jv: Value = opts_obj.get("json")?;
        !jv.is_undefined() && !jv.is_null()
    };
    let timeout_ms = opt_u64(&opts_obj, "timeoutMs", DEFAULT_STREAM_TIMEOUT_MS)?
        .clamp(100, MAX_STREAM_TIMEOUT_MS);
    let insecure = opt_bool(&opts_obj, "insecure", true)?;
    let on_head: Option<Function<'_>> = opts_obj.get::<_, Value>("onHead")?.as_function().cloned();
    let on_chunk: Option<Function<'_>> = opts_obj.get::<_, Value>("onChunk")?.as_function().cloned();
    let on_sse: Option<Function<'_>> = opts_obj
        .get::<_, Value>("onSseEvent")?
        .as_function()
        .cloned();

    let eff_timeout = inv
        .remaining_timeout(timeout_ms)
        .map_err(|e| throw_err(ctx, e))?;

    if state.is_dry_run() {
        let mock = state.match_dry_run_http_mock(&method, &url);
        let status = mock.as_ref().map_or(200, |m| m.status);
        let mock_headers = mock
            .as_ref()
            .map(|m| m.headers.clone())
            .unwrap_or_else(|| vec![("content-type".to_owned(), "text/event-stream".to_owned())]);
        let mock_body = mock.map(|m| m.body).unwrap_or_default();
        let mut parser = SseParser::new();
        let mut event_count = 0usize;
        let mut aborted = false;
        if let Some(ref f) = on_head {
            let ho = Object::new(ctx.clone())?;
            ho.set("status", i32::from(status))?;
            ho.set("statusText", "OK")?;
            ho.set("headers", headers_to_js_obj(ctx, &mock_headers)?)?;
            let ret: Value = f.call((ho,))?;
            if ret.as_bool() == Some(false) {
                aborted = true;
            }
        }
        if !aborted && !mock_body.is_empty() {
            if let Some(ref f) = on_chunk {
                let co = Object::new(ctx.clone())?;
                co.set("text", mock_body.as_str())?;
                co.set("bytes", bytes_to_js(ctx, mock_body.as_bytes())?)?;
                co.set("totalBytes", mock_body.len() as f64)?;
                let ret: Value = f.call((co,))?;
                if ret.as_bool() == Some(false) {
                    aborted = true;
                }
            }
            if !aborted && let Some(ref f) = on_sse {
                let mut evs = parser.push_bytes(mock_body.as_bytes(), 0);
                evs.extend(parser.finish(0));
                for ev in evs {
                    event_count += 1;
                    let ev_js = build_sse_event_js(ctx, &ev)?;
                    let ret: Value = f.call((ev_js,))?;
                    if ret.as_bool() == Some(false) {
                        aborted = true;
                        break;
                    }
                }
            }
        }
        let out = Object::new(ctx.clone())?;
        out.set("ok", (200..300).contains(&status))?;
        out.set("status", i32::from(status))?;
        out.set("statusText", "OK")?;
        out.set("headers", headers_to_js_obj(ctx, &mock_headers)?)?;
        out.set("eventCount", event_count as f64)?;
        out.set("totalBytes", mock_body.len() as f64)?;
        out.set("elapsedMs", 0.0)?;
        out.set("aborted", aborted)?;
        out.set("dryRun", true)?;
        return Ok(out.into_value());
    }

    let (scheme, host, port, target_path) =
        parse_url_parts(&url).map_err(|e| throw_err(ctx, e))?;
    let default_port = if scheme == "https" { 443 } else { 80 };
    let host_header = if port == default_port {
        if host.contains(':') { format!("[{host}]") } else { host.clone() }
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let mut raw = Vec::new();
    raw.extend_from_slice(format!("{method} {target_path} HTTP/1.1\r\n").as_bytes());
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        raw.extend_from_slice(format!("Host: {host_header}\r\n").as_bytes());
    }
    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    if has_json && !has_ct {
        raw.extend_from_slice(b"Content-Type: application/json\r\n");
    }
    let has_accept = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("accept"));
    if !has_accept {
        raw.extend_from_slice(b"Accept: text/event-stream, */*\r\n");
    }
    if method.contains(['\r', '\n', ' ']) || method.is_empty() {
        return Err(throw_err(ctx, format!("floatsuite.http.stream: invalid HTTP method '{method}'")));
    }
    for (k, v) in &headers {
        if k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']) {
            return Err(throw_err(
                ctx,
                format!("floatsuite.http.stream: header '{k}' contains illegal CRLF characters"),
            ));
        }
    }
    let has_cl = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    let has_conn = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("connection"));
    for (k, v) in &headers {
        raw.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    if !body_bytes.is_empty() && !has_cl {
        raw.extend_from_slice(format!("Content-Length: {}\r\n", body_bytes.len()).as_bytes());
    }
    if !has_conn {
        raw.extend_from_slice(b"Connection: close\r\n");
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(&body_bytes);

    let target = TargetEndpoint { scheme, host, port };
    let rules = state.network_rules();
    let send_opts = SendOptions {
        timeout: eff_timeout,
        strict_tls: !insecure,
        upstream_rules: Some(rules),
    };

    let (tx, rx) = crossbeam_channel::bounded::<StreamMsg>(64);
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let cancel_guard = CancelOnDrop(cancel_tx);
    let started = Instant::now();
    let deadline = started + eff_timeout;

    shared_tokio_runtime().spawn(async move {
        let tx_head = tx.clone();
        let tx_chunk = tx.clone();
        let res = send_raw_request_streaming_with_head(
            &target,
            &raw,
            send_opts,
            cancel_rx,
            |head| {
                let (reason, headers) = parse_raw_head_reason_and_headers(&head.raw_head);
                let _ = tokio::task::block_in_place(|| {
                    tx_head.send(StreamMsg::Head {
                        status: head.status_code,
                        reason,
                        headers,
                    })
                });
            },
            |_head, chunk| {
                if !chunk.is_empty() {
                    let _ = tokio::task::block_in_place(|| {
                        tx_chunk.send(StreamMsg::Chunk(chunk.to_vec()))
                    });
                }
            },
        )
        .await;
        let _ = tokio::task::block_in_place(|| {
            tx.send(StreamMsg::Done(res.map(|_| ()).map_err(|e| e.to_string())))
        });
    });

    let mut status: u16 = 0;
    let mut reason = String::new();
    let mut resp_headers: Vec<(String, String)> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut event_count: usize = 0;
    let mut aborted = false;
    let mut stream_err: Option<String> = None;
    let mut sse_parser = SseParser::new();

    loop {
        if inv.is_cancelled() {
            let _ = cancel_guard.0.send(true);
            aborted = true;
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = cancel_guard.0.send(true);
            stream_err = Some(format!("http.stream timed out after {}ms", eff_timeout.as_millis()));
            break;
        }
        let wait = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(50));
        match rx.recv_timeout(wait) {
            Ok(StreamMsg::Head {
                status: st,
                reason: r,
                headers: h,
            }) => {
                status = st;
                reason = r;
                resp_headers = h;
                if let Some(ref f) = on_head {
                    let ho = Object::new(ctx.clone())?;
                    ho.set("status", i32::from(status))?;
                    ho.set("statusText", reason.as_str())?;
                    ho.set("headers", headers_to_js_obj(ctx, &resp_headers)?)?;
                    let ret: Value = f.call((ho,))?;
                    if ret.as_bool() == Some(false) {
                        let _ = cancel_guard.0.send(true);
                        aborted = true;
                        break;
                    }
                }
            }
            Ok(StreamMsg::Chunk(bytes)) => {
                total_bytes = total_bytes.saturating_add(bytes.len());
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                if let Some(ref f) = on_chunk {
                    let co = Object::new(ctx.clone())?;
                    co.set("text", String::from_utf8_lossy(&bytes).as_ref())?;
                    co.set("bytes", bytes_to_js(ctx, &bytes)?)?;
                    co.set("totalBytes", total_bytes as f64)?;
                    let ret: Value = f.call((co,))?;
                    if ret.as_bool() == Some(false) {
                        let _ = cancel_guard.0.send(true);
                        aborted = true;
                        break;
                    }
                }
                if let Some(ref f) = on_sse {
                    for ev in sse_parser.push_bytes(&bytes, elapsed) {
                        event_count += 1;
                        let ev_js = build_sse_event_js(ctx, &ev)?;
                        let ret: Value = f.call((ev_js,))?;
                        if ret.as_bool() == Some(false) {
                            let _ = cancel_guard.0.send(true);
                            aborted = true;
                            break;
                        }
                    }
                    if aborted {
                        break;
                    }
                }
            }
            Ok(StreamMsg::Done(res)) => {
                if let Err(e) = res
                    && !aborted
                {
                    stream_err = Some(e);
                }
                if !aborted && let Some(ref f) = on_sse {
                    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    for ev in sse_parser.finish(elapsed) {
                        event_count += 1;
                        let ev_js = build_sse_event_js(ctx, &ev)?;
                        let ret: Value = f.call((ev_js,))?;
                        if ret.as_bool() == Some(false) {
                            aborted = true;
                            break;
                        }
                    }
                }
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(cancel_guard);

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let out = Object::new(ctx.clone())?;
    out.set("ok", stream_err.is_none() && (200..300).contains(&status))?;
    out.set("status", i32::from(status))?;
    out.set("statusText", reason.as_str())?;
    out.set("headers", headers_to_js_obj(ctx, &resp_headers)?)?;
    out.set("eventCount", event_count as f64)?;
    out.set("totalBytes", total_bytes as f64)?;
    out.set("elapsedMs", elapsed_ms as f64)?;
    out.set("aborted", aborted)?;
    match stream_err {
        Some(err) => out.set("error", err)?,
        None => out.set("error", Value::new_null(ctx.clone()))?,
    }
    Ok(out.into_value())
}

/// Implements `floatsuite.ws.connect(url, opts?)`.
fn run_ws_connect<'js>(
    ctx: &Ctx<'js>,
    url: String,
    opts_val: Option<Value<'js>>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    inv.ensure_exec_hook_allowed("floatsuite.ws.connect")
        .map_err(|e| throw_err(ctx, e))?;

    let opts_obj = match opts_val {
        Some(v) if v.is_object() => v.into_object().expect("obj"),
        _ => Object::new(ctx.clone())?,
    };
    let headers = collect_headers(&opts_obj)?;
    let timeout_ms = opt_u64(&opts_obj, "timeoutMs", DEFAULT_WS_CONNECT_TIMEOUT_MS)?
        .clamp(100, MAX_STREAM_TIMEOUT_MS);
    let insecure = opt_bool(&opts_obj, "insecure", true)?;
    let mut subprotocols = Vec::new();
    if let Ok(sv) = opts_obj.get::<_, Value>("subprotocols")
        && let Some(arr) = sv.as_array()
    {
        for i in 0..arr.len() {
            if let Ok(el) = arr.get::<Value>(i)
                && let Some(s) = el.as_string()
            {
                let p = s.to_string()?.trim().to_owned();
                if !p.is_empty() {
                    subprotocols.push(p);
                }
            }
        }
    }

    if state.is_dry_run() {
        let mock = state.pop_dry_run_ws_mock(&url);
        if let Some(ref m) = mock
            && let Some(err) = m.error.as_deref().filter(|s| !s.trim().is_empty())
        {
            return Err(throw_err(ctx, err));
        }
        let open_flag = Arc::new(AtomicBool::new(true));
        let queue = Arc::new(std::sync::Mutex::new(
            mock.map(|m| VecDeque::from(m.recv_messages))
                .unwrap_or_default(),
        ));
        let sock = Object::new(ctx.clone())?;
        sock.set("url", url.as_str())?;
        sock.set("status", 101i32)?;
        sock.set("headers", Object::new(ctx.clone())?)?;
        sock.set("dryRun", true)?;
        {
            let f = Arc::clone(&open_flag);
            sock.set(
                "isOpen",
                Function::new(ctx.clone(), move || -> bool { f.load(Ordering::Acquire) })?,
            )?;
        }
        {
            let f = Arc::clone(&open_flag);
            sock.set(
                "send",
                Function::new(ctx.clone(), move |ctx: Ctx<'js>, _data: Value<'js>| -> Result<bool> {
                    if !f.load(Ordering::Acquire) {
                        return Err(throw_err(&ctx, "WebSocket is closed"));
                    }
                    Ok(true)
                })?,
            )?;
        }
        {
            let f = Arc::clone(&open_flag);
            sock.set(
                "sendBinary",
                Function::new(ctx.clone(), move |ctx: Ctx<'js>, _data: Value<'js>| -> Result<bool> {
                    if !f.load(Ordering::Acquire) {
                        return Err(throw_err(&ctx, "WebSocket is closed"));
                    }
                    Ok(true)
                })?,
            )?;
        }
        {
            let f = Arc::clone(&open_flag);
            sock.set(
                "ping",
                Function::new(ctx.clone(), move |ctx: Ctx<'js>, _data: Opt<Value<'js>>| -> Result<bool> {
                    if !f.load(Ordering::Acquire) {
                        return Err(throw_err(&ctx, "WebSocket is closed"));
                    }
                    Ok(true)
                })?,
            )?;
        }
        {
            let q = Arc::clone(&queue);
            let f = Arc::clone(&open_flag);
            sock.set(
                "recv",
                Function::new(ctx.clone(), move |ctx: Ctx<'js>, _ms: Opt<f64>| -> Result<Value<'js>> {
                    if !f.load(Ordering::Acquire) {
                        return Ok(Value::new_null(ctx));
                    }
                    let next = q.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                    match next {
                        Some(msg) => {
                            let o = Object::new(ctx.clone())?;
                            o.set("opcode", "text")?;
                            o.set("text", msg.as_str())?;
                            o.set("bytes", bytes_to_js(&ctx, msg.as_bytes())?)?;
                            o.set("size", msg.len() as f64)?;
                            Ok(o.into_value())
                        }
                        None => Ok(Value::new_null(ctx)),
                    }
                })?,
            )?;
        }
        {
            let f = Arc::clone(&open_flag);
            sock.set(
                "close",
                Function::new(ctx.clone(), move |_code: Opt<i32>, _reason: Opt<String>| -> bool {
                    f.store(false, Ordering::Release);
                    true
                })?,
            )?;
        }
        return Ok(sock.into_value());
    }

    let (scheme, host, port, target_path) =
        parse_url_parts(&url).map_err(|e| throw_err(ctx, e))?;
    let eff_timeout = inv
        .remaining_timeout(timeout_ms)
        .map_err(|e| throw_err(ctx, e))?;

    let mut head = format!("GET {target_path} HTTP/1.1\r\n");
    for (k, v) in &headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !subprotocols.is_empty()
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-protocol"))
    {
        head.push_str(&format!(
            "Sec-WebSocket-Protocol: {}\r\n",
            subprotocols.join(", ")
        ));
    }
    head.push_str("\r\n");

    let target = TargetEndpoint { scheme, host, port };
    let rules = state.network_rules();
    let send_opts = SendOptions {
        timeout: eff_timeout,
        strict_tls: !insecure,
        upstream_rules: Some(rules),
    };

    let (stream, resp) = shared_tokio_runtime()
        .block_on(async { connect_ws_raw(&target, &head, send_opts).await })
        .map_err(|e| throw_err(ctx, format!("floatsuite.ws.connect failed: {e}")))?;

    let (_, parsed_resp_headers) = parse_raw_head_reason_and_headers(&resp.raw_head);
    let resp_headers_obj = headers_to_js_obj(ctx, &parsed_resp_headers)?;
    let stream_slot: Arc<AsyncMutex<Option<BufReader<MaybeTlsStream>>>> =
        Arc::new(AsyncMutex::new(Some(stream.into_inner())));
    let open_flag = Arc::new(AtomicBool::new(true));

    let sock = Object::new(ctx.clone())?;
    sock.set("url", url.as_str())?;
    sock.set("status", i32::from(resp.status_code))?;
    sock.set("headers", resp_headers_obj)?;

    {
        let f = Arc::clone(&open_flag);
        sock.set(
            "isOpen",
            Function::new(ctx.clone(), move || -> bool { f.load(Ordering::Acquire) })?,
        )?;
    }

    {
        let slot = Arc::clone(&stream_slot);
        let f = Arc::clone(&open_flag);
        let inv_s = inv.clone();
        sock.set(
            "send",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<bool> {
                inv_s
                    .ensure_exec_hook_allowed("ws.send")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (opcode, bytes) = if let Some(s) = val.as_string() {
                    (WsOpcode::Text, s.to_string()?.into_bytes())
                } else {
                    (WsOpcode::Binary, value_to_bytes(&ctx, val)?)
                };
                let slot_c = Arc::clone(&slot);
                let f_c = Arc::clone(&f);
                shared_tokio_runtime()
                    .block_on(async move {
                        let mut guard = slot_c.lock().await;
                        let Some(ws) = guard.as_mut() else {
                            return Err("WebSocket is closed".to_owned());
                        };
                        if let Err(e) = write_ws_frame(ws, opcode, &bytes, true, true, false).await {
                            *guard = None;
                            f_c.store(false, Ordering::Release);
                            return Err(format!("ws.send failed: {e}"));
                        }
                        Ok(())
                    })
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(true)
            })?,
        )?;
    }

    {
        let slot = Arc::clone(&stream_slot);
        let f = Arc::clone(&open_flag);
        let inv_s = inv.clone();
        sock.set(
            "sendBinary",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<bool> {
                inv_s
                    .ensure_exec_hook_allowed("ws.sendBinary")
                    .map_err(|e| throw_err(&ctx, e))?;
                let bytes = value_to_bytes(&ctx, val)?;
                let slot_c = Arc::clone(&slot);
                let f_c = Arc::clone(&f);
                shared_tokio_runtime()
                    .block_on(async move {
                        let mut guard = slot_c.lock().await;
                        let Some(ws) = guard.as_mut() else {
                            return Err("WebSocket is closed".to_owned());
                        };
                        if let Err(e) =
                            write_ws_frame(ws, WsOpcode::Binary, &bytes, true, true, false).await
                        {
                            *guard = None;
                            f_c.store(false, Ordering::Release);
                            return Err(format!("ws.sendBinary failed: {e}"));
                        }
                        Ok(())
                    })
                    .map_err(|e| throw_err(&ctx, e))?;
                Ok(true)
            })?,
        )?;
    }

    {
        let slot = Arc::clone(&stream_slot);
        let f = Arc::clone(&open_flag);
        let inv_s = inv.clone();
        sock.set(
            "ping",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, val: Opt<Value<'js>>| -> Result<bool> {
                    inv_s
                        .ensure_exec_hook_allowed("ws.ping")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let bytes = match val.0 {
                        Some(v) if !v.is_undefined() && !v.is_null() => value_to_bytes(&ctx, v)?,
                        _ => Vec::new(),
                    };
                    if bytes.len() > MAX_WS_CONTROL_PAYLOAD_BYTES {
                        return Err(throw_err(
                            &ctx,
                            format!(
                                "ws.ping payload exceeds RFC 6455 limit of {MAX_WS_CONTROL_PAYLOAD_BYTES} bytes"
                            ),
                        ));
                    }
                    let slot_c = Arc::clone(&slot);
                    let f_c = Arc::clone(&f);
                    shared_tokio_runtime()
                        .block_on(async move {
                            let mut guard = slot_c.lock().await;
                            let Some(ws) = guard.as_mut() else {
                                return Err("WebSocket is closed".to_owned());
                            };
                            if let Err(e) =
                                write_ws_frame(ws, WsOpcode::Ping, &bytes, true, true, false).await
                            {
                                *guard = None;
                                f_c.store(false, Ordering::Release);
                                return Err(format!("ws.ping failed: {e}"));
                            }
                            Ok(())
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                    Ok(true)
                },
            )?,
        )?;
    }

    {
        let slot = Arc::clone(&stream_slot);
        let f = Arc::clone(&open_flag);
        let inv_r = inv.clone();
        sock.set(
            "recv",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, timeout_opt: Opt<f64>| -> Result<Value<'js>> {
                    inv_r
                        .ensure_exec_hook_allowed("ws.recv")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let req_ms = timeout_opt
                        .0
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .map_or(DEFAULT_WS_RECV_TIMEOUT_MS, |v| (v as u64).clamp(20, MAX_STREAM_TIMEOUT_MS));
                    let eff = inv_r
                        .remaining_timeout(req_ms)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let slot_c = Arc::clone(&slot);
                    let f_c = Arc::clone(&f);
                    let inv_cancel = inv_r.clone();
                    let frame_opt = shared_tokio_runtime()
                        .block_on(async move {
                            let mut guard = slot_c.lock().await;
                            let Some(ws) = guard.as_mut() else {
                                return Ok(None);
                            };
                            let deadline = tokio::time::Instant::now() + eff;
                            let mut frag_opcode: Option<WsOpcode> = None;
                            let mut frag_buf: Vec<u8> = Vec::new();
                            loop {
                                if inv_cancel.is_cancelled() {
                                    *guard = None;
                                    f_c.store(false, Ordering::Release);
                                    return Err("ws.recv cancelled".to_owned());
                                }
                                let rem = deadline
                                    .saturating_duration_since(tokio::time::Instant::now());
                                if rem.is_zero() {
                                    if frag_opcode.is_some() {
                                        *guard = None;
                                        f_c.store(false, Ordering::Release);
                                        return Err(
                                            "ws.recv timed out mid-fragmented message".to_owned()
                                        );
                                    }
                                    return Ok(None);
                                }
                                // Keep `read_ws_frame` pinned across 50ms cancellation ticks so
                                // cancel checks never drop a partially-read frame mid-stream.
                                let read_res = {
                                    let mut read_fut =
                                        std::pin::pin!(read_ws_frame(ws, MAX_WS_CAPTURE_BYTES));
                                    loop {
                                        let now = tokio::time::Instant::now();
                                        if inv_cancel.is_cancelled() {
                                            break Err("cancelled");
                                        }
                                        if now >= deadline {
                                            break Err("timeout");
                                        }
                                        let step = deadline
                                            .saturating_duration_since(now)
                                            .min(Duration::from_millis(50));
                                        tokio::select! {
                                            res = &mut read_fut => break Ok(res),
                                            () = tokio::time::sleep(step) => {}
                                        }
                                    }
                                };
                                match read_res {
                                    Ok(Ok(Some(frame))) => {
                                        if frame.opcode == WsOpcode::Ping {
                                            let _ = write_ws_frame(
                                                ws,
                                                WsOpcode::Pong,
                                                &frame.payload,
                                                true,
                                                true,
                                                false,
                                            )
                                            .await;
                                            continue;
                                        }
                                        if frame.opcode == WsOpcode::Pong {
                                            continue;
                                        }
                                        if frame.opcode == WsOpcode::Close {
                                            let echo_code = if frame.payload.len() >= 2 {
                                                &frame.payload[..2]
                                            } else {
                                                &1000u16.to_be_bytes()[..]
                                            };
                                            let _ = write_ws_frame(
                                                ws,
                                                WsOpcode::Close,
                                                echo_code,
                                                true,
                                                true,
                                                false,
                                            )
                                            .await;
                                            *guard = None;
                                            f_c.store(false, Ordering::Release);
                                            return Ok(Some((WsOpcode::Close, frame.payload)));
                                        }
                                        if frame.opcode == WsOpcode::Continuation {
                                            let Some(op) = frag_opcode else {
                                                *guard = None;
                                                f_c.store(false, Ordering::Release);
                                                return Err(
                                                    "ws.recv protocol error: unexpected continuation frame"
                                                        .to_owned(),
                                                );
                                            };
                                            if frag_buf.len().saturating_add(frame.payload.len())
                                                > MAX_WS_CAPTURE_BYTES
                                            {
                                                *guard = None;
                                                f_c.store(false, Ordering::Release);
                                                return Err(
                                                    "ws.recv fragmented message exceeded max size"
                                                        .to_owned(),
                                                );
                                            }
                                            frag_buf.extend_from_slice(&frame.payload);
                                            if frame.fin {
                                                return Ok(Some((op, frag_buf)));
                                            }
                                            continue;
                                        }
                                        if frag_opcode.is_some() {
                                            *guard = None;
                                            f_c.store(false, Ordering::Release);
                                            return Err(
                                                "ws.recv protocol error: interleaved data frame during fragmentation"
                                                    .to_owned(),
                                            );
                                        }
                                        if !frame.fin {
                                            frag_opcode = Some(frame.opcode);
                                            frag_buf = frame.payload;
                                            continue;
                                        }
                                        return Ok(Some((frame.opcode, frame.payload)));
                                    }
                                    Ok(Ok(None)) => {
                                        *guard = None;
                                        f_c.store(false, Ordering::Release);
                                        return Ok(None);
                                    }
                                    Ok(Err(e)) => {
                                        *guard = None;
                                        f_c.store(false, Ordering::Release);
                                        return Err(format!("ws.recv failed: {e}"));
                                    }
                                    Err("cancelled") => {
                                        *guard = None;
                                        f_c.store(false, Ordering::Release);
                                        return Err("ws.recv cancelled".to_owned());
                                    }
                                    Err(_) => {
                                        if frag_opcode.is_some() {
                                            *guard = None;
                                            f_c.store(false, Ordering::Release);
                                            return Err(
                                                "ws.recv timed out mid-fragmented message"
                                                    .to_owned(),
                                            );
                                        }
                                        return Ok(None);
                                    }
                                }
                            }
                        })
                        .map_err(|e| throw_err(&ctx, e))?;
                    match frame_opt {
                        Some((opcode, payload)) => {
                            let o = Object::new(ctx.clone())?;
                            o.set(
                                "opcode",
                                match opcode {
                                    WsOpcode::Text => "text",
                                    WsOpcode::Binary => "binary",
                                    WsOpcode::Close => "close",
                                    other => other.label(),
                                },
                            )?;
                            o.set("text", String::from_utf8_lossy(&payload).as_ref())?;
                            o.set("bytes", bytes_to_js(&ctx, &payload)?)?;
                            o.set("size", payload.len() as f64)?;
                            Ok(o.into_value())
                        }
                        None => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }

    {
        let slot = Arc::clone(&stream_slot);
        let f = Arc::clone(&open_flag);
        sock.set(
            "close",
            Function::new(
                ctx.clone(),
                move |code_opt: Opt<i32>, reason_opt: Opt<String>| -> bool {
                    let code = code_opt.0.unwrap_or(1000).clamp(1000, 4999) as u16;
                    let reason = reason_opt.0.unwrap_or_default();
                    let mut payload = code.to_be_bytes().to_vec();
                    // RFC 6455 §5.5: control frame payload max is 125 bytes (2B status code + <= 123B UTF-8 reason).
                    payload.extend_from_slice(truncate_utf8_bytes(
                        &reason,
                        MAX_WS_CONTROL_PAYLOAD_BYTES - 2,
                    ));
                    let slot_c = Arc::clone(&slot);
                    let f_c = Arc::clone(&f);
                    shared_tokio_runtime().block_on(async move {
                        let mut guard = slot_c.lock().await;
                        if let Some(ws) = guard.as_mut() {
                            let _ = write_ws_frame(ws, WsOpcode::Close, &payload, true, true, false).await;
                        }
                        *guard = None;
                        f_c.store(false, Ordering::Release);
                    });
                    true
                },
            )?,
        )?;
    }

    Ok(sock.into_value())
}

/// Installs `floatsuite.http.stream` and `floatsuite.ws.connect` onto `fs_obj`.
pub(crate) fn install_ws_sse_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<()> {
    if let Ok(http) = fs_obj.get::<_, Object>("http") {
        let inv_s = inv.clone();
        let state_s = state.clone();
        http.set(
            "stream",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, first: Value<'js>, second: Opt<Value<'js>>| -> Result<Value<'js>> {
                    run_http_stream(&ctx, first, second.0, &inv_s, &state_s)
                },
            )?,
        )?;
    }

    let ws = Object::new(ctx.clone())?;
    {
        let inv_w = inv;
        let state_w = state;
        ws.set(
            "connect",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, url: String, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    run_ws_connect(&ctx, url, opts.0, &inv_w, &state_w)
                },
            )?,
        )?;
    }
    fs_obj.set("ws", ws)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use floatsuite_core::ws_wire::{
        MAX_WS_CAPTURE_BYTES, WsOpcode, compute_ws_accept_key, read_ws_frame, write_ws_frame,
    };
    use tokio::io::{AsyncWriteExt, BufReader};

    use crate::manager::PluginManager;

    fn write_bundle(dir: &std::path::Path, id: &str, code: &str) {
        let pdir = dir.join(format!("{id}.plugin"));
        std::fs::create_dir_all(&pdir).expect("mkdir plugin");
        std::fs::write(pdir.join("index.js"), code).expect("write index.js");
    }

    #[test]
    fn http_stream_receives_live_sse_events_and_supports_early_abort() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind sse");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = concat!(
                    "event: token\nid: 1\ndata: hello\n\n",
                    "event: token\nid: 2\ndata: world\n\n",
                    "event: done\nid: 3\ndata: bye\n\n",
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_dir = tmp.path().join("global");
        let ws_dir = tmp.path().join("ws_plugins");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();

        let code = format!(
            r#"
export const manifest = {{ id: "sse-live-test", name: "SSE Live Test" }};
export function onEvent(id) {{
  if (id === "full") {{
    let headStatus = 0;
    const events = [];
    const chunks = [];
    const res = floatsuite.http.stream("http://127.0.0.1:{port}/sse", {{
      onHead(h) {{ headStatus = h.status; }},
      onChunk(c) {{ chunks.push(c.text.length); }},
      onSseEvent(ev) {{ events.push(ev.event + ":" + ev.id + ":" + ev.data); }},
    }});
    if (!res.ok || headStatus !== 200 || res.aborted || res.eventCount !== 3) {{
      throw new Error("unexpected full stream res: " + JSON.stringify(res));
    }}
    if (events.join("|") !== "token:1:hello|token:2:world|done:3:bye") {{
      throw new Error("unexpected events: " + events.join("|"));
    }}
    if (chunks.length === 0) throw new Error("expected onChunk calls");
    return {{ notify: "full-ok" }};
  }}
  if (id === "abort") {{
    const events = [];
    const res = floatsuite.http.stream("http://127.0.0.1:{port}/sse", {{
      onSseEvent(ev) {{
        events.push(ev.data);
        if (events.length >= 2) return false;
      }},
    }});
    if (!res.aborted || res.eventCount !== 2 || events.join(",") !== "hello,world") {{
      throw new Error("unexpected abort res: " + JSON.stringify(res) + " events=" + events.join(","));
    }}
    return {{ notify: "abort-ok" }};
  }}
  return {{}};
}}
"#
        );
        write_bundle(&ws_dir, "sse-live-test", &code);

        let mgr = PluginManager::new(global_dir);
        let rep = mgr.reload(Some(&ws_dir), &[]);
        assert_eq!(rep.errors, 0, "reload errors: {rep:?}");

        let eff1 = mgr
            .dispatch_plugin_event(
                "sse-live-test",
                "full",
                serde_json::json!({}),
                crate::types::PluginUiContext::default(),
            )
            .expect("full event");
        assert_eq!(eff1.effects.notify.as_deref(), Some("full-ok"));

        let eff2 = mgr
            .dispatch_plugin_event(
                "sse-live-test",
                "abort",
                serde_json::json!({}),
                crate::types::PluginUiContext::default(),
            )
            .expect("abort event");
        assert_eq!(eff2.effects.notify.as_deref(), Some("abort-ok"));

        let _ = server.join();
    }

    #[test]
    fn ws_connect_roundtrips_text_and_binary_against_live_server() {
        let std_listener = TcpListener::bind("127.0.0.1:0").expect("bind ws");
        let port = std_listener.local_addr().expect("addr").port();
        std_listener
            .set_nonblocking(true)
            .expect("nonblocking");

        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio rt");
            rt.block_on(async move {
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let (mut sock, _) = listener.accept().await.expect("accept ws");
                let mut reader = BufReader::new(&mut sock);
                let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                    .await
                    .expect("read head")
                    .expect("head bytes");
                let key = String::from_utf8_lossy(&req_head)
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| v.trim().to_owned())
                    })
                    .expect("sec-websocket-key");
                let accept = compute_ws_accept_key(&key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
                reader.get_mut().flush().await.unwrap();

                let f1 = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(f1.opcode, WsOpcode::Text);
                assert_eq!(f1.payload, b"hello-ws");
                write_ws_frame(
                    reader.get_mut(),
                    WsOpcode::Text,
                    b"echo:hello-ws",
                    false,
                    true,
                    false,
                )
                .await
                .unwrap();

                let f2 = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(f2.opcode, WsOpcode::Binary);
                assert_eq!(f2.payload, vec![1u8, 2, 3, 4]);
                write_ws_frame(
                    reader.get_mut(),
                    WsOpcode::Binary,
                    &[4u8, 3, 2, 1],
                    false,
                    true,
                    false,
                )
                .await
                .unwrap();

                let _ = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES).await;
            });
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_dir = tmp.path().join("global");
        let ws_dir = tmp.path().join("ws_plugins");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();

        let code = format!(
            r#"
export const manifest = {{ id: "ws-live-test", name: "WS Live Test" }};
export function onEvent(id) {{
  if (id !== "run") return {{}};
  const ws = floatsuite.ws.connect("ws://127.0.0.1:{port}/echo", {{ timeoutMs: 3000 }});
  if (ws.status !== 101 || !ws.isOpen()) throw new Error("ws not open");
  ws.send("hello-ws");
  const m1 = ws.recv(2000);
  if (!m1 || m1.opcode !== "text" || m1.text !== "echo:hello-ws") {{
    throw new Error("bad text reply: " + JSON.stringify(m1));
  }}
  ws.sendBinary(new Uint8Array([1, 2, 3, 4]));
  const m2 = ws.recv(2000);
  if (!m2 || m2.opcode !== "binary" || m2.size !== 4 || m2.bytes[0] !== 4 || m2.bytes[3] !== 1) {{
    throw new Error("bad binary reply: " + JSON.stringify(m2));
  }}
  ws.close(1000, "done");
  if (ws.isOpen()) throw new Error("ws must be closed after close()");
  return {{ notify: "ws-live-ok" }};
}}
"#
        );
        write_bundle(&ws_dir, "ws-live-test", &code);

        let mgr = PluginManager::new(global_dir);
        let rep = mgr.reload(Some(&ws_dir), &[]);
        assert_eq!(rep.errors, 0, "reload errors: {rep:?}");

        let eff = mgr
            .dispatch_plugin_event(
                "ws-live-test",
                "run",
                serde_json::json!({}),
                crate::types::PluginUiContext::default(),
            )
            .expect("ws run event");
        assert_eq!(eff.effects.notify.as_deref(), Some("ws-live-ok"));

        let _ = server.join();
    }

    #[test]
    fn ws_connect_reassembles_fragmented_frames_with_interleaved_ping_and_caps_control_payloads() {
        let std_listener = TcpListener::bind("127.0.0.1:0").expect("bind ws frag");
        let port = std_listener.local_addr().expect("addr").port();
        std_listener.set_nonblocking(true).expect("nonblocking");

        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio rt");
            rt.block_on(async move {
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let (mut sock, _) = listener.accept().await.expect("accept ws");
                let mut reader = BufReader::new(&mut sock);
                let req_head = floatsuite_core::http_wire::read_head_bytes(&mut reader)
                    .await
                    .unwrap()
                    .unwrap();
                let key = String::from_utf8_lossy(&req_head)
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| v.trim().to_owned())
                    })
                    .expect("sec-websocket-key");
                let accept = compute_ws_accept_key(&key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
                reader.get_mut().flush().await.unwrap();

                // Send 3-fragment Text message with an interleaved Ping frame.
                write_ws_frame(reader.get_mut(), WsOpcode::Text, b"part1-", false, false, false)
                    .await
                    .unwrap();
                write_ws_frame(reader.get_mut(), WsOpcode::Ping, b"hb", false, true, false)
                    .await
                    .unwrap();
                write_ws_frame(
                    reader.get_mut(),
                    WsOpcode::Continuation,
                    b"part2-",
                    false,
                    false,
                    false,
                )
                .await
                .unwrap();
                write_ws_frame(
                    reader.get_mut(),
                    WsOpcode::Continuation,
                    b"part3",
                    false,
                    true,
                    false,
                )
                .await
                .unwrap();

                // Client must reply with Pong("hb"), then a truncated <= 125-byte Close frame.
                let pong = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pong.opcode, WsOpcode::Pong);
                assert_eq!(pong.payload, b"hb");

                let close = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(close.opcode, WsOpcode::Close);
                assert!(
                    close.payload.len() <= 125,
                    "close payload must respect RFC 6455 125B limit, got {}",
                    close.payload.len()
                );
                assert!(
                    std::str::from_utf8(&close.payload[2..]).is_ok(),
                    "truncated close reason must remain valid UTF-8"
                );
            });
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let global_dir = tmp.path().join("global");
        let ws_dir = tmp.path().join("ws_plugins");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();

        let code = format!(
            r#"
export const manifest = {{ id: "ws-frag-test", name: "WS Frag Test" }};
export function onEvent(id) {{
  if (id !== "run") return {{}};
  const ws = floatsuite.ws.connect("ws://127.0.0.1:{port}/frag", {{ timeoutMs: 3000 }});
  const msg = ws.recv(2000);
  if (!msg || msg.opcode !== "text" || msg.text !== "part1-part2-part3") {{
    throw new Error("fragment reassembly failed: " + JSON.stringify(msg));
  }}
  let pingRejected = false;
  try {{ ws.ping("x".repeat(126)); }} catch (_) {{ pingRejected = true; }}
  if (!pingRejected) throw new Error("ws.ping > 125B must throw");
  // Multi-byte UTF-8 close reason > 123 bytes must truncate cleanly on char boundary.
  ws.close(1000, "中".repeat(60));

  let badPortThrew = false;
  try {{ floatsuite.http.stream("http://127.0.0.1:notaport/sse"); }} catch (_) {{ badPortThrew = true; }}
  if (!badPortThrew) throw new Error("invalid port must throw");

  return {{ notify: "ws-frag-ok" }};
}}
"#
        );
        write_bundle(&ws_dir, "ws-frag-test", &code);

        let mgr = PluginManager::new(global_dir);
        let rep = mgr.reload(Some(&ws_dir), &[]);
        assert_eq!(rep.errors, 0, "reload errors: {rep:?}");

        let eff = mgr
            .dispatch_plugin_event(
                "ws-frag-test",
                "run",
                serde_json::json!({}),
                crate::types::PluginUiContext::default(),
            )
            .expect("ws frag run");
        assert_eq!(eff.effects.notify.as_deref(), Some("ws-frag-ok"));

        let _ = server.join();
    }
}
