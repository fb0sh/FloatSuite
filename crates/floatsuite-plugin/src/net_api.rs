//! Unrestricted active network APIs for QuickJS plugins:
//! - `fs.http.{request, get, post, put, delete, head, patch, options, raw, batch}`
//! - `globalThis.fetch(url, init?)`
//! - `fs.net.{tcpSend, tlsSend, udpSend, probePort}`
//! - `fs.dns.lookup(host)`
//!
//! Powered by a shared Tokio multi-thread runtime with cooperative cancellation,
//! hook-deadline clamping, `render()` purity guard, and `DryRun` synthetic responses.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RawHttpResponse, TargetEndpoint, apply_auto_content_length,
    decompress_body_prefix, parse_response_head, read_raw_response,
};
use floatsuite_core::repeater::{
    SendOptions, build_tls_client_config, send_raw_request_with_overrides,
};
use floatsuite_core::storage::NewHistoryEntry;
use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;

use crate::host_api::{
    ActiveInvocationContext, PluginHostEvent, PluginStateStore, bytes_to_js, throw_err,
    value_to_bytes,
};

const DEFAULT_HTTP_TIMEOUT_MS: u64 = 10_000;
const MAX_HTTP_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_MAX_RESPONSE_BYTES: usize = MAX_CAPTURE_BODY_BYTES;
const HARD_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BATCH_REQUESTS: usize = 2_000;
const MAX_BATCH_CONCURRENCY: usize = 64;
const DEFAULT_BATCH_CONCURRENCY: usize = 10;
const DEFAULT_NET_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_NET_READ_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_NET_MAX_BYTES: usize = 1024 * 1024;
const HARD_NET_MAX_BYTES: usize = 16 * 1024 * 1024;
const PLUGIN_INTERNAL_HEADER: &str = "X-FloatSuite-Plugin-Internal";

static SHARED_TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Shared multi-threaded Tokio runtime backing plugin active network operations.
pub(crate) fn shared_tokio_runtime() -> &'static tokio::runtime::Runtime {
    SHARED_TOKIO_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("floatsuite-plugin-net")
            .enable_all()
            .build()
            .expect("failed to build shared plugin Tokio runtime")
    })
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    scheme: String,
    host: String,
    port: u16,
    path: String,
    query: String,
}

impl ParsedUrl {
    fn full_url(&self) -> String {
        let default_port = if self.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let host_part = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let authority = if self.port == default_port {
            host_part
        } else {
            format!("{host_part}:{}", self.port)
        };
        if self.query.is_empty() {
            format!("{}://{}{}", self.scheme, authority, self.path)
        } else {
            format!("{}://{}{}?{}", self.scheme, authority, self.path, self.query)
        }
    }

    fn target_path_and_query(&self) -> String {
        if self.query.is_empty() {
            self.path.clone()
        } else {
            format!("{}?{}", self.path, self.query)
        }
    }

    fn host_header_value(&self) -> String {
        let default_port = if self.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let host_part = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port {
            host_part
        } else {
            format!("{host_part}:{}", self.port)
        }
    }
}

fn parse_http_url(raw: &str) -> std::result::Result<ParsedUrl, String> {
    let trimmed = raw.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https".to_owned(), r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http".to_owned(), r)
    } else if let Some(idx) = trimmed.find("://") {
        let sc = trimmed[..idx].to_ascii_lowercase();
        if sc == "http" || sc == "https" {
            (sc, &trimmed[idx + 3..])
        } else {
            return Err(format!("unsupported URL scheme '{sc}'"));
        }
    } else {
        return Err(format!("invalid URL '{trimmed}': expected http:// or https://"));
    };

    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("invalid URL '{trimmed}': missing host"));
    }
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if scheme == "https" { 443 } else { 80 };

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 host in URL '{trimmed}'"))?;
        let ipv6 = &after_bracket[..end];
        let rem = &after_bracket[end + 1..];
        let port = if let Some(port_str) = rem.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{port_str}' in URL '{trimmed}'"))?
        } else if rem.is_empty() {
            default_port
        } else {
            return Err(format!("invalid authority '{authority}'"));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{p}' in URL '{trimmed}'"))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };
    if port == 0 {
        return Err(format!("invalid port '0' in URL '{trimmed}'"));
    }
    if host.is_empty() {
        return Err(format!("invalid URL '{trimmed}': empty host"));
    }

    let (path, query) = if let Some(q) = path_and_query.strip_prefix('?') {
        ("/".to_owned(), q.to_owned())
    } else if let Some((p, q)) = path_and_query.split_once('?') {
        (
            if p.is_empty() {
                "/".to_owned()
            } else {
                p.to_owned()
            },
            q.to_owned(),
        )
    } else if path_and_query.is_empty() {
        ("/".to_owned(), String::new())
    } else {
        (path_and_query.to_owned(), String::new())
    };

    Ok(ParsedUrl {
        scheme,
        host,
        port,
        path,
        query,
    })
}

fn format_host_for_authority(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn parse_valid_port<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    default: Option<u16>,
    api_name: &str,
) -> Result<u16> {
    let v: Value = obj.get("port")?;
    if v.is_undefined() || v.is_null() {
        return default.ok_or_else(|| throw_err(ctx, format!("{api_name} requires valid 'port'")));
    }
    let raw: Option<i64> = if let Some(i) = v.as_int() {
        Some(i64::from(i))
    } else if let Some(f) = v.as_float()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= i64::MIN as f64
        && f <= i64::MAX as f64
    {
        Some(f as i64)
    } else {
        None
    };
    match raw {
        Some(p) if (1..=65535).contains(&p) => Ok(p as u16),
        _ => Err(throw_err(
            ctx,
            format!("{api_name}: invalid port (must be an integer in 1..=65535)"),
        )),
    }
}

fn resolve_redirect_url(base: &ParsedUrl, location: &str) -> std::result::Result<ParsedUrl, String> {
    let loc = location.trim();
    if loc
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
        || loc
            .as_bytes()
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        return parse_http_url(loc);
    }
    if let Some(rest) = loc.strip_prefix("//") {
        return parse_http_url(&format!("{}://{rest}", base.scheme));
    }
    let loc = loc.split('#').next().unwrap_or(loc);
    let (path, query) = if loc.starts_with('/') {
        match loc.split_once('?') {
            Some((p, q)) => (p.to_owned(), q.to_owned()),
            None => (loc.to_owned(), String::new()),
        }
    } else if let Some(q) = loc.strip_prefix('?') {
        (base.path.clone(), q.to_owned())
    } else {
        let dir = match base.path.rfind('/') {
            Some(idx) => &base.path[..=idx],
            None => "/",
        };
        let joined = format!("{dir}{loc}");
        match joined.split_once('?') {
            Some((p, q)) => (p.to_owned(), q.to_owned()),
            None => (joined, String::new()),
        }
    };
    Ok(ParsedUrl {
        scheme: base.scheme.clone(),
        host: base.host.clone(),
        port: base.port,
        path,
        query,
    })
}

#[derive(Debug, Clone)]
enum ProxySpec {
    None,
    External(ParsedUrl),
    LocalInternal(ParsedUrl),
}

#[derive(Debug, Clone)]
enum HttpRequestKind {
    Structured {
        url: ParsedUrl,
        method: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        auto_content_length: bool,
    },
    Raw {
        target: TargetEndpoint,
        method: String,
        path: String,
        query: String,
        raw_wire: Vec<u8>,
        auto_content_length: bool,
    },
}

#[derive(Debug, Clone)]
struct HttpRequestSpec {
    kind: HttpRequestKind,
    timeout_ms: u64,
    follow_redirects: bool,
    max_redirects: usize,
    insecure: bool,
    sni: Option<String>,
    connect_host: Option<String>,
    record_to_history: bool,
    history_tags: Vec<String>,
    proxy: ProxySpec,
    decompress: bool,
    max_response_bytes: usize,
}

#[derive(Debug, Clone)]
struct RedirectHop {
    status: u16,
    location: String,
}

#[derive(Debug, Clone)]
struct CompletedHttpResponse {
    ok: bool,
    status: u16,
    status_text: String,
    http_version: String,
    url: String,
    headers_list: Vec<(String, String)>,
    body_bytes: Vec<u8>,
    raw_head: String,
    raw_bytes: Vec<u8>,
    duration_ms: u64,
    redirects: Vec<RedirectHop>,
    truncated: bool,
    error: Option<String>,
}

impl CompletedHttpResponse {
    fn from_error(url: String, error: String, duration_ms: u64) -> Self {
        Self {
            ok: false,
            status: 0,
            status_text: String::new(),
            http_version: String::new(),
            url,
            headers_list: Vec::new(),
            body_bytes: Vec::new(),
            raw_head: String::new(),
            raw_bytes: Vec::new(),
            duration_ms,
            redirects: Vec::new(),
            truncated: false,
            error: Some(error),
        }
    }

    fn dry_run(url: String) -> Self {
        let raw_head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-FloatSuite-Dry-Run: 1\r\nContent-Length: 0".to_owned();
        let raw_bytes = format!("{raw_head}\r\n\r\n").into_bytes();
        Self {
            ok: true,
            status: 200,
            status_text: "OK".to_owned(),
            http_version: "HTTP/1.1".to_owned(),
            url,
            headers_list: vec![
                ("Content-Type".to_owned(), "text/plain".to_owned()),
                ("X-FloatSuite-Dry-Run".to_owned(), "1".to_owned()),
                ("Content-Length".to_owned(), "0".to_owned()),
            ],
            body_bytes: Vec::new(),
            raw_head,
            raw_bytes,
            duration_ms: 0,
            redirects: Vec::new(),
            truncated: false,
            error: None,
        }
    }
}

fn parse_headers_from_js<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    if val.is_undefined() || val.is_null() {
        return Ok(out);
    }
    if let Some(arr) = val.as_array() {
        for idx in 0..arr.len() {
            let item: Value = arr.get(idx)?;
            if let Some(pair) = item.as_array()
                && pair.len() >= 2
            {
                let k: String = pair.get(0)?;
                let v: Value = pair.get(1)?;
                let v_str = js_val_to_string(ctx, v)?;
                out.push((k, v_str));
            }
        }
        return Ok(out);
    }
    let Some(obj) = val.as_object() else {
        return Err(throw_err(ctx, "headers must be an object or [name, value] array"));
    };
    for prop in obj.props::<String, Value>() {
        let (k, v) = prop?;
        if v.is_undefined() || v.is_null() {
            continue;
        }
        if let Some(arr) = v.as_array() {
            for idx in 0..arr.len() {
                let elem: Value = arr.get(idx)?;
                out.push((k.clone(), js_val_to_string(ctx, elem)?));
            }
        } else {
            out.push((k, js_val_to_string(ctx, v)?));
        }
    }
    Ok(out)
}

fn js_val_to_string<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> Result<String> {
    if let Some(s) = v.as_string() {
        return s.to_string();
    }
    if let Some(b) = v.as_bool() {
        return Ok(b.to_string());
    }
    if let Some(i) = v.as_int() {
        return Ok(i.to_string());
    }
    if let Some(f) = v.as_float() {
        return Ok(f.to_string());
    }
    if let Some(js) = ctx.json_stringify(v)? {
        return js.to_string();
    }
    Ok(String::new())
}

fn opt_string<'js>(obj: &Object<'js>, key: &str) -> Result<Option<String>> {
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

fn parse_proxy_spec<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    state: &PluginStateStore,
) -> Result<ProxySpec> {
    let v: Value = obj.get("proxy")?;
    if v.is_undefined() || v.is_null() {
        return Ok(ProxySpec::None);
    }
    if let Some(b) = v.as_bool() {
        if !b {
            return Ok(ProxySpec::None);
        }
        if state.is_dry_run() {
            let synthetic = ParsedUrl {
                scheme: "http".to_owned(),
                host: "127.0.0.1".to_owned(),
                port: 8080,
                path: "/".to_owned(),
                query: String::new(),
            };
            return Ok(ProxySpec::LocalInternal(synthetic));
        }
        let Some(addr) = state.proxy_addr() else {
            return Err(throw_err(
                ctx,
                "proxy: true requested, but local proxy is not running; pass recordToHistory: true to log without proxy",
            ));
        };
        let normalized = if addr.contains("://") {
            addr
        } else {
            format!("http://{addr}")
        };
        let parsed = parse_http_url(&normalized).map_err(|e| throw_err(ctx, e))?;
        return Ok(ProxySpec::LocalInternal(parsed));
    }
    if let Some(s) = v.as_string() {
        let raw = s.to_string()?;
        if raw.trim().is_empty() {
            return Ok(ProxySpec::None);
        }
        let normalized = if raw.contains("://") {
            raw
        } else {
            format!("http://{raw}")
        };
        let parsed = parse_http_url(&normalized).map_err(|e| throw_err(ctx, e))?;
        return Ok(ProxySpec::External(parsed));
    }
    Err(throw_err(ctx, "proxy must be a URL string or boolean"))
}

fn parse_history_tags<'js>(obj: &Object<'js>, plugin_id: &str) -> Result<Vec<String>> {
    let v: Value = obj.get("historyTags")?;
    if let Some(arr) = v.as_array() {
        let mut tags = Vec::new();
        for idx in 0..arr.len() {
            let elem: Value = arr.get(idx)?;
            if let Some(s) = elem.as_string() {
                tags.push(s.to_string()?);
            }
        }
        return Ok(tags);
    }
    if plugin_id.is_empty() {
        Ok(vec!["plugin".to_owned()])
    } else {
        Ok(vec![format!("plugin:{plugin_id}")])
    }
}

fn parse_request_spec<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    default_method: Option<&str>,
    default_timeout_ms: u64,
    default_record_history: bool,
    plugin_id: &str,
    state: &PluginStateStore,
) -> Result<HttpRequestSpec> {
    let obj = if let Some(s) = val.as_string() {
        let o = Object::new(ctx.clone())?;
        o.set("url", s.to_string()?)?;
        o
    } else if let Some(o) = val.as_object() {
        o.clone()
    } else {
        return Err(throw_err(ctx, "request options must be an object or URL string"));
    };

    let timeout_ms = opt_u64(&obj, "timeoutMs", default_timeout_ms)?
        .clamp(50, MAX_HTTP_TIMEOUT_MS);
    let follow_redirects = opt_bool(&obj, "followRedirects", false)?;
    let max_redirects = (opt_u64(&obj, "maxRedirects", 5)? as usize).min(20);
    let insecure = opt_bool(&obj, "insecure", true)?;
    let sni = opt_string(&obj, "sni")?;
    let connect_host = opt_string(&obj, "connectHost")?;
    let record_to_history = opt_bool(&obj, "recordToHistory", default_record_history)?;
    let history_tags = parse_history_tags(&obj, plugin_id)?;
    let proxy = parse_proxy_spec(ctx, &obj, state)?;
    let decompress = opt_bool(&obj, "decompress", true)?;
    let max_response_bytes = (opt_u64(&obj, "maxResponseBytes", DEFAULT_MAX_RESPONSE_BYTES as u64)?
        as usize)
        .clamp(1024, HARD_MAX_RESPONSE_BYTES);

    let raw_val: Value = obj.get("raw")?;
    if !raw_val.is_undefined() && !raw_val.is_null() {
        let raw_wire = value_to_bytes(ctx, raw_val)?;
        let scheme = opt_string(&obj, "scheme")?
            .unwrap_or_else(|| "http".to_owned())
            .to_ascii_lowercase();
        let host = opt_string(&obj, "host")?
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| throw_err(ctx, "fs.http.raw requires non-empty 'host'"))?;
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let port = parse_valid_port(ctx, &obj, Some(default_port), "fs.http.raw")?;
        let auto_cl = opt_bool(&obj, "autoContentLength", false)?;
        let (method, path, query) = extract_raw_request_line_meta(&raw_wire);
        return Ok(HttpRequestSpec {
            kind: HttpRequestKind::Raw {
                target: TargetEndpoint { scheme, host, port },
                method,
                path,
                query,
                raw_wire,
                auto_content_length: auto_cl,
            },
            timeout_ms,
            follow_redirects: false,
            max_redirects: 0,
            insecure,
            sni,
            connect_host,
            record_to_history,
            history_tags,
            proxy,
            decompress,
            max_response_bytes,
        });
    }

    let url = if let Some(url_str) = opt_string(&obj, "url")? {
        parse_http_url(&url_str).map_err(|e| throw_err(ctx, e))?
    } else if let Some(host) = opt_string(&obj, "host")? {
        let scheme = opt_string(&obj, "scheme")?
            .unwrap_or_else(|| "http".to_owned())
            .to_ascii_lowercase();
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let port = parse_valid_port(ctx, &obj, Some(default_port), "fs.http.request")?;
        let path = opt_string(&obj, "path")?.unwrap_or_else(|| "/".to_owned());
        let query = opt_string(&obj, "query")?.unwrap_or_default();
        ParsedUrl {
            scheme,
            host,
            port,
            path: if path.is_empty() { "/".to_owned() } else { path },
            query,
        }
    } else {
        return Err(throw_err(ctx, "fs.http.request requires 'url' or 'host'"));
    };

    let method = opt_string(&obj, "method")?
        .or_else(|| default_method.map(str::to_owned))
        .unwrap_or_else(|| "GET".to_owned())
        .to_ascii_uppercase();
    let mut headers = parse_headers_from_js(ctx, obj.get("headers")?)?;
    let auto_content_length = opt_bool(&obj, "autoContentLength", true)?;

    let json_val: Value = obj.get("json")?;
    let body_val: Value = obj.get("body")?;
    let body = if !json_val.is_undefined() && !json_val.is_null() {
        let text = ctx
            .json_stringify(json_val)?
            .ok_or_else(|| throw_err(ctx, "failed to serialize 'json' body"))?
            .to_string()?;
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        text.into_bytes()
    } else if !body_val.is_undefined() && !body_val.is_null() {
        value_to_bytes(ctx, body_val)?
    } else {
        Vec::new()
    };

    Ok(HttpRequestSpec {
        kind: HttpRequestKind::Structured {
            url,
            method,
            headers,
            body,
            auto_content_length,
        },
        timeout_ms,
        follow_redirects,
        max_redirects,
        insecure,
        sni,
        connect_host,
        record_to_history,
        history_tags,
        proxy,
        decompress,
        max_response_bytes,
    })
}

fn extract_raw_request_line_meta(raw: &[u8]) -> (String, String, String) {
    let first_line_end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let first_line = String::from_utf8_lossy(&raw[..first_line_end]);
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.to_owned(), String::new()),
    };
    (method, path, query)
}

fn build_structured_wire(
    url: &ParsedUrl,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    auto_content_length: bool,
    absolute_target: bool,
    add_internal_proxy_header: bool,
) -> Vec<u8> {
    let target_str = if absolute_target {
        url.full_url()
    } else {
        url.target_path_and_query()
    };
    let mut head = format!("{method} {target_str} HTTP/1.1\r\n");
    let mut has_host = false;
    let mut has_connection = false;
    let mut has_ua = false;
    let mut has_cl = false;
    let mut has_te = false;

    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        } else if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        } else if k.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            has_te = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !has_host {
        head.push_str("Host: ");
        head.push_str(&url.host_header_value());
        head.push_str("\r\n");
    }
    if !has_ua {
        head.push_str("User-Agent: FloatSuite-Plugin/1.0\r\n");
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    if add_internal_proxy_header {
        head.push_str(PLUGIN_INTERNAL_HEADER);
        head.push_str(": 1\r\n");
    }
    let has_body_method = matches!(method, "POST" | "PUT" | "PATCH");
    if auto_content_length && !has_te && (!body.is_empty() || has_body_method || has_cl) {
        let trimmed_head = head.trim_end_matches("\r\n");
        let patched = apply_auto_content_length(trimmed_head, body, true);
        let mut wire = Vec::with_capacity(patched.len() + 4 + body.len());
        wire.extend_from_slice(patched.as_bytes());
        wire.extend_from_slice(b"\r\n\r\n");
        wire.extend_from_slice(body);
        wire
    } else {
        let mut wire = Vec::with_capacity(head.len() + 2 + body.len());
        wire.extend_from_slice(head.as_bytes());
        wire.extend_from_slice(b"\r\n");
        wire.extend_from_slice(body);
        wire
    }
}

fn inject_header_into_raw_wire(raw: &[u8], name: &str, value: &str) -> Vec<u8> {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        let mut out = Vec::with_capacity(raw.len() + name.len() + value.len() + 6);
        out.extend_from_slice(&raw[..pos]);
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(&raw[pos..]);
        out
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        let mut out = Vec::with_capacity(raw.len() + name.len() + value.len() + 6);
        out.extend_from_slice(&raw[..pos]);
        out.extend_from_slice(b"\n");
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(&raw[pos..]);
        out
    } else {
        raw.to_vec()
    }
}

fn rewrite_raw_first_line_to_absolute(raw: &[u8], target: &TargetEndpoint) -> Vec<u8> {
    let first_end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let has_cr = first_end > 0 && raw[first_end - 1] == b'\r';
    let line = String::from_utf8_lossy(&raw[..if has_cr { first_end - 1 } else { first_end }]);
    let mut parts = line.splitn(3, ' ');
    let (Some(method), Some(req_target), Some(ver)) = (parts.next(), parts.next(), parts.next())
    else {
        return raw.to_vec();
    };
    if req_target.starts_with("http://") || req_target.starts_with("https://") {
        return raw.to_vec();
    }
    let host_auth = format_host_for_authority(&target.host);
    let abs = format!("{}://{}:{}{}", target.scheme, host_auth, target.port, req_target);
    let mut out = Vec::with_capacity(raw.len() + abs.len());
    out.extend_from_slice(format!("{method} {abs} {ver}").as_bytes());
    if has_cr {
        out.push(b'\r');
    }
    out.extend_from_slice(&raw[first_end..]);
    out
}

#[allow(clippy::too_many_arguments)]
async fn send_via_http_proxy(
    proxy_url: &ParsedUrl,
    target: &TargetEndpoint,
    raw_wire: &[u8],
    method: &str,
    opts: SendOptions,
    sni_override: Option<&str>,
    max_response_bytes: usize,
    mut cancel_rx: watch::Receiver<bool>,
) -> std::result::Result<(RawHttpResponse, u64), String> {
    if *cancel_rx.borrow() {
        return Err("operation cancelled".to_owned());
    }
    let started = Instant::now();
    let use_tls = target.scheme.eq_ignore_ascii_case("https");
    let proxy_host = proxy_url.host.clone();
    let proxy_port = proxy_url.port;
    let target_host = target.host.clone();
    let target_port = target.port;
    let sni_host = sni_override.unwrap_or(&target.host).to_owned();
    let wire_bytes = raw_wire.to_vec();
    let method_owned = method.to_owned();

    let fut = async move {
        let mut tcp = TcpStream::connect((proxy_host.as_str(), proxy_port))
            .await
            .map_err(|e| format!("proxy connect failed: {e}"))?;
        let _ = tcp.set_nodelay(true);

        if use_tls {
            let target_auth = format_host_for_authority(&target_host);
            let connect_req = format!(
                "CONNECT {target_auth}:{target_port} HTTP/1.1\r\nHost: {target_auth}:{target_port}\r\n\r\n"
            );
            tcp.write_all(connect_req.as_bytes())
                .await
                .map_err(|e| format!("proxy CONNECT write failed: {e}"))?;
            tcp.flush()
                .await
                .map_err(|e| format!("proxy CONNECT flush failed: {e}"))?;
            let mut reader = BufReader::new(tcp);
            let mut status_line = String::new();
            reader
                .read_line(&mut status_line)
                .await
                .map_err(|e| format!("proxy CONNECT read failed: {e}"))?;
            if !status_line.contains(" 200") {
                return Err(format!("proxy CONNECT rejected: {}", status_line.trim()));
            }
            loop {
                let mut hdr = String::new();
                let n = reader
                    .read_line(&mut hdr)
                    .await
                    .map_err(|e| format!("proxy CONNECT header read failed: {e}"))?;
                if n == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let tcp = reader.into_inner();
            let server_name = ServerName::try_from(sni_host.clone())
                .map_err(|e| format!("invalid TLS SNI '{sni_host}': {e}"))?;
            let connector = TlsConnector::from(build_tls_client_config(opts.strict_tls));
            let mut tls = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("TLS handshake via proxy failed: {e}"))?;
            tls.write_all(&wire_bytes)
                .await
                .map_err(|e| format!("write failed: {e}"))?;
            tls.flush().await.map_err(|e| format!("flush failed: {e}"))?;
            let mut tls_reader = BufReader::new(tls);
            read_raw_response(&mut tls_reader, &method_owned, max_response_bytes)
                .await
                .map_err(|e| format!("read response failed: {e}"))
        } else {
            tcp.write_all(&wire_bytes)
                .await
                .map_err(|e| format!("write failed: {e}"))?;
            tcp.flush().await.map_err(|e| format!("flush failed: {e}"))?;
            let mut reader = BufReader::new(tcp);
            read_raw_response(&mut reader, &method_owned, max_response_bytes)
                .await
                .map_err(|e| format!("read response failed: {e}"))
        }
    };

    let response = tokio::select! {
        biased;
        () = async {
            while !*cancel_rx.borrow_and_update() {
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => return Err("operation cancelled".to_owned()),
        timed = tokio::time::timeout(opts.timeout, fut) => match timed {
            Ok(res) => res?,
            Err(_) => return Err(format!("request timed out after {}ms", opts.timeout.as_millis())),
        },
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok((response, duration_ms))
}

fn spawn_cancel_bridge(cancel: Arc<AtomicBool>) -> (watch::Receiver<bool>, Arc<AtomicBool>) {
    let (tx, rx) = watch::channel(cancel.load(Ordering::Acquire));
    let stop_poller = Arc::new(AtomicBool::new(false));
    let stop_ref = Arc::clone(&stop_poller);
    if !cancel.load(Ordering::Acquire) {
        shared_tokio_runtime().spawn(async move {
            while !stop_ref.load(Ordering::Acquire) {
                if cancel.load(Ordering::Acquire) {
                    let _ = tx.send(true);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        });
    }
    (rx, stop_poller)
}

async fn execute_http_spec(
    spec: HttpRequestSpec,
    effective_timeout: Duration,
    cancel: Arc<AtomicBool>,
    state: PluginStateStore,
) -> std::result::Result<CompletedHttpResponse, String> {
    let overall_started = Instant::now();
    let deadline = overall_started + effective_timeout;
    let (cancel_rx, stop_poller) = spawn_cancel_bridge(Arc::clone(&cancel));
    let res = execute_http_spec_inner(spec, deadline, cancel_rx, &state).await;
    stop_poller.store(true, Ordering::Release);
    res
}

async fn execute_http_spec_inner(
    spec: HttpRequestSpec,
    deadline: Instant,
    cancel_rx: watch::Receiver<bool>,
    state: &PluginStateStore,
) -> std::result::Result<CompletedHttpResponse, String> {
    let overall_started = Instant::now();

    match spec.kind {
        HttpRequestKind::Raw {
            target,
            method,
            path,
            query,
            mut raw_wire,
            auto_content_length,
        } => {
            if auto_content_length
                && let Some(pos) = raw_wire.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let head_str = String::from_utf8_lossy(&raw_wire[..pos]);
                let body = &raw_wire[pos + 4..];
                let patched = apply_auto_content_length(&head_str, body, true);
                let mut rebuilt = Vec::with_capacity(patched.len() + 4 + body.len());
                rebuilt.extend_from_slice(patched.as_bytes());
                rebuilt.extend_from_slice(b"\r\n\r\n");
                rebuilt.extend_from_slice(body);
                raw_wire = rebuilt;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("request timed out".to_owned());
            }
            let send_opts = SendOptions {
                timeout: remaining,
                strict_tls: !spec.insecure,
                upstream_rules: matches!(spec.proxy, ProxySpec::None)
                    .then(|| state.network_rules()),
            };
            let (raw_resp, duration_ms) = match &spec.proxy {
                ProxySpec::None => {
                    let outcome = send_raw_request_with_overrides(
                        &target,
                        &raw_wire,
                        &method,
                        send_opts,
                        spec.connect_host.as_deref(),
                        spec.sni.as_deref(),
                        spec.max_response_bytes,
                        cancel_rx,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    (outcome.response, outcome.duration_ms)
                }
                ProxySpec::External(p) | ProxySpec::LocalInternal(p) => {
                    let mut wire = if target.scheme.eq_ignore_ascii_case("http") {
                        rewrite_raw_first_line_to_absolute(&raw_wire, &target)
                    } else {
                        raw_wire.clone()
                    };
                    if matches!(spec.proxy, ProxySpec::LocalInternal(_)) {
                        wire = inject_header_into_raw_wire(&wire, PLUGIN_INTERNAL_HEADER, "1");
                    }
                    send_via_http_proxy(
                        p,
                        &target,
                        &wire,
                        &method,
                        send_opts,
                        spec.sni.as_deref(),
                        spec.max_response_bytes,
                        cancel_rx,
                    )
                    .await?
                }
            };

            let url_str = ParsedUrl {
                scheme: target.scheme.clone(),
                host: target.host.clone(),
                port: target.port,
                path: path.clone(),
                query: query.clone(),
            }
            .full_url();
            let completed = finalize_raw_response(
                &raw_resp,
                url_str,
                duration_ms,
                Vec::new(),
                spec.decompress,
                spec.max_response_bytes,
            );
            if spec.record_to_history && !matches!(spec.proxy, ProxySpec::LocalInternal(_)) {
                record_exchange_to_history(
                    state,
                    &target,
                    &method,
                    &path,
                    &query,
                    &raw_wire,
                    &raw_resp,
                    duration_ms,
                    &spec.history_tags,
                );
            }
            Ok(completed)
        }
        HttpRequestKind::Structured {
            mut url,
            mut method,
            mut headers,
            mut body,
            auto_content_length,
        } => {
            let mut redirects = Vec::new();
            let mut hop = 0usize;
            let mut active_connect_host = spec.connect_host.clone();
            let mut active_sni = spec.sni.clone();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("request timed out".to_owned());
                }
                let target = TargetEndpoint {
                    scheme: url.scheme.clone(),
                    host: url.host.clone(),
                    port: url.port,
                };
                let is_http_proxy = !matches!(spec.proxy, ProxySpec::None)
                    && url.scheme.eq_ignore_ascii_case("http");
                let add_internal = matches!(spec.proxy, ProxySpec::LocalInternal(_));
                let wire = build_structured_wire(
                    &url,
                    &method,
                    &headers,
                    &body,
                    auto_content_length,
                    is_http_proxy,
                    add_internal,
                );
                let send_opts = SendOptions {
                    timeout: remaining,
                    strict_tls: !spec.insecure,
                    upstream_rules: matches!(spec.proxy, ProxySpec::None)
                        .then(|| state.network_rules()),
                };
                let (raw_resp, hop_ms) = match &spec.proxy {
                    ProxySpec::None => {
                        let outcome = send_raw_request_with_overrides(
                            &target,
                            &wire,
                            &method,
                            send_opts,
                            active_connect_host.as_deref(),
                            active_sni.as_deref(),
                            spec.max_response_bytes,
                            cancel_rx.clone(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        (outcome.response, outcome.duration_ms)
                    }
                    ProxySpec::External(p) | ProxySpec::LocalInternal(p) => {
                        send_via_http_proxy(
                            p,
                            &target,
                            &wire,
                            &method,
                            send_opts,
                            active_sni.as_deref(),
                            spec.max_response_bytes,
                            cancel_rx.clone(),
                        )
                        .await?
                    }
                };

                if spec.record_to_history && !matches!(spec.proxy, ProxySpec::LocalInternal(_)) {
                    record_exchange_to_history(
                        state,
                        &target,
                        &method,
                        &url.path,
                        &url.query,
                        &wire,
                        &raw_resp,
                        hop_ms,
                        &spec.history_tags,
                    );
                }

                let location = if spec.follow_redirects
                    && hop < spec.max_redirects
                    && matches!(raw_resp.status_code, 301 | 302 | 303 | 307 | 308)
                {
                    extract_headers_from_raw_head(&raw_resp.raw_head)
                        .into_iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                        .map(|(_, v)| v)
                } else {
                    None
                };

                if let Some(loc) = location {
                    redirects.push(RedirectHop {
                        status: raw_resp.status_code,
                        location: loc.clone(),
                    });
                    let next_url = resolve_redirect_url(&url, &loc)?;
                    let scheme_changed = !next_url.scheme.eq_ignore_ascii_case(&url.scheme);
                    let host_changed = !next_url.host.eq_ignore_ascii_case(&url.host);
                    let port_changed = next_url.port != url.port;
                    let origin_changed = scheme_changed || host_changed || port_changed;
                    let scheme_downgraded = url.scheme.eq_ignore_ascii_case("https")
                        && !next_url.scheme.eq_ignore_ascii_case("https");
                    if origin_changed {
                        active_connect_host = None;
                        active_sni = None;
                        headers.retain(|(k, _)| {
                            !k.eq_ignore_ascii_case("host")
                                && !k.eq_ignore_ascii_case("authorization")
                                && !k.eq_ignore_ascii_case("proxy-authorization")
                        });
                    }
                    if host_changed || scheme_downgraded {
                        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
                    }
                    if matches!(raw_resp.status_code, 301..=303)
                        && !matches!(method.as_str(), "GET" | "HEAD")
                    {
                        method = "GET".to_owned();
                        body.clear();
                        headers.retain(|(k, _)| {
                            !k.eq_ignore_ascii_case("content-length")
                                && !k.eq_ignore_ascii_case("content-type")
                        });
                    }
                    url = next_url;
                    hop += 1;
                    continue;
                }

                let total_ms =
                    u64::try_from(overall_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                return Ok(finalize_raw_response(
                    &raw_resp,
                    url.full_url(),
                    total_ms,
                    redirects,
                    spec.decompress,
                    spec.max_response_bytes,
                ));
            }
        }
    }
}

fn extract_headers_from_raw_head(raw_head: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let head_str = String::from_utf8_lossy(raw_head);
    for line in head_str.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
        if let Some((k, v)) = trimmed.split_once(':') {
            out.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    out
}

fn parse_status_line(raw_head: &[u8]) -> (String, String) {
    let first = raw_head
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(raw_head.len());
    let line = String::from_utf8_lossy(&raw_head[..first])
        .trim()
        .to_owned();
    let mut parts = line.splitn(3, ' ');
    let ver = parts.next().unwrap_or("HTTP/1.1").to_owned();
    let _code = parts.next();
    let reason = parts.next().unwrap_or("").to_owned();
    (ver, reason)
}

fn finalize_raw_response(
    raw: &RawHttpResponse,
    url: String,
    duration_ms: u64,
    redirects: Vec<RedirectHop>,
    decompress: bool,
    max_response_bytes: usize,
) -> CompletedHttpResponse {
    let headers_list = extract_headers_from_raw_head(&raw.raw_head);
    let (http_version, status_text) = parse_status_line(&raw.raw_head);
    let content_encoding = headers_list
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.as_str());

    let body_bytes = if decompress
        && let Some(enc) = content_encoding
        && let Some(decoded) = decompress_body_prefix(&raw.body, Some(enc), max_response_bytes)
    {
        decoded
    } else {
        raw.body.clone()
    };

    let mut raw_bytes = Vec::with_capacity(raw.raw_head.len() + 4 + raw.body.len());
    raw_bytes.extend_from_slice(&raw.raw_head);
    raw_bytes.extend_from_slice(b"\r\n\r\n");
    raw_bytes.extend_from_slice(&raw.body);

    CompletedHttpResponse {
        ok: (200..300).contains(&raw.status_code),
        status: raw.status_code,
        status_text,
        http_version,
        url,
        headers_list,
        body_bytes,
        raw_head: String::from_utf8_lossy(&raw.raw_head).into_owned(),
        raw_bytes,
        duration_ms,
        redirects,
        truncated: raw.truncated,
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_exchange_to_history(
    state: &PluginStateStore,
    target: &TargetEndpoint,
    method: &str,
    path: &str,
    query: &str,
    request_raw: &[u8],
    raw_resp: &RawHttpResponse,
    duration_ms: u64,
    tags: &[String],
) {
    let Some(history) = state.history_store() else {
        return;
    };
    let parsed_head = parse_response_head(&raw_resp.raw_head, method).ok();
    let mime_type = parsed_head
        .as_ref()
        .and_then(|h| h.framing.content_type.as_deref())
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let content_encoding = extract_headers_from_raw_head(&raw_resp.raw_head)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v);
    let mut response_raw = Vec::with_capacity(raw_resp.raw_head.len() + 4 + raw_resp.body.len());
    response_raw.extend_from_slice(&raw_resp.raw_head);
    response_raw.extend_from_slice(b"\r\n\r\n");
    response_raw.extend_from_slice(&raw_resp.body);

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let entry = NewHistoryEntry {
        timestamp_ms: ts,
        scheme: target.scheme.clone(),
        host: target.host.clone(),
        port: target.port,
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        status_code: raw_resp.status_code,
        mime_type,
        duration_ms,
        tls: target.scheme.eq_ignore_ascii_case("https"),
        edited: false,
        truncated: raw_resp.truncated,
        tags: tags.to_vec(),
        note: String::new(),
        request_raw: request_raw.to_vec(),
        response_raw,
        response_content_encoding: content_encoding,
    };
    if history.insert(entry).is_ok() {
        state.emit_host_event(PluginHostEvent::HistoryChanged);
    }
}

fn completed_response_to_js<'js>(
    ctx: &Ctx<'js>,
    resp: &CompletedHttpResponse,
) -> Result<Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("ok", resp.ok)?;
    obj.set("status", i32::from(resp.status))?;
    obj.set("statusText", resp.status_text.as_str())?;
    obj.set("httpVersion", resp.http_version.as_str())?;
    obj.set("url", resp.url.as_str())?;

    let headers_obj = Object::new(ctx.clone())?;
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let headers_list = Array::new(ctx.clone())?;
    for (i, (k, v)) in resp.headers_list.iter().enumerate() {
        let pair = Array::new(ctx.clone())?;
        pair.set(0, k.as_str())?;
        pair.set(1, v.as_str())?;
        headers_list.set(i, pair)?;
        if !grouped.contains_key(k) {
            order.push(k.clone());
        }
        grouped.entry(k.clone()).or_default().push(v.clone());
    }
    for k in order {
        if let Some(vals) = grouped.get(&k) {
            if vals.len() == 1 {
                headers_obj.set(k.as_str(), vals[0].as_str())?;
            } else {
                let arr = Array::new(ctx.clone())?;
                for (i, v) in vals.iter().enumerate() {
                    arr.set(i, v.as_str())?;
                }
                headers_obj.set(k.as_str(), arr)?;
            }
        }
    }
    obj.set("headers", headers_obj)?;
    obj.set("headersList", headers_list)?;
    obj.set("body", String::from_utf8_lossy(&resp.body_bytes).as_ref())?;
    obj.set("bodyBytes", bytes_to_js(ctx, &resp.body_bytes)?)?;
    obj.set("rawHead", resp.raw_head.as_str())?;
    obj.set("rawBytes", bytes_to_js(ctx, &resp.raw_bytes)?)?;
    obj.set("durationMs", resp.duration_ms as f64)?;

    let redirects = Array::new(ctx.clone())?;
    for (i, hop) in resp.redirects.iter().enumerate() {
        let h = Object::new(ctx.clone())?;
        h.set("status", i32::from(hop.status))?;
        h.set("location", hop.location.as_str())?;
        redirects.set(i, h)?;
    }
    obj.set("redirects", redirects)?;
    obj.set("truncated", resp.truncated)?;
    match &resp.error {
        Some(err) => obj.set("error", err.as_str())?,
        None => obj.set("error", Value::new_null(ctx.clone()))?,
    }
    Ok(obj.into_value())
}

#[derive(Debug, Clone)]
enum StopOnMatchRule {
    None,
    FirstOk,
    Filter {
        statuses: Vec<u16>,
        body_includes: Option<String>,
        header_includes: Option<String>,
    },
    JsCallback,
}

impl StopOnMatchRule {
    fn matches_rust(&self, resp: &CompletedHttpResponse) -> bool {
        match self {
            Self::None | Self::JsCallback => false,
            Self::FirstOk => resp.ok,
            Self::Filter {
                statuses,
                body_includes,
                header_includes,
            } => {
                if resp.error.is_some() {
                    return false;
                }
                if !statuses.is_empty() && !statuses.contains(&resp.status) {
                    return false;
                }
                if let Some(needle) = body_includes
                    && !String::from_utf8_lossy(&resp.body_bytes).contains(needle.as_str())
                {
                    return false;
                }
                if let Some(needle) = header_includes {
                    let low = needle.to_ascii_lowercase();
                    if !resp.raw_head.to_ascii_lowercase().contains(&low) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

fn parse_stop_on_match<'js>(
    val: Value<'js>,
) -> Result<(StopOnMatchRule, Option<Function<'js>>)> {
    if val.is_undefined() || val.is_null() {
        return Ok((StopOnMatchRule::None, None));
    }
    if let Some(b) = val.as_bool() {
        return Ok((
            if b {
                StopOnMatchRule::FirstOk
            } else {
                StopOnMatchRule::None
            },
            None,
        ));
    }
    if let Some(func) = val.as_function() {
        return Ok((StopOnMatchRule::JsCallback, Some(func.clone())));
    }
    if let Some(obj) = val.as_object() {
        let mut statuses = Vec::new();
        let st: Value = obj.get("status")?;
        if let Some(code) = st.as_int() {
            if (100..=599).contains(&code) {
                statuses.push(code as u16);
            }
        } else if let Some(arr) = st.as_array() {
            for i in 0..arr.len() {
                let el: Value = arr.get(i)?;
                if let Some(code) = el.as_int()
                    && (100..=599).contains(&code)
                {
                    statuses.push(code as u16);
                }
            }
        }
        let body_includes = opt_string(obj, "bodyIncludes")?;
        let header_includes = opt_string(obj, "headerIncludes")?;
        return Ok((
            StopOnMatchRule::Filter {
                statuses,
                body_includes,
                header_includes,
            },
            None,
        ));
    }
    Ok((StopOnMatchRule::None, None))
}

fn spec_display_url(spec: &HttpRequestSpec) -> String {
    match &spec.kind {
        HttpRequestKind::Structured { url, .. } => url.full_url(),
        HttpRequestKind::Raw {
            target,
            path,
            query,
            ..
        } => ParsedUrl {
            scheme: target.scheme.clone(),
            host: target.host.clone(),
            port: target.port,
            path: path.clone(),
            query: query.clone(),
        }
        .full_url(),
    }
}

fn run_single_http<'js>(
    ctx: &Ctx<'js>,
    spec: HttpRequestSpec,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    let effective_timeout = inv
        .remaining_timeout(spec.timeout_ms)
        .map_err(|e| throw_err(ctx, e))?;
    if state.is_dry_run() {
        let resp = CompletedHttpResponse::dry_run(spec_display_url(&spec));
        return completed_response_to_js(ctx, &resp);
    }
    let cancel = inv.cancel_flag();
    let resp = shared_tokio_runtime()
        .block_on(execute_http_spec(spec, effective_timeout, cancel, state.clone()))
        .map_err(|e| throw_err(ctx, e))?;
    completed_response_to_js(ctx, &resp)
}

fn build_http_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let http = Object::new(ctx.clone())?;

    // fs.http.request(opts)
    {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            "request",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.http.request")
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = inv.get();
                let spec = parse_request_spec(
                    &ctx,
                    val,
                    None,
                    DEFAULT_HTTP_TIMEOUT_MS,
                    false,
                    &pid,
                    &state,
                )?;
                run_single_http(&ctx, spec, &inv, &state)
            })?,
        )?;
    }

    // fs.http.raw(opts)
    {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            "raw",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.http.raw")
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = inv.get();
                let spec = parse_request_spec(
                    &ctx,
                    val,
                    None,
                    DEFAULT_HTTP_TIMEOUT_MS,
                    false,
                    &pid,
                    &state,
                )?;
                if !matches!(spec.kind, HttpRequestKind::Raw { .. }) {
                    return Err(throw_err(&ctx, "fs.http.raw requires 'raw' wire bytes or string"));
                }
                run_single_http(&ctx, spec, &inv, &state)
            })?,
        )?;
    }

    // Method shortcuts: get/head/delete/options (url, opts?)
    for (name, method) in [
        ("get", "GET"),
        ("head", "HEAD"),
        ("delete", "DELETE"),
        ("options", "OPTIONS"),
    ] {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            name,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, url: String, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    inv.ensure_not_render(&format!("fs.http.{name}"))
                        .map_err(|e| throw_err(&ctx, e))?;
                    let obj = clone_opt_js_object(&ctx, opts.0)?;
                    obj.set("url", url)?;
                    obj.set("method", method)?;
                    let pid = inv.get();
                    let spec = parse_request_spec(
                        &ctx,
                        obj.into_value(),
                        Some(method),
                        DEFAULT_HTTP_TIMEOUT_MS,
                        false,
                        &pid,
                        &state,
                    )?;
                    run_single_http(&ctx, spec, &inv, &state)
                },
            )?,
        )?;
    }

    // Body method shortcuts: post/put/patch (url, body?, opts?)
    for (name, method) in [("post", "POST"), ("put", "PUT"), ("patch", "PATCH")] {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            name,
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, url: String, body: Opt<Value<'js>>, opts: Opt<Value<'js>>| -> Result<Value<'js>> {
                    inv.ensure_not_render(&format!("fs.http.{name}"))
                        .map_err(|e| throw_err(&ctx, e))?;
                    let obj = clone_opt_js_object(&ctx, opts.0)?;
                    obj.set("url", url)?;
                    obj.set("method", method)?;
                    if let Some(b) = body.0
                        && !b.is_undefined()
                        && !b.is_null()
                    {
                        let is_bytes = b.is_string()
                            || b.as_object().is_some_and(|o| {
                                rquickjs::TypedArray::<u8>::from_object(o.clone()).is_ok()
                                    || rquickjs::ArrayBuffer::from_object(o.clone()).is_some()
                            });
                        if is_bytes {
                            obj.set("body", b)?;
                        } else {
                            obj.set("json", b)?;
                        }
                    }
                    let pid = inv.get();
                    let spec = parse_request_spec(
                        &ctx,
                        obj.into_value(),
                        Some(method),
                        DEFAULT_HTTP_TIMEOUT_MS,
                        false,
                        &pid,
                        &state,
                    )?;
                    run_single_http(&ctx, spec, &inv, &state)
                },
            )?,
        )?;
    }

    // fs.http.batch(requests, opts?)
    {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            "batch",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, reqs_val: Value<'js>, opts_val: Opt<Value<'js>>| -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.http.batch")
                        .map_err(|e| throw_err(&ctx, e))?;
                    let Some(reqs_arr) = reqs_val.as_array() else {
                        return Err(throw_err(&ctx, "fs.http.batch expects an array of requests"));
                    };
                    if reqs_arr.len() > MAX_BATCH_REQUESTS {
                        return Err(throw_err(
                            &ctx,
                            format!("fs.http.batch exceeds {MAX_BATCH_REQUESTS} requests limit"),
                        ));
                    }
                    let opts_obj = match opts_val.0 {
                        Some(v) if v.is_object() => Some(v.into_object().expect("object")),
                        _ => None,
                    };
                    let concurrency = opts_obj
                        .as_ref()
                        .map(|o| opt_u64(o, "concurrency", DEFAULT_BATCH_CONCURRENCY as u64))
                        .transpose()?
                        .unwrap_or(DEFAULT_BATCH_CONCURRENCY as u64)
                        .clamp(1, MAX_BATCH_CONCURRENCY as u64) as usize;
                    let default_timeout_ms = opts_obj
                        .as_ref()
                        .map(|o| opt_u64(o, "timeoutMs", DEFAULT_HTTP_TIMEOUT_MS))
                        .transpose()?
                        .unwrap_or(DEFAULT_HTTP_TIMEOUT_MS)
                        .clamp(50, MAX_HTTP_TIMEOUT_MS);
                    let delay_ms = opts_obj
                        .as_ref()
                        .map(|o| opt_u64(o, "delayMs", 0))
                        .transpose()?
                        .unwrap_or(0)
                        .min(30_000);
                    let default_record_history = opts_obj
                        .as_ref()
                        .map(|o| opt_bool(o, "recordToHistory", false))
                        .transpose()?
                        .unwrap_or(false);
                    let on_result: Option<Function<'_>> = match &opts_obj {
                        Some(o) => {
                            let v: Value = o.get("onResult")?;
                            v.as_function().cloned()
                        }
                        None => None,
                    };
                    let (stop_rule, stop_fn) = match &opts_obj {
                        Some(o) => parse_stop_on_match(o.get("stopOnMatch")?)?,
                        None => (StopOnMatchRule::None, None),
                    };

                    let pid = inv.get();
                    let mut specs = Vec::with_capacity(reqs_arr.len());
                    for idx in 0..reqs_arr.len() {
                        let item: Value = reqs_arr.get(idx)?;
                        specs.push(parse_request_spec(
                            &ctx,
                            item,
                            None,
                            default_timeout_ms,
                            default_record_history,
                            &pid,
                            &state,
                        )?);
                    }
                    let total = specs.len();
                    if total == 0 {
                        return Ok(Array::new(ctx.clone())?.into_value());
                    }

                    // DryRun: evaluate synchronously with synthetic responses and invoke callbacks.
                    if state.is_dry_run() {
                        let out = Array::new(ctx.clone())?;
                        let mut stopped = false;
                        for (idx, spec) in specs.into_iter().enumerate() {
                            let resp = if stopped {
                                CompletedHttpResponse::from_error(
                                    spec_display_url(&spec),
                                    "cancelled".to_owned(),
                                    0,
                                )
                            } else {
                                CompletedHttpResponse::dry_run(spec_display_url(&spec))
                            };
                            let js_resp = completed_response_to_js(&ctx, &resp)?;
                            if !stopped {
                                if let Some(cb) = &on_result {
                                    let _: Value = cb.call((js_resp.clone(), idx as i32))?;
                                }
                                if stop_rule.matches_rust(&resp) {
                                    stopped = true;
                                } else if let Some(pred) = &stop_fn {
                                    let matched: Value = pred.call((js_resp.clone(), idx as i32))?;
                                    if is_truthy(&matched) {
                                        stopped = true;
                                    }
                                }
                            }
                            out.set(idx, js_resp)?;
                        }
                        return Ok(out.into_value());
                    }

                    // Live concurrent Tokio execution pumping results back to the QuickJS thread.
                    let overall_batch_budget = inv
                        .remaining_timeout(MAX_HTTP_TIMEOUT_MS * 10)
                        .map_err(|e| throw_err(&ctx, e))?;
                    let batch_deadline = Instant::now() + overall_batch_budget;
                    let batch_cancel = Arc::new(AtomicBool::new(inv.is_cancelled()));
                    let hook_cancel = inv.cancel_flag();
                    let (cancel_tx, batch_cancel_rx) =
                        watch::channel(batch_cancel.load(Ordering::Acquire));
                    let _cancel_guard = CancelWatchOnDrop(Arc::clone(&batch_cancel), cancel_tx.clone());
                    let (tx, rx) = crossbeam_channel::unbounded::<(usize, CompletedHttpResponse)>();
                    let urls_for_cancelled: Vec<String> =
                        specs.iter().map(spec_display_url).collect();

                    // Single shared cancel/deadline watcher for the entire batch (instead of 2
                    // polling tasks per item).
                    let watcher_stop = Arc::new(AtomicBool::new(false));
                    let _watcher_stop_guard = StopFlagOnDrop(Arc::clone(&watcher_stop));
                    {
                        let ws = Arc::clone(&watcher_stop);
                        let bc = Arc::clone(&batch_cancel);
                        let hc = Arc::clone(&hook_cancel);
                        let tx_w = cancel_tx.clone();
                        shared_tokio_runtime().spawn(async move {
                            while !ws.load(Ordering::Acquire) {
                                if bc.load(Ordering::Acquire)
                                    || hc.load(Ordering::Acquire)
                                    || Instant::now() >= batch_deadline
                                {
                                    let _ = tx_w.send(true);
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(15)).await;
                            }
                        });
                    }

                    let batch_cancel_task = Arc::clone(&batch_cancel);
                    let hook_cancel_task = Arc::clone(&hook_cancel);
                    let state_task = state.clone();
                    shared_tokio_runtime().spawn(async move {
                        let sem = Arc::new(Semaphore::new(concurrency));
                        let mut set = JoinSet::new();
                        let mut coord_cancel_rx = batch_cancel_rx.clone();
                        let tokio_batch_deadline =
                            tokio::time::Instant::now() + overall_batch_budget;

                        async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
                            while !*rx.borrow_and_update() {
                                if rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        }

                        for (idx, spec) in specs.into_iter().enumerate() {
                            if delay_ms > 0 && idx > 0 {
                                let delay_fut =
                                    tokio::time::sleep(Duration::from_millis(delay_ms));
                                tokio::select! {
                                    biased;
                                    () = wait_cancelled(&mut coord_cancel_rx) => {}
                                    () = tokio::time::sleep_until(tokio_batch_deadline) => {}
                                    () = delay_fut => {}
                                }
                            }
                            if *coord_cancel_rx.borrow()
                                || batch_cancel_task.load(Ordering::Acquire)
                                || hook_cancel_task.load(Ordering::Acquire)
                                || Instant::now() >= batch_deadline
                            {
                                let _ = tx.send((
                                    idx,
                                    CompletedHttpResponse::from_error(
                                        spec_display_url(&spec),
                                        "cancelled".to_owned(),
                                        0,
                                    ),
                                ));
                                continue;
                            }
                            let permit = tokio::select! {
                                biased;
                                () = wait_cancelled(&mut coord_cancel_rx) => None,
                                () = tokio::time::sleep_until(tokio_batch_deadline) => None,
                                res = Arc::clone(&sem).acquire_owned() => res.ok(),
                            };
                            let Some(permit) = permit else {
                                let _ = tx.send((
                                    idx,
                                    CompletedHttpResponse::from_error(
                                        spec_display_url(&spec),
                                        "cancelled".to_owned(),
                                        0,
                                    ),
                                ));
                                continue;
                            };
                            let rem_budget =
                                batch_deadline.saturating_duration_since(Instant::now());
                            if *coord_cancel_rx.borrow()
                                || batch_cancel_task.load(Ordering::Acquire)
                                || hook_cancel_task.load(Ordering::Acquire)
                                || rem_budget.is_zero()
                            {
                                drop(permit);
                                let _ = tx.send((
                                    idx,
                                    CompletedHttpResponse::from_error(
                                        spec_display_url(&spec),
                                        "cancelled".to_owned(),
                                        0,
                                    ),
                                ));
                                continue;
                            }
                            let tx_item = tx.clone();
                            let item_cancel_rx = batch_cancel_rx.clone();
                            let bc = Arc::clone(&batch_cancel_task);
                            let hc = Arc::clone(&hook_cancel_task);
                            let st = state_task.clone();
                            let req_timeout =
                                Duration::from_millis(spec.timeout_ms).min(rem_budget);
                            let item_deadline = Instant::now() + req_timeout;
                            let url_copy = spec_display_url(&spec);
                            set.spawn(async move {
                                let _permit = permit;
                                let started = Instant::now();
                                let item_resp = match execute_http_spec_inner(
                                    spec,
                                    item_deadline,
                                    item_cancel_rx,
                                    &st,
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(err) => {
                                        let ms = u64::try_from(started.elapsed().as_millis())
                                            .unwrap_or(u64::MAX);
                                        let msg = if bc.load(Ordering::Acquire)
                                            || hc.load(Ordering::Acquire)
                                        {
                                            "cancelled".to_owned()
                                        } else {
                                            err
                                        };
                                        CompletedHttpResponse::from_error(url_copy, msg, ms)
                                    }
                                };
                                let _ = tx_item.send((idx, item_resp));
                            });
                        }
                        while set.join_next().await.is_some() {}
                    });

                    let mut results: Vec<Option<CompletedHttpResponse>> = vec![None; total];
                    let mut received = 0usize;
                    while received < total {
                        let rem = match inv.remaining_timeout(25) {
                            Ok(r) => r,
                            Err(reason) => {
                                batch_cancel.store(true, Ordering::Release);
                                let _ = cancel_tx.send(true);
                                return Err(throw_err(&ctx, reason));
                            }
                        };
                        match rx.recv_timeout(rem) {
                            Ok((idx, resp)) => {
                                received += 1;
                                let matched_rust = !batch_cancel.load(Ordering::Acquire)
                                    && stop_rule.matches_rust(&resp);
                                let js_resp = if on_result.is_some() || stop_fn.is_some() {
                                    Some(completed_response_to_js(&ctx, &resp)?)
                                } else {
                                    None
                                };
                                let mut triggered_stop = matched_rust;
                                if let Some(ref js_r) = js_resp {
                                    if let Some(cb) = &on_result
                                        && !batch_cancel.load(Ordering::Acquire)
                                    {
                                        let _: Value = cb.call((js_r.clone(), idx as i32))?;
                                    }
                                    if let Some(pred) = &stop_fn
                                        && !batch_cancel.load(Ordering::Acquire)
                                    {
                                        let m: Value = pred.call((js_r.clone(), idx as i32))?;
                                        if is_truthy(&m) {
                                            triggered_stop = true;
                                        }
                                    }
                                }
                                results[idx] = Some(resp);
                                if triggered_stop {
                                    batch_cancel.store(true, Ordering::Release);
                                    let _ = cancel_tx.send(true);
                                    break;
                                }
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                if inv.is_cancelled() {
                                    batch_cancel.store(true, Ordering::Release);
                                    let _ = cancel_tx.send(true);
                                    return Err(throw_err(&ctx, "operation cancelled"));
                                }
                            }
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }
                    }

                    let out = Array::new(ctx.clone())?;
                    for (idx, slot) in results.into_iter().enumerate() {
                        let item = slot.unwrap_or_else(|| {
                            CompletedHttpResponse::from_error(
                                urls_for_cancelled[idx].clone(),
                                "cancelled".to_owned(),
                                0,
                            )
                        });
                        out.set(idx, completed_response_to_js(&ctx, &item)?)?;
                    }
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    Ok(http)
}

struct CancelWatchOnDrop(Arc<AtomicBool>, watch::Sender<bool>);

impl Drop for CancelWatchOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        let _ = self.1.send(true);
    }
}

struct StopFlagOnDrop(Arc<AtomicBool>);

impl Drop for StopFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn clone_opt_js_object<'js>(ctx: &Ctx<'js>, opt: Option<Value<'js>>) -> Result<Object<'js>> {
    let out = Object::new(ctx.clone())?;
    if let Some(v) = opt
        && let Some(src) = v.as_object()
    {
        for prop in src.props::<String, Value<'js>>() {
            let (k, val) = prop?;
            out.set(k, val)?;
        }
    }
    Ok(out)
}

fn is_truthy(v: &Value<'_>) -> bool {
    if v.is_undefined() || v.is_null() {
        return false;
    }
    if let Some(b) = v.as_bool() {
        return b;
    }
    if let Some(i) = v.as_int() {
        return i != 0;
    }
    if let Some(f) = v.as_float() {
        return f != 0.0 && !f.is_nan();
    }
    if let Some(s) = v.as_string() {
        return !s.to_string().unwrap_or_default().is_empty();
    }
    true
}

async fn read_stream_until<S: AsyncRead + Unpin>(
    stream: &mut S,
    max_bytes: usize,
    read_timeout: Duration,
    read_until: Option<&[u8]>,
    mut cancel_rx: watch::Receiver<bool>,
) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + read_timeout;
    while out.len() < max_bytes {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let max_read = (max_bytes - out.len()).min(buf.len());
        let step = tokio::select! {
            biased;
            () = async {
                while !*cancel_rx.borrow_and_update() {
                    if cancel_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => return Err("operation cancelled".to_owned()),
            timed = tokio::time::timeout(rem, stream.read(&mut buf[..max_read])) => match timed {
                Ok(Ok(n)) => n,
                Ok(Err(_)) => break,
                Err(_) => break, // read timeout returns bytes read so far
            }
        };
        if step == 0 {
            break;
        }
        out.extend_from_slice(&buf[..step]);
        if let Some(needle) = read_until
            && !needle.is_empty()
            && out.windows(needle.len()).any(|w| w == needle)
        {
            break;
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct TlsCertSummary {
    sha256: String,
    der_len: usize,
}

fn summarize_peer_cert(der: &[u8]) -> TlsCertSummary {
    let digest = Sha256::digest(der);
    TlsCertSummary {
        sha256: hex::encode(digest),
        der_len: der.len(),
    }
}

fn build_net_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let net = Object::new(ctx.clone())?;

    // fs.net.tcpSend(opts)
    {
        let inv = inv.clone();
        let state = state.clone();
        net.set(
            "tcpSend",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.net.tcpSend")
                    .map_err(|e| throw_err(&ctx, e))?;
                run_tcp_or_tls(&ctx, val, false, &inv, &state)
            })?,
        )?;
    }

    // fs.net.tlsSend(opts)
    {
        let inv = inv.clone();
        let state = state.clone();
        net.set(
            "tlsSend",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.net.tlsSend")
                    .map_err(|e| throw_err(&ctx, e))?;
                run_tcp_or_tls(&ctx, val, true, &inv, &state)
            })?,
        )?;
    }

    // fs.net.udpSend(opts)
    {
        let inv = inv.clone();
        let state = state.clone();
        net.set(
            "udpSend",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render("fs.net.udpSend")
                    .map_err(|e| throw_err(&ctx, e))?;
                let Some(obj) = val.as_object() else {
                    return Err(throw_err(&ctx, "fs.net.udpSend expects an options object"));
                };
                let host = opt_string(obj, "host")?
                    .filter(|h| !h.trim().is_empty())
                    .ok_or_else(|| throw_err(&ctx, "fs.net.udpSend requires 'host'"))?;
                let port = parse_valid_port(&ctx, obj, None, "fs.net.udpSend")?;
                let data_val: Value = obj.get("data")?;
                let data = if data_val.is_undefined() || data_val.is_null() {
                    Vec::new()
                } else {
                    value_to_bytes(&ctx, data_val)?
                };
                let timeout_ms = opt_u64(obj, "timeoutMs", 3_000)?.clamp(50, MAX_HTTP_TIMEOUT_MS);
                let max_bytes = (opt_u64(obj, "maxBytes", 65_535)? as usize).clamp(1, 65_535);
                let wait_response = opt_bool(obj, "waitResponse", true)?;
                let eff_timeout = inv
                    .remaining_timeout(timeout_ms)
                    .map_err(|e| throw_err(&ctx, e))?;

                if state.is_dry_run() {
                    let out = Object::new(ctx.clone())?;
                    out.set("data", bytes_to_js(&ctx, &[])?)?;
                    out.set("text", "")?;
                    out.set("bytesRead", 0i32)?;
                    out.set("durationMs", 0.0)?;
                    return Ok(out.into_value());
                }

                let cancel = inv.cancel_flag();
                let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
                let res = shared_tokio_runtime().block_on(async move {
                    let started = Instant::now();
                    let bind_addr = if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
                        "[::]:0"
                    } else {
                        "0.0.0.0:0"
                    };
                    let sock = UdpSocket::bind(bind_addr)
                        .await
                        .map_err(|e| format!("UDP bind failed: {e}"))?;
                    sock.connect((host.as_str(), port))
                        .await
                        .map_err(|e| format!("UDP connect failed: {e}"))?;
                    sock.send(&data)
                        .await
                        .map_err(|e| format!("UDP send failed: {e}"))?;
                    let mut received = Vec::new();
                    if wait_response {
                        let mut buf = vec![0u8; max_bytes];
                        tokio::select! {
                            biased;
                            () = async {
                                while !*cancel_rx.borrow_and_update() {
                                    if cancel_rx.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => return Err("operation cancelled".to_owned()),
                            timed = tokio::time::timeout(eff_timeout, sock.recv(&mut buf)) => {
                                if let Ok(Ok(n)) = timed {
                                    received.extend_from_slice(&buf[..n]);
                                }
                            }
                        }
                    }
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    Ok::<(Vec<u8>, u64), String>((received, ms))
                });
                stop_poller.store(true, Ordering::Release);
                let (bytes, ms) = res.map_err(|e| throw_err(&ctx, e))?;
                let out = Object::new(ctx.clone())?;
                out.set("data", bytes_to_js(&ctx, &bytes)?)?;
                out.set("text", String::from_utf8_lossy(&bytes).as_ref())?;
                out.set("bytesRead", bytes.len() as i32)?;
                out.set("durationMs", ms as f64)?;
                Ok(out.into_value())
            })?,
        )?;
    }

    // fs.net.probePort(host, port, timeoutMs?)
    {
        let inv = inv.clone();
        let state = state.clone();
        net.set(
            "probePort",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, host: String, port: i32, timeout_ms: Opt<f64>| -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.net.probePort")
                        .map_err(|e| throw_err(&ctx, e))?;
                    if !(1..=65535).contains(&port) {
                        return Err(throw_err(&ctx, "invalid TCP port"));
                    }
                    let req_ms = timeout_ms
                        .0
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .map(|v| v as u64)
                        .unwrap_or(3_000)
                        .clamp(50, MAX_HTTP_TIMEOUT_MS);
                    let eff_timeout = inv
                        .remaining_timeout(req_ms)
                        .map_err(|e| throw_err(&ctx, e))?;
                    if state.is_dry_run() {
                        let out = Object::new(ctx.clone())?;
                        out.set("open", true)?;
                        out.set("durationMs", 0.0)?;
                        return Ok(out.into_value());
                    }
                    let cancel = inv.cancel_flag();
                    let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
                    let port_u16 = port as u16;
                    let rules = state.network_rules();
                    let (open, ms, err_opt) = shared_tokio_runtime().block_on(async move {
                        let started = Instant::now();
                        let res = tokio::select! {
                            biased;
                            () = async {
                                while !*cancel_rx.borrow_and_update() {
                                    if cancel_rx.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => Err("cancelled".to_owned()),
                            timed = tokio::time::timeout(eff_timeout, floatsuite_core::upstream::connect_raw_tcp(&host, port_u16, &rules)) => match timed {
                                Ok(Ok(_)) => Ok(()),
                                Ok(Err(e)) => Err(e.to_string()),
                                Err(_) => Err("timeout".to_owned()),
                            }
                        };
                        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        match res {
                            Ok(()) => (true, ms, None),
                            Err(e) => (false, ms, Some(e)),
                        }
                    });
                    stop_poller.store(true, Ordering::Release);
                    let out = Object::new(ctx.clone())?;
                    out.set("open", open)?;
                    out.set("durationMs", ms as f64)?;
                    if let Some(e) = err_opt {
                        out.set("error", e)?;
                    }
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    Ok(net)
}

fn run_tcp_or_tls<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    use_tls: bool,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    let Some(obj) = val.as_object() else {
        return Err(throw_err(ctx, "tcpSend/tlsSend expects an options object"));
    };
    let host = opt_string(obj, "host")?
        .filter(|h| !h.trim().is_empty())
        .ok_or_else(|| throw_err(ctx, "tcpSend/tlsSend requires 'host'"))?;
    let port = parse_valid_port(ctx, obj, None, "tcpSend/tlsSend")?;
    let data_val: Value = obj.get("data")?;
    let data = if data_val.is_undefined() || data_val.is_null() {
        Vec::new()
    } else {
        value_to_bytes(ctx, data_val)?
    };
    let read_until_val: Value = obj.get("readUntil")?;
    let read_until = if read_until_val.is_undefined() || read_until_val.is_null() {
        None
    } else {
        Some(value_to_bytes(ctx, read_until_val)?)
    };
    let timeout_ms = opt_u64(obj, "timeoutMs", DEFAULT_NET_TIMEOUT_MS)?.clamp(50, MAX_HTTP_TIMEOUT_MS);
    let read_timeout_ms =
        opt_u64(obj, "readTimeoutMs", DEFAULT_NET_READ_TIMEOUT_MS)?.clamp(50, MAX_HTTP_TIMEOUT_MS);
    let max_bytes =
        (opt_u64(obj, "maxBytes", DEFAULT_NET_MAX_BYTES as u64)? as usize).clamp(1, HARD_NET_MAX_BYTES);
    let insecure = opt_bool(obj, "insecure", true)?;
    let sni = opt_string(obj, "sni")?;

    let total_budget = inv
        .remaining_timeout(timeout_ms.saturating_add(read_timeout_ms))
        .map_err(|e| throw_err(ctx, e))?;
    let connect_cap = Duration::from_millis(timeout_ms).min(total_budget);
    let read_cap = Duration::from_millis(read_timeout_ms).min(total_budget);

    if state.is_dry_run() {
        let out = Object::new(ctx.clone())?;
        out.set("connected", true)?;
        out.set("data", bytes_to_js(ctx, &[])?)?;
        out.set("text", "")?;
        out.set("bytesRead", 0i32)?;
        out.set("durationMs", 0.0)?;
        if use_tls {
            let cert = Object::new(ctx.clone())?;
            cert.set("sha256", "0000000000000000000000000000000000000000000000000000000000000000")?;
            cert.set("derLen", 0i32)?;
            out.set("tlsCert", cert)?;
        }
        return Ok(out.into_value());
    }

    let cancel = inv.cancel_flag();
    let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
    let rules = state.network_rules();
    let res = shared_tokio_runtime().block_on(async move {
        let started = Instant::now();
        let overall_deadline = tokio::time::Instant::now() + total_budget;
        let cancel_rx_read = cancel_rx.clone();
        let io_fut = async move {
            let tcp = tokio::time::timeout(
                connect_cap,
                floatsuite_core::upstream::connect_raw_tcp(&host, port, &rules),
            )
            .await
            .map_err(|_| format!("TCP connect timed out after {}ms", connect_cap.as_millis()))?
            .map_err(|e| format!("TCP connect failed: {e}"))?;
            let _ = tcp.set_nodelay(true);

            if use_tls {
                let sni_host = sni.unwrap_or_else(|| host.clone());
                let server_name = ServerName::try_from(sni_host.clone())
                    .map_err(|e| format!("invalid TLS SNI '{sni_host}': {e}"))?;
                let connector = TlsConnector::from(build_tls_client_config(!insecure));
                let rem_hs = overall_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(connect_cap);
                let mut tls = tokio::time::timeout(rem_hs, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| "TLS handshake timed out".to_owned())?
                    .map_err(|e| format!("TLS handshake failed: {e}"))?;
                let cert_summary = tls
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|certs| certs.first())
                    .map(|c| summarize_peer_cert(c.as_ref()));
                if !data.is_empty() {
                    tls.write_all(&data)
                        .await
                        .map_err(|e| format!("TLS write failed: {e}"))?;
                    tls.flush()
                        .await
                        .map_err(|e| format!("TLS flush failed: {e}"))?;
                }
                let rem_read = overall_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(read_cap);
                let bytes = read_stream_until(
                    &mut tls,
                    max_bytes,
                    rem_read,
                    read_until.as_deref(),
                    cancel_rx_read,
                )
                .await?;
                let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok((bytes, ms, cert_summary))
            } else {
                let mut tcp = tcp;
                if !data.is_empty() {
                    tcp.write_all(&data)
                        .await
                        .map_err(|e| format!("TCP write failed: {e}"))?;
                    tcp.flush()
                        .await
                        .map_err(|e| format!("TCP flush failed: {e}"))?;
                }
                let rem_read = overall_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(read_cap);
                let bytes = read_stream_until(
                    &mut tcp,
                    max_bytes,
                    rem_read,
                    read_until.as_deref(),
                    cancel_rx_read,
                )
                .await?;
                let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok((bytes, ms, None))
            }
        };

        tokio::select! {
            biased;
            () = async {
                while !*cancel_rx.borrow_and_update() {
                    if cancel_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => Err("operation cancelled".to_owned()),
            timed = tokio::time::timeout_at(overall_deadline, io_fut) => match timed {
                Ok(inner) => inner,
                Err(_) => Err(format!("socket operation timed out after {}ms", total_budget.as_millis())),
            }
        }
    });
    stop_poller.store(true, Ordering::Release);
    let (bytes, ms, cert_summary) = res.map_err(|e| throw_err(ctx, e))?;
    let out = Object::new(ctx.clone())?;
    out.set("connected", true)?;
    out.set("data", bytes_to_js(ctx, &bytes)?)?;
    out.set("text", String::from_utf8_lossy(&bytes).as_ref())?;
    out.set("bytesRead", bytes.len() as i32)?;
    out.set("durationMs", ms as f64)?;
    if let Some(cert) = cert_summary {
        let c = Object::new(ctx.clone())?;
        c.set("sha256", cert.sha256)?;
        c.set("derLen", cert.der_len as i32)?;
        out.set("tlsCert", c)?;
    }
    Ok(out.into_value())
}

fn build_dns_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let dns = Object::new(ctx.clone())?;
    dns.set(
        "lookup",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, host: String| -> Result<Value<'js>> {
            inv.ensure_not_render("fs.dns.lookup")
                .map_err(|e| throw_err(&ctx, e))?;
            let eff_timeout = inv
                .remaining_timeout(5_000)
                .map_err(|e| throw_err(&ctx, e))?;
            if state.is_dry_run() {
                let out = Object::new(ctx.clone())?;
                out.set("host", host)?;
                let addrs = Array::new(ctx.clone())?;
                addrs.set(0, "127.0.0.1")?;
                let ipv4 = Array::new(ctx.clone())?;
                ipv4.set(0, "127.0.0.1")?;
                let ipv6 = Array::new(ctx.clone())?;
                out.set("addresses", addrs)?;
                out.set("ipv4", ipv4)?;
                out.set("ipv6", ipv6)?;
                out.set("durationMs", 0.0)?;
                return Ok(out.into_value());
            }

            let cancel = inv.cancel_flag();
            let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
            let host_for_lookup = host.clone();
            let res = shared_tokio_runtime().block_on(async move {
                let started = Instant::now();
                let iter = tokio::select! {
                    biased;
                    () = async {
                        while !*cancel_rx.borrow_and_update() {
                            if cancel_rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    } => return Err("operation cancelled".to_owned()),
                    timed = tokio::time::timeout(eff_timeout, tokio::net::lookup_host((host_for_lookup.as_str(), 0))) => match timed {
                        Ok(Ok(it)) => it,
                        Ok(Err(e)) => return Err(format!("DNS lookup failed: {e}")),
                        Err(_) => return Err("DNS lookup timed out".to_owned()),
                    }
                };
                let mut all = Vec::new();
                let mut v4 = Vec::new();
                let mut v6 = Vec::new();
                for addr in iter {
                    let ip = addr.ip();
                    let s = ip.to_string();
                    if !all.contains(&s) {
                        all.push(s.clone());
                        match ip {
                            IpAddr::V4(_) => v4.push(s),
                            IpAddr::V6(_) => v6.push(s),
                        }
                    }
                }
                let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                Ok((all, v4, v6, ms))
            });
            stop_poller.store(true, Ordering::Release);
            let (all, v4, v6, ms) = res.map_err(|e| throw_err(&ctx, e))?;
            let out = Object::new(ctx.clone())?;
            out.set("host", host)?;
            let to_arr = |items: &[String]| -> Result<Array<'_>> {
                let arr = Array::new(ctx.clone())?;
                for (i, s) in items.iter().enumerate() {
                    arr.set(i, s.as_str())?;
                }
                Ok(arr)
            };
            out.set("addresses", to_arr(&all)?)?;
            out.set("ipv4", to_arr(&v4)?)?;
            out.set("ipv6", to_arr(&v6)?)?;
            out.set("durationMs", ms as f64)?;
            Ok(out.into_value())
        })?,
    )?;
    Ok(dns)
}

const FETCH_SHIM_JS: &str = r#"
(function () {
  function HeadersShim(list) {
    this._list = Array.isArray(list) ? list : [];
  }
  HeadersShim.prototype.get = function (name) {
    const low = String(name).toLowerCase();
    const vals = [];
    for (const pair of this._list) {
      if (String(pair[0]).toLowerCase() === low) vals.push(String(pair[1]));
    }
    return vals.length ? vals.join(", ") : null;
  };
  HeadersShim.prototype.has = function (name) {
    return this.get(name) !== null;
  };
  HeadersShim.prototype.entries = function () {
    return this._list.slice();
  };
  HeadersShim.prototype.forEach = function (fn) {
    for (const pair of this._list) fn(pair[1], pair[0], this);
  };

  globalThis.fetch = function fetch(input, init) {
    try {
      const opts = Object.assign({}, init || {});
      if (typeof input === "string") {
        opts.url = input;
      } else if (input && typeof input === "object") {
        Object.assign(opts, input);
      }
      const res = globalThis.floatsuite.http.request(opts);
      const wrapped = {
        ok: res.ok,
        status: res.status,
        statusText: res.statusText,
        url: res.url,
        headers: new HeadersShim(res.headersList),
        redirected: Array.isArray(res.redirects) && res.redirects.length > 0,
        text() { return Promise.resolve(res.body); },
        json() {
          try { return Promise.resolve(JSON.parse(res.body)); }
          catch (e) { return Promise.reject(e); }
        },
        bytes() { return Promise.resolve(res.bodyBytes); },
        arrayBuffer() {
          const b = res.bodyBytes;
          return Promise.resolve(b.buffer.slice(b.byteOffset, b.byteOffset + b.byteLength));
        }
      };
      return Promise.resolve(wrapped);
    } catch (e) {
      return Promise.reject(e);
    }
  };
})();
"#;

/// Installs `fs.http`, `fs.net`, `fs.dns`, and `globalThis.fetch` on the QuickJS context.
pub(crate) fn install_net_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<()> {
    fs_obj.set("http", build_http_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("net", build_net_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("dns", build_dns_obj(ctx, inv, state)?)?;
    ctx.eval::<(), _>(FETCH_SHIM_JS)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use floatsuite_core::storage::{HistoryFilter, HistoryStore};
    use rquickjs::{Context, Runtime};
    use std::io::Write as _;

    use crate::host_api::{HookKind, PluginHostMode, install_host_api};

    fn run_js_with_state<T>(
        state: PluginStateStore,
        hook_kind: HookKind,
        timeout_ms: u64,
        script: &str,
    ) -> std::result::Result<T, String>
    where
        for<'js> T: rquickjs::FromJs<'js>,
    {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("net-test", hook_kind, timeout_ms, None);
        let sink: crate::runtime::LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), sink, state).expect("install");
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
    fn http_request_raw_redirect_gzip_binary_and_record_to_history() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let server_handle = std::thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                if first.contains(" /redirect ") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else if first.contains(" /final ") {
                    let resp = "HTTP/1.1 200 OK\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nContent-Length: 9\r\nConnection: close\r\n\r\nFINAL-OK!";
                    let _ = stream.write_all(resp.as_bytes());
                } else if first.contains(" /gzip ") {
                    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
                    gz.write_all(br#"{"hello":"gzip"}"#).expect("gz");
                    let compressed = gz.finish().expect("finish");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        compressed.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&compressed);
                } else if first.contains(" /bin ") {
                    let payload = [0xACu8, 0xED, 0x00, 0x05];
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&payload);
                } else if first.contains(" /raw ") {
                    assert!(req.contains("X-WeIrD-CaSe: keep"));
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nRAW-OK";
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let history = Arc::new(HistoryStore::open(&dir.path().join("h.db")).expect("history"));
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_ref = Arc::clone(&events);
        let state = PluginStateStore::new();
        state.attach_history_store(Some(Arc::clone(&history)));
        state.set_host_event_sink(Some(Arc::new(move |ev| {
            ev_ref.lock().expect("lock").push(ev);
        })));

        let script = format!(
            r#"(function() {{
                const r1 = fs.http.get("http://127.0.0.1:{port}/redirect", {{
                    followRedirects: true,
                    recordToHistory: true,
                    historyTags: ["active-probe"]
                }});
                if (r1.status !== 200 || r1.body !== "FINAL-OK!" || r1.redirects.length !== 1) {{
                    throw new Error("redirect failed: " + JSON.stringify(r1));
                }}
                if (!Array.isArray(r1.headers["Set-Cookie"]) || r1.headers["Set-Cookie"].length !== 2) {{
                    throw new Error("multi Set-Cookie failed");
                }}

                const r2 = fs.http.get("http://127.0.0.1:{port}/gzip");
                if (JSON.parse(r2.body).hello !== "gzip" || r2.truncated !== false) throw new Error("gzip failed");

                const sharedOpts = {{ headers: {{ "X-Test": "1" }} }};
                const r3 = fs.http.get("http://127.0.0.1:{port}/bin", sharedOpts);
                if (sharedOpts.url !== undefined || sharedOpts.method !== undefined) {{
                    throw new Error("shortcut mutated caller opts");
                }}
                if (r3.bodyBytes.length !== 4 || r3.bodyBytes[0] !== 0xac || r3.bodyBytes[1] !== 0xed) {{
                    throw new Error("binary bodyBytes corrupted");
                }}

                const r4 = fs.http.raw({{
                    scheme: "http",
                    host: "127.0.0.1",
                    port: {port},
                    raw: "GET /raw HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-WeIrD-CaSe: keep\r\nConnection: close\r\n\r\n"
                }});
                if (r4.body !== "RAW-OK") throw new Error("raw failed");

                return true;
            }})()"#
        );
        let ok: bool =
            run_js_with_state(state, HookKind::Event, 10_000, &script).expect("http tests ok");
        assert!(ok);
        server_handle.join().expect("server join");

        let rows = history
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query");
        assert_eq!(rows.len(), 2, "redirect + final hop recorded to history");
        assert!(rows.iter().all(|r| r.tags == vec!["active-probe"]));
        assert!(
            events
                .lock()
                .expect("lock")
                .iter()
                .any(|e| matches!(e, PluginHostEvent::HistoryChanged))
        );
    }

    #[test]
    fn http_batch_runs_concurrently_streams_on_result_and_stops_on_match() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop_srv);
        listener.set_nonblocking(true).expect("nonblocking");
        let server_handle = std::thread::spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 1024];
                            let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let hit = req.contains("/item-3 ");
                            let (status, body) = if hit {
                                ("200 OK", "FOUND-HIT")
                            } else {
                                ("404 Not Found", "miss")
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let state = PluginStateStore::new();
        let script = format!(
            r#"(function() {{
                const reqs = [];
                for (let i = 0; i < 12; i++) {{
                    reqs.push({{ url: "http://127.0.0.1:{port}/item-" + i }});
                }}
                let streamed = 0;
                const res1 = fs.http.batch(reqs, {{
                    concurrency: 2,
                    delayMs: 10,
                    onResult: () => {{ streamed++; }},
                    stopOnMatch: {{ status: 200, bodyIncludes: "FOUND-HIT" }}
                }});
                if (res1.length !== 12) throw new Error("len mismatch");
                if (res1[3].status !== 200 || res1[3].body !== "FOUND-HIT") throw new Error("item-3 miss");
                if (streamed === 0) throw new Error("onResult not called");
                if (!res1.some(r => r.error === "cancelled")) throw new Error("expected early stop cancel");

                // JS predicate callback stopOnMatch + unreachable port error entry
                const res2 = fs.http.batch([
                    {{ url: "http://127.0.0.1:1/unreachable", timeoutMs: 200 }},
                    {{ url: "http://127.0.0.1:{port}/item-3" }},
                    {{ url: "http://127.0.0.1:{port}/item-9" }}
                ], {{
                    concurrency: 1,
                    delayMs: 30,
                    stopOnMatch: (r) => r.status === 200
                }});
                if (res2[0].ok || !res2[0].error) throw new Error("expected partial error entry");
                if (res2[1].status !== 200) throw new Error("expected second item 200");
                if (res2[2].error !== "cancelled") throw new Error("expected third item cancelled by JS stopOnMatch");
                return true;
            }})()"#
        );
        let ok: bool =
            run_js_with_state(state, HookKind::Task, 15_000, &script).expect("batch tests ok");
        assert!(ok);
        stop_srv.store(true, Ordering::Release);
        server_handle.join().expect("server join");
    }

    #[test]
    fn net_tcp_udp_probe_and_dns_work_locally() {
        let tcp_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind tcp");
        let tcp_port = tcp_listener.local_addr().expect("tcp addr").port();
        let tcp_srv = std::thread::spawn(move || {
            // 1) probePort connection
            let _ = tcp_listener.accept();
            // 2) tcpSend banner + echo
            if let Ok((mut s, _)) = tcp_listener.accept() {
                let mut buf = [0u8; 64];
                let n = std::io::Read::read(&mut s, &mut buf).unwrap_or(0);
                let _ = s.write_all(b"BANNER:");
                let _ = s.write_all(&buf[..n]);
            }
        });

        let udp_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind udp");
        let udp_port = udp_sock.local_addr().expect("udp addr").port();
        let udp_srv = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            if let Ok((n, peer)) = udp_sock.recv_from(&mut buf) {
                let mut reply = b"UDP:".to_vec();
                reply.extend_from_slice(&buf[..n]);
                let _ = udp_sock.send_to(&reply, peer);
            }
        });

        let state = PluginStateStore::new();
        let script = format!(
            r#"(function() {{
                const p = fs.net.probePort("127.0.0.1", {tcp_port}, 1000);
                if (!p.open) throw new Error("probePort open failed");

                const t = fs.net.tcpSend({{
                    host: "127.0.0.1",
                    port: {tcp_port},
                    data: "PING",
                    readTimeoutMs: 500
                }});
                if (!t.connected || t.text !== "BANNER:PING") throw new Error("tcpSend failed: " + t.text);

                const u = fs.net.udpSend({{
                    host: "127.0.0.1",
                    port: {udp_port},
                    data: "HELLO",
                    timeoutMs: 1000
                }});
                if (u.text !== "UDP:HELLO") throw new Error("udpSend failed: " + u.text);

                const d = fs.dns.lookup("localhost");
                if (!d.addresses.length) throw new Error("dns lookup empty");
                return true;
            }})()"#
        );
        let ok: bool =
            run_js_with_state(state, HookKind::Event, 10_000, &script).expect("net/dns ok");
        assert!(ok);
        tcp_srv.join().expect("tcp join");
        udp_srv.join().expect("udp join");
    }

    #[test]
    fn net_apis_enforce_render_guard_proxy_stopped_error_deadline_and_dry_run() {
        let state = PluginStateStore::new();
        // 1) render() guard
        let err = run_js_with_state::<bool>(
            state.clone(),
            HookKind::Render,
            500,
            r#"fs.http.get("http://127.0.0.1:1/") && true"#,
        )
        .expect_err("render must reject fs.http.get");
        assert!(err.contains("cannot be called inside render()"));

        // 2) proxy: true when proxy is stopped
        let err2 = run_js_with_state::<bool>(
            state.clone(),
            HookKind::Event,
            2_000,
            r#"fs.http.get("http://127.0.0.1:1/", { proxy: true }) && true"#,
        )
        .expect_err("proxy: true without running proxy must throw");
        assert!(err2.contains("local proxy is not running"));

        // 3) DryRun returns synthetic 200 without hitting network
        let dry_state = PluginStateStore::new();
        dry_state.set_mode(PluginHostMode::DryRun);
        let ok: bool = run_js_with_state(
            dry_state,
            HookKind::Event,
            2_000,
            r#"(function() {
                const r = fs.http.get("http://127.0.0.1:1/never-touched");
                if (r.status !== 200 || r.headers["X-FloatSuite-Dry-Run"] !== "1") throw new Error("bad dry-run");
                const p = fs.net.probePort("127.0.0.1", 1);
                if (!p.open) throw new Error("dry-run probe");
                const d = fs.dns.lookup("nonexistent.invalid");
                if (d.addresses[0] !== "127.0.0.1") throw new Error("dry-run dns");
                return true;
            })()"#,
        )
        .expect("dry-run net ok");
        assert!(ok);
    }

    #[test]
    fn http_batch_cancels_on_throw_and_tcp_send_respects_single_hook_deadline() {
        // 1) Stalled TCP server must finish within a single 150ms hook deadline (not 2x-3x).
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stalled");
        let stalled_port = stalled.local_addr().expect("addr").port();
        let hold_stop = Arc::new(AtomicBool::new(false));
        let hold_stop_c = Arc::clone(&hold_stop);
        let stalled_srv = std::thread::spawn(move || {
            if let Ok((_sock, _)) = stalled.accept() {
                while !hold_stop_c.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });
        let started = Instant::now();
        let _ = run_js_with_state::<bool>(
            PluginStateStore::new(),
            HookKind::Request,
            150,
            &format!(
                r#"fs.net.tcpSend({{ host: "127.0.0.1", port: {stalled_port}, timeoutMs: 5000, readTimeoutMs: 5000 }}) && true"#
            ),
        );
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "tcpSend overran single hook deadline: {:?}",
            started.elapsed()
        );
        hold_stop.store(true, Ordering::Release);
        let _ = stalled_srv.join();

        // 2) Throwing inside batch onResult cancels remaining queued items promptly.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        let _ = s.set_nonblocking(false);
                        let mut b = [0u8; 256];
                        let _ = std::io::Read::read(&mut s, &mut b);
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let err = run_js_with_state::<bool>(
            PluginStateStore::new(),
            HookKind::Event,
            5_000,
            &format!(
                r#"(function() {{
                    const reqs = [];
                    for (let i = 0; i < 20; i++) reqs.push({{ url: "http://127.0.0.1:{port}/p" + i }});
                    fs.http.batch(reqs, {{
                        concurrency: 1,
                        delayMs: 50,
                        onResult: () => {{ throw new Error("boom-stop"); }}
                    }});
                    return true;
                }})()"#
            ),
        )
        .expect_err("throw in onResult must propagate");
        assert!(err.contains("boom-stop"));
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            hits.load(Ordering::SeqCst) <= 2,
            "remaining batch requests kept firing after onResult threw (hits={})",
            hits.load(Ordering::SeqCst)
        );
        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[test]
    fn plugin_http_and_tcp_honor_global_upstream_and_host_overrides() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind target");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut b = [0u8; 512];
                        if let Ok(n) = std::io::Read::read(&mut s, &mut b)
                            && n > 0
                        {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nglobal-hit",
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let state = PluginStateStore::new();
        let mut rules = floatsuite_core::proxy_rules::ProxyRuntimeRules::default();
        rules
            .host_overrides
            .push(floatsuite_core::proxy_rules::HostOverrideRule {
                enabled: true,
                host: "plugin-global.invalid".to_owned(),
                ip: "127.0.0.1".to_owned(),
            });
        state.set_network_rules(rules);

        let body: String = run_js_with_state(
            state.clone(),
            HookKind::Event,
            5_000,
            &format!(
                r#"(function() {{
                    const r = fs.http.get("http://plugin-global.invalid:{port}/hello");
                    const p = fs.net.probePort("plugin-global.invalid", {port}, 2000);
                    return r.status + ":" + r.body + ":" + p.open;
                }})()"#
            ),
        )
        .expect("plugin calls should route through global rules");
        assert_eq!(body, "200:global-hit:true");

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[test]
    fn redirect_protocol_relative_case_insensitive_and_strips_cross_origin_credentials() {
        let base = parse_http_url("https://a.example.com:8443/dir/start").expect("base");
        let proto_rel = resolve_redirect_url(&base, "//cdn.example.com/assets/app.js?v=1")
            .expect("protocol-relative redirect");
        assert_eq!(proto_rel.scheme, "https");
        assert_eq!(proto_rel.host, "cdn.example.com");
        assert_eq!(proto_rel.port, 443);
        assert_eq!(proto_rel.path, "/assets/app.js");
        assert_eq!(proto_rel.query, "v=1");

        let upper = resolve_redirect_url(&base, "HTTPS://OTHER.EXAMPLE/p").expect("upper scheme");
        assert_eq!(upper.scheme, "https");
        assert_eq!(upper.host, "OTHER.EXAMPLE");
        assert_eq!(upper.path, "/p");

        // Live cross-origin redirect: 127.0.0.1:p1 -> 127.0.0.1:p2 (different port = different origin)
        // must strip Authorization & Proxy-Authorization and clear connectHost.
        let srv2 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind srv2");
        let port2 = srv2.local_addr().expect("addr2").port();
        let captured_req2 = Arc::new(Mutex::new(String::new()));
        let cap2 = Arc::clone(&captured_req2);
        let h2 = std::thread::spawn(move || {
            if let Ok((mut s, _)) = srv2.accept() {
                let mut buf = [0u8; 2048];
                let n = std::io::Read::read(&mut s, &mut buf).unwrap_or(0);
                *cap2.lock().expect("lock") = String::from_utf8_lossy(&buf[..n]).into_owned();
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDONE");
            }
        });

        let srv1 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind srv1");
        let port1 = srv1.local_addr().expect("addr1").port();
        let h1 = std::thread::spawn(move || {
            if let Ok((mut s, _)) = srv1.accept() {
                let mut buf = [0u8; 2048];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port2}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let body: String = run_js_with_state(
            PluginStateStore::new(),
            HookKind::Event,
            5_000,
            &format!(
                r#"(function() {{
                    const r = fs.http.get("http://127.0.0.1:{port1}/start", {{
                        followRedirects: true,
                        connectHost: "127.0.0.1",
                        headers: {{
                            "Authorization": "Bearer topsecret",
                            "Proxy-Authorization": "Basic abc",
                            "Cookie": "sid=secret-cookie",
                            "X-Keep": "ok"
                        }}
                    }});
                    return r.body;
                }})()"#
            ),
        )
        .expect("redirect ok");
        assert_eq!(body, "DONE");
        h1.join().expect("h1");
        h2.join().expect("h2");

        let req2_lower = captured_req2.lock().expect("lock").to_ascii_lowercase();
        assert!(!req2_lower.contains("topsecret"), "Authorization leaked cross-origin: {req2_lower}");
        assert!(!req2_lower.contains("proxy-authorization"), "Proxy-Authorization leaked: {req2_lower}");
        assert!(!req2_lower.contains("secret-cookie"), "Cookie leaked cross-host: {req2_lower}");
        assert!(req2_lower.contains("x-keep: ok"));
    }

    #[test]
    fn port_validation_rejects_wraparound_and_ipv6_hosts_are_bracketed() {
        let state = PluginStateStore::new();
        for script in [
            r#"fs.http.raw({ host: "127.0.0.1", port: 70000, raw: "GET / HTTP/1.1\r\n\r\n" })"#,
            r#"fs.http.request({ host: "127.0.0.1", port: 70000, path: "/" })"#,
            r#"fs.net.udpSend({ host: "127.0.0.1", port: 70000, data: "x" })"#,
            r#"fs.net.tcpSend({ host: "127.0.0.1", port: 70000, data: "x" })"#,
            r#"fs.net.tcpSend({ host: "127.0.0.1", port: 0, data: "x" })"#,
        ] {
            let err = run_js_with_state::<bool>(state.clone(), HookKind::Event, 1_000, script)
                .expect_err("port > 65535 or 0 must be rejected");
            assert!(
                err.contains("invalid port"),
                "expected invalid port error for `{script}`, got: {err}"
            );
        }

        assert_eq!(format_host_for_authority("::1"), "[::1]");
        assert_eq!(format_host_for_authority("[::1]"), "[::1]");
        assert_eq!(format_host_for_authority("example.com"), "example.com");

        let rewritten = rewrite_raw_first_line_to_absolute(
            b"GET /test HTTP/1.1\r\nHost: [::1]:8080\r\n\r\n",
            &TargetEndpoint {
                scheme: "http".to_owned(),
                host: "::1".to_owned(),
                port: 8080,
            },
        );
        assert!(
            String::from_utf8_lossy(&rewritten).starts_with("GET http://[::1]:8080/test HTTP/1.1"),
            "IPv6 raw rewrite must bracket host: {}",
            String::from_utf8_lossy(&rewritten)
        );
    }

    #[test]
    fn http_batch_throws_on_hook_deadline_expiry() {
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stalled");
        let port = stalled.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let _ = stalled.set_nonblocking(true);
            let mut conns = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match stalled.accept() {
                    Ok((s, _)) => conns.push(s),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });

        let started = Instant::now();
        let err = run_js_with_state::<bool>(
            PluginStateStore::new(),
            HookKind::Request,
            90,
            &format!(
                r#"fs.http.batch([
                    {{ url: "http://127.0.0.1:{port}/a", timeoutMs: 5000 }},
                    {{ url: "http://127.0.0.1:{port}/b", timeoutMs: 5000 }},
                    {{ url: "http://127.0.0.1:{port}/c", timeoutMs: 5000 }}
                ], {{ concurrency: 1 }}) && true"#
            ),
        )
        .expect_err("batch must throw on hook deadline expiry instead of returning Ok");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "batch stalled past hook deadline: {:?}",
            started.elapsed()
        );
        assert!(
            err.contains("deadline") || err.contains("cancelled"),
            "unexpected error: {err}"
        );
        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }
}
