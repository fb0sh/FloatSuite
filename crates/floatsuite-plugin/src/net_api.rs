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

use base64::Engine as _;
use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RawHttpResponse, ReadResponseOptions, TargetEndpoint,
    apply_auto_content_length, decompress_body_prefix, parse_response_head_lenient,
    read_raw_response_with_options,
};
use floatsuite_core::proxy_rules::{
    DownstreamProxyKind, DownstreamProxyRule, ProxyRuntimeRules, UpstreamProxyKind,
};
use floatsuite_core::repeater::build_tls_client_config;
use floatsuite_core::storage::NewHistoryEntry;
use floatsuite_core::upstream::{
    connect_direct_with_overrides, connect_via_http_proxy_direct, connect_via_socks5_direct,
    format_proxy_authorization_basic,
};
use rquickjs::function::Opt;
use rquickjs::{Array, Ctx, Function, Object, Result, Value};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;

use crate::host_api::{
    ActiveInvocationContext, HookKind, PluginHostEvent, PluginStateStore, bytes_to_js, throw_err,
    value_to_bytes,
};

const DEFAULT_HTTP_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_HTTP_READ_IDLE_TIMEOUT_MS: u64 = 2_000;
const MAX_HTTP_TIMEOUT_MS: u64 = 120_000;
const MAX_HTTP_RETRIES: usize = 5;
const DEFAULT_HTTP_RETRY_DELAY_MS: u64 = 250;
const MAX_HTTP_RETRY_DELAY_MS: u64 = 10_000;
const DEFAULT_MAX_RESPONSE_BYTES: usize = MAX_CAPTURE_BODY_BYTES;
const HARD_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BATCH_REQUESTS: usize = 2_000;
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

fn parse_http_url_with_auto(raw: &str) -> std::result::Result<(ParsedUrl, bool), String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("auto://")
        .or_else(|| {
            trimmed
                .get(..7)
                .filter(|p| p.eq_ignore_ascii_case("auto://"))
                .map(|_| &trimmed[7..])
        })
    {
        let parsed = parse_http_url(&format!("https://{rest}"))?;
        return Ok((parsed, true));
    }
    parse_http_url(trimmed).map(|u| (u, false))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyKind {
    Http,
    Socks5,
}

#[derive(Debug, Clone)]
struct ExternalProxy {
    kind: ProxyKind,
    host: String,
    port: u16,
    username: String,
    password: String,
}

#[derive(Debug, Clone)]
enum ProxySpec {
    /// Default (`undefined | null | "upstream"`): honors global `proxy.toml` rules.
    Upstream,
    /// Auto fallback (`"auto"`): tries configured upstream proxy first; on proxy/connect
    /// failure automatically falls back to direct and records both attempts.
    Auto,
    /// Explicit direct (`false | "direct"`): bypasses `proxy.toml` `upstream_proxies`.
    Direct,
    /// Explicit external HTTP or SOCKS5 proxy URL (with optional Basic / RFC 1929 auth).
    External(ExternalProxy),
    /// FloatSuite's local MITM proxy (`true | "self"`), with wildcard listen host normalized
    /// (`0.0.0.0` -> `127.0.0.1`, `[::]` -> `::1`) and internal bypass header injected.
    LocalInternal(ExternalProxy),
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
        auto_connection_close: bool,
    },
}

#[derive(Debug, Clone)]
struct HttpRequestSpec {
    kind: HttpRequestKind,
    timeout_ms: u64,
    read_idle_timeout_ms: Option<u64>,
    follow_redirects: bool,
    max_redirects: usize,
    insecure: bool,
    sni: Option<String>,
    connect_host: Option<String>,
    record_to_history: bool,
    history_tags: Vec<String>,
    proxy: ProxySpec,
    fallback_plain_http: bool,
    bypass_host_overrides: bool,
    decompress: bool,
    max_response_bytes: usize,
    retries: usize,
    retry_delay_ms: u64,
    throw_on_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpErrorKind {
    Timeout,
    Dns,
    ConnectRefused,
    TlsHandshake,
    TlsPlainHttp,
    ProxyError,
    HttpParse,
    Cancelled,
    BodyLimit,
    Other,
}

impl HttpErrorKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Dns => "dns",
            Self::ConnectRefused => "connect_refused",
            Self::TlsHandshake => "tls_handshake",
            Self::TlsPlainHttp => "tls_plain_http",
            Self::ProxyError => "proxy_error",
            Self::HttpParse => "http_parse",
            Self::Cancelled => "cancelled",
            Self::BodyLimit => "body_limit",
            Self::Other => "other",
        }
    }
}

fn status_class_for(status: u16, has_error: bool) -> &'static str {
    if has_error || !(100..=599).contains(&status) {
        "error"
    } else {
        match status {
            100..=199 => "1xx",
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            500..=599 => "5xx",
            _ => "error",
        }
    }
}

fn classify_http_error(msg: &str) -> HttpErrorKind {
    let low = msg.to_ascii_lowercase();
    if low.contains("cancelled") || low.contains("canceled") {
        return HttpErrorKind::Cancelled;
    }
    if low.contains("timed out")
        || low.contains("timeout")
        || low.contains("hook deadline exceeded")
        || low.contains("os error 10060")
    {
        return HttpErrorKind::Timeout;
    }
    if low.contains("http proxy")
        || low.contains("socks5 proxy")
        || low.contains("proxy connect")
        || low.contains("proxy error")
    {
        return HttpErrorKind::ProxyError;
    }
    if low.contains("tls handshake") || low.contains("tls error") || low.contains("invalidcontenttype")
    {
        if low.contains("invalidcontenttype")
            || low.contains("invalid content type")
            || low.contains("corruptmessage")
            || low.contains("corrupt message")
            || low.contains("wrong version number")
            || low.contains("plain http")
            || low.contains("http request was sent")
        {
            return HttpErrorKind::TlsPlainHttp;
        }
        return HttpErrorKind::TlsHandshake;
    }
    if low.contains("body exceeds")
        || low.contains("body limit")
        || low.contains("maxresponsebytes")
        || low.contains("max_body_bytes")
    {
        return HttpErrorKind::BodyLimit;
    }
    if low.contains("connection refused")
        || low.contains("econnrefused")
        || low.contains("actively refused")
        || low.contains("os error 10061")
    {
        return HttpErrorKind::ConnectRefused;
    }
    if low.contains("failed to lookup address")
        || low.contains("name or service not known")
        || low.contains("nodename nor servname")
        || low.contains("no such host")
        || low.contains("dns")
        || low.contains("temporary failure in name resolution")
        || low.contains("os error 11001")
        || low.contains("os error 11002")
    {
        return HttpErrorKind::Dns;
    }
    if low.contains("invalid status")
        || low.contains("invalid header")
        || low.contains("malformed")
        || low.contains("invalid chunk")
        || low.contains("parse")
    {
        return HttpErrorKind::HttpParse;
    }
    HttpErrorKind::Other
}

#[derive(Debug, Clone)]
struct HttpAttemptRecord {
    scheme: String,
    proxy: String,
    ok: bool,
    status: Option<u16>,
    duration_ms: u64,
    error_kind: Option<HttpErrorKind>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct HttpErrorDetail {
    kind: HttpErrorKind,
    message: String,
    attempts: Vec<HttpAttemptRecord>,
}

#[derive(Debug, Clone)]
struct HttpFailure {
    kind: HttpErrorKind,
    message: String,
    attempts: Vec<HttpAttemptRecord>,
}

impl HttpFailure {
    fn from_msg(message: String, attempts: Vec<HttpAttemptRecord>) -> Self {
        let kind = classify_http_error(&message);
        Self {
            kind,
            message,
            attempts,
        }
    }
}

#[derive(Debug, Clone)]
struct RedirectHop {
    status: u16,
    location: String,
    set_cookies: Vec<String>,
}

#[derive(Debug, Clone)]
struct CompletedHttpResponse {
    ok: bool,
    reached: bool,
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
    error_detail: Option<HttpErrorDetail>,
    attempts: Vec<HttpAttemptRecord>,
}

impl CompletedHttpResponse {
    fn from_error(url: String, error: String, duration_ms: u64) -> Self {
        let kind = classify_http_error(&error);
        Self::from_failure(
            url,
            HttpFailure {
                kind,
                message: error,
                attempts: Vec::new(),
            },
            duration_ms,
        )
    }

    fn from_failure(url: String, failure: HttpFailure, duration_ms: u64) -> Self {
        let detail = HttpErrorDetail {
            kind: failure.kind,
            message: failure.message.clone(),
            attempts: failure.attempts.clone(),
        };
        Self {
            ok: false,
            reached: false,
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
            error: Some(failure.message),
            error_detail: Some(detail),
            attempts: failure.attempts,
        }
    }

    fn dry_run_for_spec(spec: &HttpRequestSpec, state: &PluginStateStore) -> Self {
        let display_url = spec_display_url(spec);
        let method = match &spec.kind {
            HttpRequestKind::Structured { method, .. } | HttpRequestKind::Raw { method, .. } => {
                method.as_str()
            }
        };
        if let Some(mock) = state.match_dry_run_http_mock(method, &display_url) {
            let status_text = match mock.status {
                200 => "OK",
                201 => "Created",
                204 => "No Content",
                301 => "Moved Permanently",
                302 => "Found",
                400 => "Bad Request",
                401 => "Unauthorized",
                403 => "Forbidden",
                404 => "Not Found",
                500 => "Internal Server Error",
                502 => "Bad Gateway",
                503 => "Service Unavailable",
                _ => "OK",
            }
            .to_owned();
            let body_bytes = mock.body.into_bytes();
            let mut headers_list = mock.headers;
            let has_cl = headers_list
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
            if !has_cl {
                headers_list.push(("Content-Length".to_owned(), body_bytes.len().to_string()));
            }
            headers_list.push(("X-FloatSuite-Dry-Run-Mock".to_owned(), "1".to_owned()));
            let mut raw_head = format!("HTTP/1.1 {} {status_text}", mock.status);
            for (k, v) in &headers_list {
                raw_head.push_str("\r\n");
                raw_head.push_str(k);
                raw_head.push_str(": ");
                raw_head.push_str(v);
            }
            let mut raw_bytes = Vec::with_capacity(raw_head.len() + 4 + body_bytes.len());
            raw_bytes.extend_from_slice(raw_head.as_bytes());
            raw_bytes.extend_from_slice(b"\r\n\r\n");
            raw_bytes.extend_from_slice(&body_bytes);
            return Self {
                ok: (200..300).contains(&mock.status),
                reached: true,
                status: mock.status,
                status_text,
                http_version: "HTTP/1.1".to_owned(),
                url: display_url,
                headers_list,
                body_bytes,
                raw_head,
                raw_bytes,
                duration_ms: 0,
                redirects: Vec::new(),
                truncated: false,
                error: None,
                error_detail: None,
                attempts: Vec::new(),
            };
        }
        Self::dry_run(display_url)
    }

    fn dry_run(url: String) -> Self {
        let raw_head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-FloatSuite-Dry-Run: 1\r\nContent-Length: 0".to_owned();
        let raw_bytes = format!("{raw_head}\r\n\r\n").into_bytes();
        Self {
            ok: true,
            reached: true,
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
            error_detail: None,
            attempts: Vec::new(),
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

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex_str, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalize_local_proxy_host(host: &str) -> String {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    match trimmed {
        "0.0.0.0" => "127.0.0.1".to_owned(),
        "::" | "0:0:0:0:0:0:0:0" => "::1".to_owned(),
        other => other.to_owned(),
    }
}

fn parse_proxy_url(raw: &str) -> std::result::Result<ExternalProxy, String> {
    let trimmed = raw.trim();
    let (kind, rest, default_port) = if let Some((sc, after)) = trimmed.split_once("://") {
        match sc.to_ascii_lowercase().as_str() {
            "http" => (ProxyKind::Http, after, 80u16),
            "socks5" | "socks5h" => (ProxyKind::Socks5, after, 1080u16),
            other => {
                return Err(format!(
                    "unsupported proxy scheme '{other}': expected http:// or socks5://"
                ));
            }
        }
    } else {
        (ProxyKind::Http, trimmed, 8080u16)
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest).trim();
    if authority.is_empty() {
        return Err(format!("invalid proxy URL '{trimmed}': missing host"));
    }

    let (creds, host_port) = match authority.rsplit_once('@') {
        Some((uinfo, hp)) => (Some(uinfo), hp),
        None => (None, authority),
    };
    let (username, password) = match creds {
        Some(uinfo) => match uinfo.split_once(':') {
            Some((u, p)) => (percent_decode_simple(u), percent_decode_simple(p)),
            None => (percent_decode_simple(uinfo), String::new()),
        },
        None => (String::new(), String::new()),
    };

    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 proxy host in '{trimmed}'"))?;
        let ipv6 = &after_bracket[..end];
        let rem = &after_bracket[end + 1..];
        let port = if let Some(p_str) = rem.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid proxy port '{p_str}' in '{trimmed}'"))?
        } else if rem.is_empty() {
            default_port
        } else {
            return Err(format!("invalid proxy authority '{authority}'"));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let port = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid proxy port '{p_str}' in '{trimmed}'"))?;
        (h.to_owned(), port)
    } else {
        (host_port.to_owned(), default_port)
    };

    if host.is_empty() || port == 0 {
        return Err(format!("invalid proxy URL '{trimmed}'"));
    }

    Ok(ExternalProxy {
        kind,
        host,
        port,
        username,
        password,
    })
}

fn resolve_local_proxy_spec<'js>(
    ctx: &Ctx<'js>,
    state: &PluginStateStore,
) -> Result<ProxySpec> {
    if state.is_dry_run() {
        return Ok(ProxySpec::LocalInternal(ExternalProxy {
            kind: ProxyKind::Http,
            host: "127.0.0.1".to_owned(),
            port: 8080,
            username: String::new(),
            password: String::new(),
        }));
    }
    let Some(addr) = state.proxy_addr() else {
        return Err(throw_err(
            ctx,
            "proxy: true / \"self\" requested, but local proxy is not running; pass recordToHistory: true to log without proxy",
        ));
    };
    let mut parsed = parse_proxy_url(&addr).map_err(|e| throw_err(ctx, e))?;
    parsed.host = normalize_local_proxy_host(&parsed.host);
    Ok(ProxySpec::LocalInternal(parsed))
}

fn downstream_rule_to_external_proxy(rule: &DownstreamProxyRule) -> ExternalProxy {
    ExternalProxy {
        kind: match rule.kind {
            DownstreamProxyKind::Http => ProxyKind::Http,
            DownstreamProxyKind::Socks5 => ProxyKind::Socks5,
        },
        host: rule.host.trim().to_owned(),
        port: rule.port,
        username: rule.username.clone(),
        password: rule.password.clone(),
    }
}

fn resolve_downstream_proxy_error(rules: &ProxyRuntimeRules, name: Option<&str>) -> String {
    match name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) => {
            if rules.find_downstream(n).is_some() {
                format!("downstream proxy '{n}' is disabled")
            } else {
                format!("downstream proxy '{n}' not found")
            }
        }
        None => {
            if let Some(def) = rules
                .default_downstream
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if rules.find_downstream(def).is_some() {
                    format!("default downstream proxy '{def}' is disabled")
                } else {
                    format!("default downstream proxy '{def}' not found")
                }
            } else {
                "no default downstream proxy configured".to_owned()
            }
        }
    }
}

fn resolve_downstream_proxy_spec<'js>(
    ctx: &Ctx<'js>,
    state: &PluginStateStore,
    name: Option<&str>,
) -> Result<ProxySpec> {
    let rules = state.network_rules();
    let resolved = match name {
        Some(n) => rules.resolve_downstream(Some(n)),
        None => rules.resolve_default_downstream(),
    };
    match resolved {
        Some(rule) => Ok(ProxySpec::External(downstream_rule_to_external_proxy(rule))),
        None => Err(throw_err(ctx, resolve_downstream_proxy_error(&rules, name))),
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    if s.is_char_boundary(prefix.len()) && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_proxy_spec<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    state: &PluginStateStore,
) -> Result<ProxySpec> {
    let v: Value = obj.get("proxy")?;
    if v.is_undefined() || v.is_null() {
        return Ok(ProxySpec::Upstream);
    }
    if let Some(b) = v.as_bool() {
        if !b {
            return Ok(ProxySpec::Direct);
        }
        return resolve_local_proxy_spec(ctx, state);
    }
    if let Some(s) = v.as_string() {
        let raw = s.to_string()?;
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(ProxySpec::Auto);
        }
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("upstream")
            || trimmed.eq_ignore_ascii_case("default")
        {
            return Ok(ProxySpec::Upstream);
        }
        if trimmed.eq_ignore_ascii_case("direct") || trimmed.eq_ignore_ascii_case("none") {
            return Ok(ProxySpec::Direct);
        }
        if trimmed.eq_ignore_ascii_case("self") || trimmed.eq_ignore_ascii_case("local") {
            return resolve_local_proxy_spec(ctx, state);
        }
        if trimmed.eq_ignore_ascii_case("downstream") {
            return resolve_downstream_proxy_spec(ctx, state, None);
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "downstream:") {
            let name = rest.trim();
            if name.is_empty() {
                return Err(throw_err(
                    ctx,
                    "proxy: \"downstream:<name>\" requires a downstream proxy name",
                ));
            }
            return resolve_downstream_proxy_spec(ctx, state, Some(name));
        }
        let parsed = parse_proxy_url(trimmed).map_err(|e| throw_err(ctx, e))?;
        return Ok(ProxySpec::External(parsed));
    }
    Err(throw_err(
        ctx,
        "proxy must be \"direct\" | \"upstream\" | \"self\" | \"downstream\" | \"downstream:<name>\" | boolean | \"http://...\" | \"socks5://...\"",
    ))
}

fn encode_js_params_map<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Result<String> {
    let Some(obj) = val.as_object() else {
        return Ok(String::new());
    };
    let mut parts = Vec::new();
    for prop in obj.props::<String, Value<'js>>() {
        let (k, v) = prop?;
        if v.is_undefined() || v.is_null() {
            continue;
        }
        if let Some(arr) = v.as_array() {
            for i in 0..arr.len() {
                let elem: Value = arr.get(i)?;
                if elem.is_undefined() || elem.is_null() {
                    continue;
                }
                let s = js_val_to_string(ctx, elem)?;
                parts.push(format!(
                    "{}={}",
                    percent_encode_component(&k),
                    percent_encode_component(&s)
                ));
            }
        } else {
            let s = js_val_to_string(ctx, v)?;
            parts.push(format!(
                "{}={}",
                percent_encode_component(&k),
                percent_encode_component(&s)
            ));
        }
    }
    Ok(parts.join("&"))
}

fn merge_cookies_into_headers<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    headers: &mut Vec<(String, String)>,
) -> Result<()> {
    let Some(cobj) = val.as_object() else {
        return Ok(());
    };
    let mut pairs = Vec::new();
    for prop in cobj.props::<String, Value<'js>>() {
        let (k, v) = prop?;
        if v.is_undefined() || v.is_null() {
            continue;
        }
        pairs.push(format!("{k}={}", js_val_to_string(ctx, v)?));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let added = pairs.join("; ");
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
    {
        if existing.trim().is_empty() {
            *existing = added;
        } else {
            existing.push_str("; ");
            existing.push_str(&added);
        }
    } else {
        headers.push(("Cookie".to_owned(), added));
    }
    Ok(())
}

fn apply_auth_into_headers<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    headers: &mut Vec<(String, String)>,
) -> Result<()> {
    if val.is_undefined() || val.is_null() {
        return Ok(());
    }
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        return Ok(());
    }
    let Some(aobj) = val.as_object() else {
        return Err(throw_err(
            ctx,
            "auth must be { bearer } or { username, password } or { basic: [user, pass] }",
        ));
    };
    if let Some(tok) = opt_string(aobj, "bearer")? {
        headers.push(("Authorization".to_owned(), format!("Bearer {tok}")));
        return Ok(());
    }
    let basic_val: Value = aobj.get("basic")?;
    if let Some(arr) = basic_val.as_array()
        && arr.len() >= 2
    {
        let u = js_val_to_string(ctx, arr.get(0)?)?;
        let p = js_val_to_string(ctx, arr.get(1)?)?;
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}").as_bytes());
        headers.push(("Authorization".to_owned(), format!("Basic {encoded}")));
        return Ok(());
    }
    let user = opt_string(aobj, "username")?.or(opt_string(aobj, "user")?);
    let pass = opt_string(aobj, "password")?.or(opt_string(aobj, "pass")?);
    if user.is_some() || pass.is_some() {
        let u = user.unwrap_or_default();
        let p = pass.unwrap_or_default();
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}").as_bytes());
        headers.push(("Authorization".to_owned(), format!("Basic {encoded}")));
    }
    Ok(())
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

#[allow(clippy::too_many_arguments)]
fn parse_request_spec<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    default_method: Option<&str>,
    default_timeout_ms: u64,
    default_record_history: bool,
    default_throw_on_error: bool,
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
    let read_idle_raw: Value = obj.get("readIdleTimeoutMs")?;
    let read_idle_timeout_ms = if read_idle_raw.is_undefined() || read_idle_raw.is_null() {
        Some(DEFAULT_HTTP_READ_IDLE_TIMEOUT_MS)
    } else {
        let ms = opt_u64(&obj, "readIdleTimeoutMs", DEFAULT_HTTP_READ_IDLE_TIMEOUT_MS)?;
        if ms == 0 {
            None
        } else {
            Some(ms.clamp(25, MAX_HTTP_TIMEOUT_MS))
        }
    };
    let follow_redirects = opt_bool(&obj, "followRedirects", false)?;
    let max_redirects = (opt_u64(&obj, "maxRedirects", 5)? as usize).min(20);
    let insecure = opt_bool(&obj, "insecure", true)?;
    let sni = opt_string(&obj, "sni")?;
    let connect_host = opt_string(&obj, "connectHost")?;
    let record_to_history = {
        let v1: Value = obj.get("recordToHistory")?;
        if let Some(b) = v1.as_bool() {
            b
        } else {
            opt_bool(&obj, "recordHistory", default_record_history)?
        }
    };
    let history_tags = parse_history_tags(&obj, plugin_id)?;
    let proxy = parse_proxy_spec(ctx, &obj, state)?;
    let mut fallback_plain_http = opt_bool(&obj, "fallbackPlainHttp", false)?;
    let explicit_scheme_opt = opt_string(&obj, "scheme")?.map(|s| s.trim().to_ascii_lowercase());
    if explicit_scheme_opt.as_deref() == Some("auto") {
        fallback_plain_http = true;
    }
    let bypass_host_overrides = opt_bool(&obj, "bypassHostOverrides", false)?;
    let decompress = opt_bool(&obj, "decompress", true)?;
    let max_response_bytes = (opt_u64(&obj, "maxResponseBytes", DEFAULT_MAX_RESPONSE_BYTES as u64)?
        as usize)
        .clamp(1024, HARD_MAX_RESPONSE_BYTES);
    let retries = (opt_u64(&obj, "retries", 0)? as usize).min(MAX_HTTP_RETRIES);
    let retry_delay_ms = opt_u64(&obj, "retryDelayMs", DEFAULT_HTTP_RETRY_DELAY_MS)?
        .min(MAX_HTTP_RETRY_DELAY_MS);
    let throw_on_error = opt_bool(&obj, "throwOnError", default_throw_on_error)?;

    let raw_val: Value = obj.get("raw")?;
    if !raw_val.is_undefined() && !raw_val.is_null() {
        let raw_wire = value_to_bytes(ctx, raw_val)?;
        let scheme = match explicit_scheme_opt.as_deref() {
            Some("auto") => "https".to_owned(),
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => "http".to_owned(),
        };
        let host = opt_string(&obj, "host")?
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| throw_err(ctx, "fs.http.raw requires non-empty 'host'"))?;
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let port = parse_valid_port(ctx, &obj, Some(default_port), "fs.http.raw")?;
        let auto_cl = opt_bool(&obj, "autoContentLength", false)?;
        let keep_alive = opt_bool(&obj, "keepAlive", false)?;
        let auto_connection_close = opt_bool(&obj, "autoConnectionClose", !keep_alive)?;
        let (method, path, query) = extract_raw_request_line_meta(&raw_wire);
        return Ok(HttpRequestSpec {
            kind: HttpRequestKind::Raw {
                target: TargetEndpoint { scheme, host, port },
                method,
                path,
                query,
                raw_wire,
                auto_content_length: auto_cl,
                auto_connection_close,
            },
            timeout_ms,
            read_idle_timeout_ms,
            follow_redirects: false,
            max_redirects: 0,
            insecure,
            sni,
            connect_host,
            record_to_history,
            history_tags,
            proxy,
            fallback_plain_http,
            bypass_host_overrides,
            decompress,
            max_response_bytes,
            retries,
            retry_delay_ms,
            throw_on_error,
        });
    }

    let mut url = if let Some(url_str) = opt_string(&obj, "url")? {
        let (parsed, auto_sc) = parse_http_url_with_auto(&url_str).map_err(|e| throw_err(ctx, e))?;
        if auto_sc {
            fallback_plain_http = true;
        }
        parsed
    } else if let Some(host) = opt_string(&obj, "host")? {
        let scheme = match explicit_scheme_opt.as_deref() {
            Some("auto") => "https".to_owned(),
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => "http".to_owned(),
        };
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

    // Request sugar: `params` object merged into URL query
    let params_val: Value = obj.get("params")?;
    if !params_val.is_undefined() && !params_val.is_null() {
        let extra_q = encode_js_params_map(ctx, params_val)?;
        if !extra_q.is_empty() {
            if url.query.is_empty() {
                url.query = extra_q;
            } else {
                url.query.push('&');
                url.query.push_str(&extra_q);
            }
        }
    }

    let method = opt_string(&obj, "method")?
        .or_else(|| default_method.map(str::to_owned))
        .unwrap_or_else(|| "GET".to_owned())
        .to_ascii_uppercase();
    let mut headers = parse_headers_from_js(ctx, obj.get("headers")?)?;
    let auto_content_length = opt_bool(&obj, "autoContentLength", true)?;

    // Request sugar: `cookies` object merged into `Cookie` header
    let cookies_val: Value = obj.get("cookies")?;
    if !cookies_val.is_undefined() && !cookies_val.is_null() {
        merge_cookies_into_headers(ctx, cookies_val, &mut headers)?;
    }

    // Request sugar: `auth` (`{ bearer }` or `{ username, password }` or `{ basic: [u, p] }`)
    let auth_val: Value = obj.get("auth")?;
    if !auth_val.is_undefined() && !auth_val.is_null() {
        apply_auth_into_headers(ctx, auth_val, &mut headers)?;
    }

    let json_val: Value = obj.get("json")?;
    let form_val: Value = obj.get("form")?;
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
    } else if !form_val.is_undefined() && !form_val.is_null() {
        let encoded = encode_js_params_map(ctx, form_val)?;
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push((
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ));
        }
        encoded.into_bytes()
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
        read_idle_timeout_ms,
        follow_redirects,
        max_redirects,
        insecure,
        sni,
        connect_host,
        record_to_history,
        history_tags,
        proxy,
        fallback_plain_http,
        bypass_host_overrides,
        decompress,
        max_response_bytes,
        retries,
        retry_delay_ms,
        throw_on_error,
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
    internal_proxy_token: Option<&str>,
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
    let mut has_accept = false;
    let mut has_cl = false;
    let mut has_te = false;

    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        } else if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        } else if k.eq_ignore_ascii_case("accept") {
            has_accept = true;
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
        head.push_str("User-Agent: FloatSuite/1.0\r\n");
    }
    if !has_accept {
        head.push_str("Accept: */*\r\n");
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    if let Some(token) = internal_proxy_token {
        head.push_str(PLUGIN_INTERNAL_HEADER);
        head.push_str(": ");
        head.push_str(token);
        head.push_str("\r\n");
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

fn raw_wire_has_header(raw: &[u8], wanted: &str) -> bool {
    let head = if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        &raw[..pos]
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        &raw[..pos]
    } else {
        raw
    };
    let head_str = String::from_utf8_lossy(head);
    for line in head_str.lines().skip(1) {
        if let Some((k, _)) = line.trim_end_matches('\r').split_once(':')
            && k.trim().eq_ignore_ascii_case(wanted)
        {
            return true;
        }
    }
    false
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

fn strip_ipv6_brackets(host: &str) -> &str {
    host.trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| host.trim())
}

#[derive(Debug, Clone)]
enum ResolvedTransport {
    Direct {
        dial_host: String,
        use_host_overrides: bool,
    },
    HttpProxyPlain {
        proxy_host: String,
        proxy_port: u16,
        username: String,
        password: String,
        is_local_internal: bool,
    },
    HttpProxyConnect {
        proxy_host: String,
        proxy_port: u16,
        username: String,
        password: String,
        is_local_internal: bool,
    },
    Socks5 {
        proxy_host: String,
        proxy_port: u16,
        username: String,
        password: String,
    },
}

fn resolve_transport(
    target: &TargetEndpoint,
    proxy: &ProxySpec,
    rules: &ProxyRuntimeRules,
    bypass_host_overrides: bool,
    connect_host: Option<&str>,
) -> ResolvedTransport {
    let use_tls = target.scheme.eq_ignore_ascii_case("https");
    match proxy {
        ProxySpec::Direct => ResolvedTransport::Direct {
            dial_host: connect_host.unwrap_or(&target.host).to_owned(),
            use_host_overrides: !bypass_host_overrides && connect_host.is_none(),
        },
        ProxySpec::Upstream | ProxySpec::Auto => {
            if let Some(ch) = connect_host {
                return ResolvedTransport::Direct {
                    dial_host: ch.to_owned(),
                    use_host_overrides: false,
                };
            }
            let clean_host = strip_ipv6_brackets(&target.host);
            if let Some(rule) = rules.resolve_upstream(clean_host) {
                match rule.kind {
                    UpstreamProxyKind::Direct => ResolvedTransport::Direct {
                        dial_host: target.host.clone(),
                        use_host_overrides: !bypass_host_overrides,
                    },
                    UpstreamProxyKind::Socks5 => ResolvedTransport::Socks5 {
                        proxy_host: rule.proxy_host.clone(),
                        proxy_port: rule.proxy_port,
                        username: rule.username.clone(),
                        password: rule.password.clone(),
                    },
                    UpstreamProxyKind::Http => {
                        if use_tls {
                            ResolvedTransport::HttpProxyConnect {
                                proxy_host: rule.proxy_host.clone(),
                                proxy_port: rule.proxy_port,
                                username: rule.username.clone(),
                                password: rule.password.clone(),
                                is_local_internal: false,
                            }
                        } else {
                            // Plain HTTP over an HTTP proxy uses absolute-URI forwarding without
                            // forcing `CONNECT host:80` (which many HTTP proxies reject/stall on).
                            ResolvedTransport::HttpProxyPlain {
                                proxy_host: rule.proxy_host.clone(),
                                proxy_port: rule.proxy_port,
                                username: rule.username.clone(),
                                password: rule.password.clone(),
                                is_local_internal: false,
                            }
                        }
                    }
                }
            } else {
                ResolvedTransport::Direct {
                    dial_host: target.host.clone(),
                    use_host_overrides: !bypass_host_overrides,
                }
            }
        }
        ProxySpec::External(p) => match p.kind {
            ProxyKind::Socks5 => ResolvedTransport::Socks5 {
                proxy_host: p.host.clone(),
                proxy_port: p.port,
                username: p.username.clone(),
                password: p.password.clone(),
            },
            ProxyKind::Http => {
                if use_tls {
                    ResolvedTransport::HttpProxyConnect {
                        proxy_host: p.host.clone(),
                        proxy_port: p.port,
                        username: p.username.clone(),
                        password: p.password.clone(),
                        is_local_internal: false,
                    }
                } else {
                    ResolvedTransport::HttpProxyPlain {
                        proxy_host: p.host.clone(),
                        proxy_port: p.port,
                        username: p.username.clone(),
                        password: p.password.clone(),
                        is_local_internal: false,
                    }
                }
            }
        },
        ProxySpec::LocalInternal(p) => {
            if use_tls {
                ResolvedTransport::HttpProxyConnect {
                    proxy_host: p.host.clone(),
                    proxy_port: p.port,
                    username: p.username.clone(),
                    password: p.password.clone(),
                    is_local_internal: true,
                }
            } else {
                ResolvedTransport::HttpProxyPlain {
                    proxy_host: p.host.clone(),
                    proxy_port: p.port,
                    username: p.username.clone(),
                    password: p.password.clone(),
                    is_local_internal: true,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_plugin_http_wire(
    target: &TargetEndpoint,
    raw_wire: &[u8],
    method: &str,
    proxy: &ProxySpec,
    rules: &ProxyRuntimeRules,
    bypass_host_overrides: bool,
    connect_host: Option<&str>,
    sni_override: Option<&str>,
    strict_tls: bool,
    timeout: Duration,
    read_opts: ReadResponseOptions,
    internal_proxy_token: Option<&str>,
    mut cancel_rx: watch::Receiver<bool>,
) -> std::result::Result<(RawHttpResponse, u64), String> {
    if *cancel_rx.borrow() {
        return Err("operation cancelled".to_owned());
    }
    let use_tls = if target.scheme.eq_ignore_ascii_case("https") {
        true
    } else if target.scheme.eq_ignore_ascii_case("http") {
        false
    } else {
        return Err(format!("unsupported scheme '{}'", target.scheme));
    };

    let started = Instant::now();
    let transport = resolve_transport(target, proxy, rules, bypass_host_overrides, connect_host);
    let mut wire_bytes = raw_wire.to_vec();
    let internal_header_val = internal_proxy_token.unwrap_or("1");

    // Rewrite plain HTTP requests sent over an HTTP proxy to absolute-form and attach Basic
    // `Proxy-Authorization` when configured.
    match &transport {
        ResolvedTransport::HttpProxyPlain {
            username,
            password,
            is_local_internal,
            ..
        } => {
            wire_bytes = rewrite_raw_first_line_to_absolute(&wire_bytes, target);
            if let Some(auth_val) = format_proxy_authorization_basic(username, password)
                && !raw_wire_has_header(&wire_bytes, "proxy-authorization")
            {
                wire_bytes =
                    inject_header_into_raw_wire(&wire_bytes, "Proxy-Authorization", &auth_val);
            }
            if *is_local_internal && !raw_wire_has_header(&wire_bytes, PLUGIN_INTERNAL_HEADER) {
                wire_bytes = inject_header_into_raw_wire(
                    &wire_bytes,
                    PLUGIN_INTERNAL_HEADER,
                    internal_header_val,
                );
            }
        }
        ResolvedTransport::HttpProxyConnect {
            is_local_internal: true,
            ..
        } if !raw_wire_has_header(&wire_bytes, PLUGIN_INTERNAL_HEADER) => {
            wire_bytes = inject_header_into_raw_wire(
                &wire_bytes,
                PLUGIN_INTERNAL_HEADER,
                internal_header_val,
            );
        }
        _ => {}
    }

    let target_host = target.host.clone();
    let target_port = target.port;
    let sni_host = strip_ipv6_brackets(sni_override.unwrap_or(&target.host)).to_owned();
    let method_owned = method.to_owned();
    let rules_cloned = rules.clone();

    let fut = async move {
        let tcp = match transport {
            ResolvedTransport::Direct {
                dial_host,
                use_host_overrides,
            } => connect_direct_with_overrides(
                &dial_host,
                target_port,
                use_host_overrides.then_some(&rules_cloned),
            )
            .await
            .map_err(|e| format!("connect error: {e}"))?,
            ResolvedTransport::HttpProxyPlain {
                proxy_host,
                proxy_port,
                ..
            } => {
                let clean_proxy = strip_ipv6_brackets(&proxy_host);
                let tcp = TcpStream::connect((clean_proxy, proxy_port))
                    .await
                    .map_err(|e| format!("HTTP proxy connect error ({clean_proxy}:{proxy_port}): {e}"))?;
                let _ = tcp.set_nodelay(true);
                tcp
            }
            ResolvedTransport::HttpProxyConnect {
                proxy_host,
                proxy_port,
                username,
                password,
                ..
            } => connect_via_http_proxy_direct(
                &target_host,
                target_port,
                &proxy_host,
                proxy_port,
                &username,
                &password,
            )
            .await
            .map_err(|e| format!("HTTP proxy CONNECT error: {e}"))?,
            ResolvedTransport::Socks5 {
                proxy_host,
                proxy_port,
                username,
                password,
            } => connect_via_socks5_direct(
                &target_host,
                target_port,
                &proxy_host,
                proxy_port,
                &username,
                &password,
            )
            .await
            .map_err(|e| format!("SOCKS5 proxy error: {e}"))?,
        };
        let _ = tcp.set_nodelay(true);

        if use_tls {
            let server_name = ServerName::try_from(sni_host.clone())
                .map_err(|e| format!("TLS error: invalid SNI '{sni_host}': {e}"))?;
            let connector = TlsConnector::from(build_tls_client_config(strict_tls));
            let mut tls = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("TLS handshake error ({sni_host}): {e}"))?;
            tls.write_all(&wire_bytes)
                .await
                .map_err(|e| format!("write error: {e}"))?;
            tls.flush().await.map_err(|e| format!("flush error: {e}"))?;
            let mut tls_reader = BufReader::new(tls);
            read_raw_response_with_options(&mut tls_reader, &method_owned, read_opts)
                .await
                .map_err(|e| format!("read error: {e}"))
        } else {
            let mut tcp = tcp;
            tcp.write_all(&wire_bytes)
                .await
                .map_err(|e| format!("write error: {e}"))?;
            tcp.flush().await.map_err(|e| format!("flush error: {e}"))?;
            let mut reader = BufReader::new(tcp);
            read_raw_response_with_options(&mut reader, &method_owned, read_opts)
                .await
                .map_err(|e| format!("read error: {e}"))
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
        timed = tokio::time::timeout(timeout, fut) => match timed {
            Ok(res) => res?,
            Err(_) => return Err(format!("request timed out after {}ms", timeout.as_millis())),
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

fn proxy_spec_label(proxy: &ProxySpec, resolved: &ResolvedTransport) -> String {
    match proxy {
        ProxySpec::Direct => "direct".to_owned(),
        ProxySpec::Upstream | ProxySpec::Auto => match resolved {
            ResolvedTransport::Direct { .. } => "direct".to_owned(),
            _ => "upstream".to_owned(),
        },
        ProxySpec::LocalInternal(_) => "self".to_owned(),
        ProxySpec::External(p) => {
            let sc = match p.kind {
                ProxyKind::Http => "http",
                ProxyKind::Socks5 => "socks5",
            };
            format!("{sc}://{}:{}", p.host, p.port)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_plugin_http_wire_with_proxy_auto(
    target: &TargetEndpoint,
    raw_wire: &[u8],
    method: &str,
    proxy: &ProxySpec,
    rules: &ProxyRuntimeRules,
    bypass_host_overrides: bool,
    connect_host: Option<&str>,
    sni_override: Option<&str>,
    strict_tls: bool,
    deadline: Instant,
    read_opts: ReadResponseOptions,
    internal_proxy_token: Option<&str>,
    cancel_rx: watch::Receiver<bool>,
    attempts: &mut Vec<HttpAttemptRecord>,
) -> std::result::Result<(RawHttpResponse, u64), HttpFailure> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpFailure::from_msg(
            "request timed out".to_owned(),
            attempts.clone(),
        ));
    }

    if matches!(proxy, ProxySpec::Auto) {
        let upstream_transport = resolve_transport(
            target,
            &ProxySpec::Upstream,
            rules,
            bypass_host_overrides,
            connect_host,
        );
        if !matches!(upstream_transport, ResolvedTransport::Direct { .. }) {
            let t0 = Instant::now();
            match send_plugin_http_wire(
                target,
                raw_wire,
                method,
                &ProxySpec::Upstream,
                rules,
                bypass_host_overrides,
                connect_host,
                sni_override,
                strict_tls,
                remaining,
                read_opts,
                internal_proxy_token,
                cancel_rx.clone(),
            )
            .await
            {
                Ok((resp, ms)) => {
                    attempts.push(HttpAttemptRecord {
                        scheme: target.scheme.clone(),
                        proxy: "upstream".to_owned(),
                        ok: true,
                        status: Some(resp.status_code),
                        duration_ms: ms,
                        error_kind: None,
                        error: None,
                    });
                    return Ok((resp, ms));
                }
                Err(err) => {
                    let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let kind = classify_http_error(&err);
                    attempts.push(HttpAttemptRecord {
                        scheme: target.scheme.clone(),
                        proxy: "upstream".to_owned(),
                        ok: false,
                        status: None,
                        duration_ms: ms,
                        error_kind: Some(kind),
                        error: Some(err.clone()),
                    });
                    if kind == HttpErrorKind::Cancelled || kind == HttpErrorKind::TlsPlainHttp {
                        return Err(HttpFailure {
                            kind,
                            message: err,
                            attempts: attempts.clone(),
                        });
                    }
                    // Fall back to direct on proxy/connect/timeout error
                    let rem2 = deadline.saturating_duration_since(Instant::now());
                    if rem2.is_zero() {
                        return Err(HttpFailure::from_msg(
                            "request timed out".to_owned(),
                            attempts.clone(),
                        ));
                    }
                    let t1 = Instant::now();
                    return match send_plugin_http_wire(
                        target,
                        raw_wire,
                        method,
                        &ProxySpec::Direct,
                        rules,
                        bypass_host_overrides,
                        connect_host,
                        sni_override,
                        strict_tls,
                        rem2,
                        read_opts,
                        internal_proxy_token,
                        cancel_rx,
                    )
                    .await
                    {
                        Ok((resp, ms2)) => {
                            attempts.push(HttpAttemptRecord {
                                scheme: target.scheme.clone(),
                                proxy: "direct".to_owned(),
                                ok: true,
                                status: Some(resp.status_code),
                                duration_ms: ms2,
                                error_kind: None,
                                error: None,
                            });
                            Ok((resp, ms2))
                        }
                        Err(err2) => {
                            let ms2 = u64::try_from(t1.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let kind2 = classify_http_error(&err2);
                            attempts.push(HttpAttemptRecord {
                                scheme: target.scheme.clone(),
                                proxy: "direct".to_owned(),
                                ok: false,
                                status: None,
                                duration_ms: ms2,
                                error_kind: Some(kind2),
                                error: Some(err2.clone()),
                            });
                            Err(HttpFailure {
                                kind: kind2,
                                message: err2,
                                attempts: attempts.clone(),
                            })
                        }
                    };
                }
            }
        }
    }

    let resolved = resolve_transport(target, proxy, rules, bypass_host_overrides, connect_host);
    let p_label = proxy_spec_label(proxy, &resolved);
    let t0 = Instant::now();
    match send_plugin_http_wire(
        target,
        raw_wire,
        method,
        proxy,
        rules,
        bypass_host_overrides,
        connect_host,
        sni_override,
        strict_tls,
        remaining,
        read_opts,
        internal_proxy_token,
        cancel_rx,
    )
    .await
    {
        Ok((resp, ms)) => {
            attempts.push(HttpAttemptRecord {
                scheme: target.scheme.clone(),
                proxy: p_label,
                ok: true,
                status: Some(resp.status_code),
                duration_ms: ms,
                error_kind: None,
                error: None,
            });
            Ok((resp, ms))
        }
        Err(err) => {
            let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
            let kind = classify_http_error(&err);
            attempts.push(HttpAttemptRecord {
                scheme: target.scheme.clone(),
                proxy: p_label,
                ok: false,
                status: None,
                duration_ms: ms,
                error_kind: Some(kind),
                error: Some(err.clone()),
            });
            Err(HttpFailure {
                kind,
                message: err,
                attempts: attempts.clone(),
            })
        }
    }
}

async fn execute_http_spec(
    spec: HttpRequestSpec,
    effective_timeout: Duration,
    cancel: Arc<AtomicBool>,
    state: PluginStateStore,
) -> std::result::Result<CompletedHttpResponse, HttpFailure> {
    let overall_started = Instant::now();
    let deadline = overall_started + effective_timeout;
    let (cancel_rx, stop_poller) = spawn_cancel_bridge(Arc::clone(&cancel));
    let res = execute_http_spec_with_retries(spec, deadline, cancel_rx, &state).await;
    stop_poller.store(true, Ordering::Release);
    res
}

/// Incremental HTTP response events emitted by [`spawn_plugin_ai_http_post_stream`].
pub(crate) enum AiStreamEvent {
    Head { status: u16, content_type: String },
    BodyChunk(Vec<u8>),
    Done,
    Error(String),
}

async fn read_header_block_cancellable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    deadline: Instant,
    cancel_rx: &mut watch::Receiver<bool>,
) -> std::result::Result<Vec<u8>, String> {
    let mut head = Vec::with_capacity(1024);
    let mut line = Vec::with_capacity(256);
    loop {
        line.clear();
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("AI 请求超时（等待响应头）".to_owned());
        }
        let n = tokio::select! {
            biased;
            () = async {
                while !*cancel_rx.borrow_and_update() {
                    if cancel_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => return Err("operation cancelled".to_owned()),
            res = tokio::time::timeout(rem, reader.read_until(b'\n', &mut line)) => {
                match res {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(format!("read error: {e}")),
                    Err(_) => return Err("AI 请求超时（等待响应头）".to_owned()),
                }
            }
        };
        if n == 0 {
            return Err("read error: unexpected EOF while reading response headers".to_owned());
        }
        head.extend_from_slice(&line);
        if head.len() > 128 * 1024 {
            return Err("read error: response headers too large".to_owned());
        }
        if line == b"\r\n" || line == b"\n" {
            return Ok(head);
        }
    }
}

async fn read_stream_chunk_cancellable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    deadline: Instant,
    idle: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> std::result::Result<Vec<u8>, String> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err("AI 请求超时".to_owned());
    }
    let step_timeout = rem.min(idle);
    let data = tokio::select! {
        biased;
        () = async {
            while !*cancel_rx.borrow_and_update() {
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => return Err("operation cancelled".to_owned()),
        res = tokio::time::timeout(step_timeout, reader.fill_buf()) => {
            match res {
                Ok(Ok(buf)) => {
                    let v = buf.to_vec();
                    let len = v.len();
                    reader.consume(len);
                    v
                }
                Ok(Err(e)) => return Err(format!("read error: {e}")),
                Err(_) => return Err("AI 流式响应超时".to_owned()),
            }
        }
    };
    Ok(data)
}

async fn read_exact_stream_cancellable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    mut remaining: usize,
    deadline: Instant,
    idle: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    mut on_chunk: impl FnMut(Vec<u8>) -> bool,
) -> std::result::Result<(), String> {
    while remaining > 0 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("AI 请求超时".to_owned());
        }
        let step_timeout = rem.min(idle);
        let chunk = tokio::select! {
            biased;
            () = async {
                while !*cancel_rx.borrow_and_update() {
                    if cancel_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => return Err("operation cancelled".to_owned()),
            res = tokio::time::timeout(step_timeout, reader.fill_buf()) => {
                match res {
                    Ok(Ok(buf)) => {
                        if buf.is_empty() {
                            return Ok(());
                        }
                        let take = buf.len().min(remaining);
                        let v = buf[..take].to_vec();
                        reader.consume(take);
                        v
                    }
                    Ok(Err(e)) => return Err(format!("read error: {e}")),
                    Err(_) => return Err("AI 流式响应超时".to_owned()),
                }
            }
        };
        remaining = remaining.saturating_sub(chunk.len());
        if !on_chunk(chunk) {
            return Err("operation cancelled".to_owned());
        }
    }
    Ok(())
}

async fn read_line_cancellable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    deadline: Instant,
    idle: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let mut line = Vec::with_capacity(64);
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err("AI 请求超时".to_owned());
    }
    let step_timeout = rem.min(idle);
    let n = tokio::select! {
        biased;
        () = async {
            while !*cancel_rx.borrow_and_update() {
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } => return Err("operation cancelled".to_owned()),
        res = tokio::time::timeout(step_timeout, reader.read_until(b'\n', &mut line)) => {
            match res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(format!("read error: {e}")),
                Err(_) => return Err("AI 流式响应超时".to_owned()),
            }
        }
    };
    if n == 0 {
        Ok(None)
    } else {
        Ok(Some(line))
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_http_response_body<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    status: u16,
    content_type: String,
    is_chunked: bool,
    content_length: Option<usize>,
    content_encoding: Option<String>,
    deadline: Instant,
    idle: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    tx: &crossbeam_channel::Sender<AiStreamEvent>,
) -> std::result::Result<(), String> {
    let max_body_bytes: usize = 16 * 1024 * 1024;
    if tx.send(AiStreamEvent::Head { status, content_type }).is_err() {
        return Err("operation cancelled".to_owned());
    }

    let needs_decompress = content_encoding
        .as_deref()
        .map(str::trim)
        .is_some_and(|e| !e.is_empty() && !e.eq_ignore_ascii_case("identity"));

    let mut total_read: usize = 0;
    let mut compressed_buf: Vec<u8> = Vec::new();
    let mut emit = |chunk: Vec<u8>| -> bool {
        if chunk.is_empty() {
            return true;
        }
        total_read = total_read.saturating_add(chunk.len());
        if total_read > max_body_bytes {
            return false;
        }
        if needs_decompress {
            compressed_buf.extend_from_slice(&chunk);
            true
        } else {
            tx.send(AiStreamEvent::BodyChunk(chunk)).is_ok()
        }
    };

    if is_chunked {
        loop {
            let Some(size_line) = read_line_cancellable(reader, deadline, idle, cancel_rx).await?
            else {
                break;
            };
            let size_str = String::from_utf8_lossy(&size_line);
            let hex_part = size_str
                .trim()
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            if hex_part.is_empty() {
                continue;
            }
            let Ok(chunk_size) = usize::from_str_radix(hex_part, 16) else {
                return Err(format!("invalid chunk size in AI stream: {hex_part}"));
            };
            if chunk_size == 0 {
                // Consume optional trailing headers until blank line.
                while let Some(trailer) =
                    read_line_cancellable(reader, deadline, idle, cancel_rx).await?
                {
                    if trailer == b"\r\n" || trailer == b"\n" {
                        break;
                    }
                }
                break;
            }
            read_exact_stream_cancellable(reader, chunk_size, deadline, idle, cancel_rx, &mut emit)
                .await?;
            // Consume CRLF after chunk payload.
            let _ = read_line_cancellable(reader, deadline, idle, cancel_rx).await?;
        }
    } else if let Some(len) = content_length {
        read_exact_stream_cancellable(reader, len, deadline, idle, cancel_rx, &mut emit).await?;
    } else {
        loop {
            let chunk = read_stream_chunk_cancellable(reader, deadline, idle, cancel_rx).await?;
            if chunk.is_empty() {
                break;
            }
            if !emit(chunk) {
                return Err("operation cancelled".to_owned());
            }
        }
    }

    if needs_decompress && !compressed_buf.is_empty() {
        let decoded = floatsuite_core::http_wire::decompress_body_prefix(
            &compressed_buf,
            content_encoding.as_deref(),
            max_body_bytes,
        )
        .unwrap_or(compressed_buf);
        let _ = tx.send(AiStreamEvent::BodyChunk(decoded));
    }

    let _ = tx.send(AiStreamEvent::Done);
    Ok(())
}

struct ParsedStreamHead {
    status: u16,
    content_type: String,
    is_chunked: bool,
    content_length: Option<usize>,
    content_encoding: Option<String>,
    location: Option<String>,
}

fn parse_stream_response_head(raw_head: &[u8]) -> std::result::Result<ParsedStreamHead, String> {
    let text = String::from_utf8_lossy(raw_head);
    let mut lines = text.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| "AI 响应缺少 HTTP 状态行".to_owned())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("AI 响应状态行无效: {status_line}"))?;

    let mut content_type = String::new();
    let mut is_chunked = false;
    let mut content_length = None;
    let mut content_encoding = None;
    let mut location = None;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            if val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        } else if key.eq_ignore_ascii_case("content-length") {
            if let Ok(n) = val.parse::<usize>() {
                content_length = Some(n);
            }
        } else if key.eq_ignore_ascii_case("content-encoding") {
            content_encoding = Some(val.to_owned());
        } else if key.eq_ignore_ascii_case("location") {
            location = Some(val.to_owned());
        }
    }

    Ok(ParsedStreamHead {
        status,
        content_type,
        is_chunked,
        content_length,
        content_encoding,
        location,
    })
}

/// Spawns a streaming OpenAI-compatible HTTP `POST` on the shared Tokio runtime, pushing response
/// headers and incremental decoded body chunks to `tx` immediately as bytes arrive over the wire.
///
/// Reuses FloatSuite's TLS, upstream proxy rules, redirects, and cooperative cancellation without
/// recording LLM traffic into capture History.
pub(crate) fn spawn_plugin_ai_http_post_stream(
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    state: PluginStateStore,
) -> crossbeam_channel::Receiver<AiStreamEvent> {
    let (tx, rx) = crossbeam_channel::unbounded();
    shared_tokio_runtime().spawn(async move {
        let res = run_plugin_ai_http_post_stream(url, headers, body, timeout, cancel, state, &tx).await;
        if let Err(err) = res {
            let _ = tx.send(AiStreamEvent::Error(err));
        }
    });
    rx
}

async fn run_plugin_ai_http_post_stream(
    initial_url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    state: PluginStateStore,
    tx: &crossbeam_channel::Sender<AiStreamEvent>,
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + timeout;
    let idle = timeout.min(Duration::from_secs(180));
    let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
    let rules = state.network_rules();
    let mut current_url = parse_http_url(&initial_url)?;

    let result = async {
        for _hop in 0..=5 {
            if *cancel_rx.borrow() {
                return Err("operation cancelled".to_owned());
            }
            let target = TargetEndpoint {
                scheme: current_url.scheme.clone(),
                host: current_url.host.clone(),
                port: current_url.port,
            };
            let use_tls = target.scheme.eq_ignore_ascii_case("https");
            let transport =
                resolve_transport(&target, &ProxySpec::Upstream, &rules, false, None);
            let absolute_target = matches!(transport, ResolvedTransport::HttpProxyPlain { .. });
            let mut req_headers = headers.clone();
            if !req_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
            {
                req_headers.push(("Accept-Encoding".to_owned(), "identity".to_owned()));
            }
            let mut wire = build_structured_wire(
                &current_url,
                "POST",
                &req_headers,
                &body,
                true,
                absolute_target,
                None,
            );
            if let ResolvedTransport::HttpProxyPlain {
                ref username,
                ref password,
                ..
            } = transport
                && let Some(auth_val) = format_proxy_authorization_basic(username, password)
                && !raw_wire_has_header(&wire, "proxy-authorization")
            {
                wire = inject_header_into_raw_wire(&wire, "Proxy-Authorization", &auth_val);
            }

            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("AI 请求超时".to_owned());
            }
            let rules_ref = &rules;
            let connect_fut = async {
                match transport {
                    ResolvedTransport::Direct {
                        dial_host,
                        use_host_overrides,
                    } => connect_direct_with_overrides(
                        &dial_host,
                        target.port,
                        use_host_overrides.then_some(rules_ref),
                    )
                    .await
                    .map_err(|e| format!("connect error: {e}")),
                    ResolvedTransport::HttpProxyPlain {
                        proxy_host,
                        proxy_port,
                        ..
                    } => {
                        let clean = strip_ipv6_brackets(&proxy_host);
                        TcpStream::connect((clean, proxy_port))
                            .await
                            .map_err(|e| format!("HTTP proxy connect error: {e}"))
                    }
                    ResolvedTransport::HttpProxyConnect {
                        proxy_host,
                        proxy_port,
                        username,
                        password,
                        ..
                    } => connect_via_http_proxy_direct(
                        &target.host,
                        target.port,
                        &proxy_host,
                        proxy_port,
                        &username,
                        &password,
                    )
                    .await
                    .map_err(|e| format!("HTTP proxy CONNECT error: {e}")),
                    ResolvedTransport::Socks5 {
                        proxy_host,
                        proxy_port,
                        username,
                        password,
                    } => connect_via_socks5_direct(
                        &target.host,
                        target.port,
                        &proxy_host,
                        proxy_port,
                        &username,
                        &password,
                    )
                    .await
                    .map_err(|e| format!("SOCKS5 proxy error: {e}")),
                }
            };

            let tcp = tokio::select! {
                biased;
                () = async {
                    while !*cancel_rx.borrow_and_update() {
                        if cancel_rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => return Err("operation cancelled".to_owned()),
                res = tokio::time::timeout(rem, connect_fut) => {
                    match res {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => return Err(e),
                        Err(_) => return Err("AI 连接超时".to_owned()),
                    }
                }
            };
            let _ = tcp.set_nodelay(true);

            if use_tls {
                let sni = strip_ipv6_brackets(&target.host).to_owned();
                let server_name = ServerName::try_from(sni.clone())
                    .map_err(|e| format!("TLS error: invalid SNI '{sni}': {e}"))?;
                let connector = TlsConnector::from(build_tls_client_config(true));
                let rem_tls = deadline.saturating_duration_since(Instant::now());
                let mut tls = tokio::time::timeout(rem_tls, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| "AI TLS 握手超时".to_owned())?
                    .map_err(|e| format!("TLS handshake error ({sni}): {e}"))?;
                tls.write_all(&wire)
                    .await
                    .map_err(|e| format!("write error: {e}"))?;
                tls.flush().await.map_err(|e| format!("flush error: {e}"))?;
                let mut reader = BufReader::new(tls);
                let raw_head =
                    read_header_block_cancellable(&mut reader, deadline, &mut cancel_rx).await?;
                let head = parse_stream_response_head(&raw_head)?;
                if matches!(head.status, 301 | 302 | 307 | 308)
                    && let Some(ref loc) = head.location
                {
                    current_url = resolve_redirect_url(&current_url, loc)?;
                    continue;
                }
                return stream_http_response_body(
                    &mut reader,
                    head.status,
                    head.content_type,
                    head.is_chunked,
                    head.content_length,
                    head.content_encoding,
                    deadline,
                    idle,
                    &mut cancel_rx,
                    tx,
                )
                .await;
            } else {
                let mut tcp = tcp;
                tcp.write_all(&wire)
                    .await
                    .map_err(|e| format!("write error: {e}"))?;
                tcp.flush().await.map_err(|e| format!("flush error: {e}"))?;
                let mut reader = BufReader::new(tcp);
                let raw_head =
                    read_header_block_cancellable(&mut reader, deadline, &mut cancel_rx).await?;
                let head = parse_stream_response_head(&raw_head)?;
                if matches!(head.status, 301 | 302 | 307 | 308)
                    && let Some(ref loc) = head.location
                {
                    current_url = resolve_redirect_url(&current_url, loc)?;
                    continue;
                }
                return stream_http_response_body(
                    &mut reader,
                    head.status,
                    head.content_type,
                    head.is_chunked,
                    head.content_length,
                    head.content_encoding,
                    deadline,
                    idle,
                    &mut cancel_rx,
                    tx,
                )
                .await;
            }
        }
        Err("AI 请求重定向次数过多".to_owned())
    }
    .await;

    stop_poller.store(true, Ordering::Release);
    result
}

async fn execute_http_spec_with_retries(
    spec: HttpRequestSpec,
    deadline: Instant,
    mut cancel_rx: watch::Receiver<bool>,
    state: &PluginStateStore,
) -> std::result::Result<CompletedHttpResponse, HttpFailure> {
    let max_attempts = spec.retries.saturating_add(1);
    let retry_delay = Duration::from_millis(spec.retry_delay_ms);
    let mut last_fail: Option<HttpFailure> = None;

    for attempt in 0..max_attempts {
        match execute_http_spec_inner(spec.clone(), deadline, cancel_rx.clone(), state).await {
            Ok(resp) => return Ok(resp),
            Err(fail) => {
                if fail.kind == HttpErrorKind::Cancelled || *cancel_rx.borrow() {
                    return Err(HttpFailure {
                        kind: HttpErrorKind::Cancelled,
                        message: "operation cancelled".to_owned(),
                        attempts: fail.attempts,
                    });
                }
                last_fail = Some(fail);
                if attempt + 1 >= max_attempts {
                    break;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem <= retry_delay {
                    break;
                }
                if !retry_delay.is_zero() {
                    tokio::select! {
                        biased;
                        () = async {
                            while !*cancel_rx.borrow_and_update() {
                                if cancel_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => return Err(HttpFailure {
                            kind: HttpErrorKind::Cancelled,
                            message: "operation cancelled".to_owned(),
                            attempts: last_fail.map(|f| f.attempts).unwrap_or_default(),
                        }),
                        () = tokio::time::sleep(retry_delay) => {}
                    }
                }
            }
        }
    }
    Err(last_fail.unwrap_or_else(|| HttpFailure::from_msg("request failed".to_owned(), Vec::new())))
}

async fn execute_http_spec_inner(
    spec: HttpRequestSpec,
    deadline: Instant,
    cancel_rx: watch::Receiver<bool>,
    state: &PluginStateStore,
) -> std::result::Result<CompletedHttpResponse, HttpFailure> {
    let overall_started = Instant::now();
    let rules = state.network_rules();
    let read_opts = ReadResponseOptions {
        max_body_bytes: spec.max_response_bytes,
        idle_timeout: spec.read_idle_timeout_ms.map(Duration::from_millis),
        lenient_framing: true,
    };
    let mut attempts: Vec<HttpAttemptRecord> = Vec::new();

    match spec.kind {
        HttpRequestKind::Raw {
            mut target,
            method,
            path,
            query,
            mut raw_wire,
            auto_content_length,
            auto_connection_close,
        } => {
            if auto_connection_close && !raw_wire_has_header(&raw_wire, "connection") {
                raw_wire = inject_header_into_raw_wire(&raw_wire, "Connection", "close");
            }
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
            let internal_token = state.plugin_internal_token();
            let send_res = send_plugin_http_wire_with_proxy_auto(
                &target,
                &raw_wire,
                &method,
                &spec.proxy,
                &rules,
                spec.bypass_host_overrides,
                spec.connect_host.as_deref(),
                spec.sni.as_deref(),
                !spec.insecure,
                deadline,
                read_opts,
                internal_token.as_deref(),
                cancel_rx.clone(),
                &mut attempts,
            )
            .await;

            let (raw_resp, duration_ms) = match send_res {
                Ok(v) => v,
                Err(fail)
                    if spec.fallback_plain_http
                        && target.scheme.eq_ignore_ascii_case("https")
                        && fail.kind == HttpErrorKind::TlsPlainHttp =>
                {
                    target.scheme = "http".to_owned();
                    send_plugin_http_wire_with_proxy_auto(
                        &target,
                        &raw_wire,
                        &method,
                        &spec.proxy,
                        &rules,
                        spec.bypass_host_overrides,
                        spec.connect_host.as_deref(),
                        spec.sni.as_deref(),
                        !spec.insecure,
                        deadline,
                        read_opts,
                        internal_token.as_deref(),
                        cancel_rx,
                        &mut attempts,
                    )
                    .await?
                }
                Err(fail) => return Err(fail),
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
                attempts,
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
                let mut target = TargetEndpoint {
                    scheme: url.scheme.clone(),
                    host: url.host.clone(),
                    port: url.port,
                };
                let internal_token = state.plugin_internal_token();
                let internal_hdr_token = if matches!(spec.proxy, ProxySpec::LocalInternal(_)) {
                    Some(internal_token.as_deref().unwrap_or("1"))
                } else {
                    None
                };
                let mut wire = build_structured_wire(
                    &url,
                    &method,
                    &headers,
                    &body,
                    auto_content_length,
                    false,
                    internal_hdr_token,
                );
                let send_res = send_plugin_http_wire_with_proxy_auto(
                    &target,
                    &wire,
                    &method,
                    &spec.proxy,
                    &rules,
                    spec.bypass_host_overrides,
                    active_connect_host.as_deref(),
                    active_sni.as_deref(),
                    !spec.insecure,
                    deadline,
                    read_opts,
                    internal_token.as_deref(),
                    cancel_rx.clone(),
                    &mut attempts,
                )
                .await;

                let (raw_resp, hop_ms) = match send_res {
                    Ok(v) => v,
                    Err(fail)
                        if spec.fallback_plain_http
                            && target.scheme.eq_ignore_ascii_case("https")
                            && fail.kind == HttpErrorKind::TlsPlainHttp =>
                    {
                        url.scheme = "http".to_owned();
                        target.scheme = "http".to_owned();
                        wire = build_structured_wire(
                            &url,
                            &method,
                            &headers,
                            &body,
                            auto_content_length,
                            false,
                            internal_hdr_token,
                        );
                        send_plugin_http_wire_with_proxy_auto(
                            &target,
                            &wire,
                            &method,
                            &spec.proxy,
                            &rules,
                            spec.bypass_host_overrides,
                            active_connect_host.as_deref(),
                            active_sni.as_deref(),
                            !spec.insecure,
                            deadline,
                            read_opts,
                            internal_token.as_deref(),
                            cancel_rx.clone(),
                            &mut attempts,
                        )
                        .await?
                    }
                    Err(fail) => return Err(fail),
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

                let resp_headers = extract_headers_from_raw_head(&raw_resp.raw_head);
                let location = if spec.follow_redirects
                    && hop < spec.max_redirects
                    && matches!(raw_resp.status_code, 301 | 302 | 303 | 307 | 308)
                {
                    resp_headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                        .map(|(_, v)| v.clone())
                } else {
                    None
                };

                if let Some(loc) = location {
                    let set_cookies: Vec<String> = resp_headers
                        .iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
                        .map(|(_, v)| v.clone())
                        .collect();
                    redirects.push(RedirectHop {
                        status: raw_resp.status_code,
                        location: loc.clone(),
                        set_cookies,
                    });
                    let next_url = resolve_redirect_url(&url, &loc)
                        .map_err(|e| HttpFailure::from_msg(e, attempts.clone()))?;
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
                                && !k.eq_ignore_ascii_case("transfer-encoding")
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
                    attempts,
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
    attempts: Vec<HttpAttemptRecord>,
) -> CompletedHttpResponse {
    let headers_list = extract_headers_from_raw_head(&raw.raw_head);
    let (http_version, status_text) = parse_status_line(&raw.raw_head);

    let body_bytes = if decompress
        && let Some(enc) = raw.content_encoding.as_deref()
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
        reached: (100..=599).contains(&raw.status_code),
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
        error_detail: None,
        attempts,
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
    let parsed_head = parse_response_head_lenient(&raw_resp.raw_head, method).ok();
    let mime_type = parsed_head
        .as_ref()
        .and_then(|h| h.framing.content_type.as_deref())
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let content_encoding = raw_resp.content_encoding.clone();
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

fn attempts_to_js<'js>(
    ctx: &Ctx<'js>,
    attempts: &[HttpAttemptRecord],
) -> Result<Array<'js>> {
    let arr = Array::new(ctx.clone())?;
    for (i, att) in attempts.iter().enumerate() {
        let a = Object::new(ctx.clone())?;
        a.set("scheme", att.scheme.as_str())?;
        a.set("proxy", att.proxy.as_str())?;
        a.set("ok", att.ok)?;
        match att.status {
            Some(st) => a.set("status", i32::from(st))?,
            None => a.set("status", Value::new_null(ctx.clone()))?,
        }
        a.set("durationMs", att.duration_ms as f64)?;
        match att.error_kind {
            Some(k) => a.set("errorKind", k.as_str())?,
            None => a.set("errorKind", Value::new_null(ctx.clone()))?,
        }
        match &att.error {
            Some(e) => a.set("error", e.as_str())?,
            None => a.set("error", Value::new_null(ctx.clone()))?,
        }
        arr.set(i, a)?;
    }
    Ok(arr)
}

fn completed_response_to_js<'js>(
    ctx: &Ctx<'js>,
    resp: &CompletedHttpResponse,
) -> Result<Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("ok", resp.ok)?;
    obj.set("reached", resp.reached)?;
    obj.set("status", i32::from(resp.status))?;
    obj.set("statusClass", status_class_for(resp.status, resp.error.is_some()))?;
    obj.set("statusText", resp.status_text.as_str())?;
    obj.set("httpVersion", resp.http_version.as_str())?;
    obj.set("url", resp.url.as_str())?;

    let headers_obj = Object::new(ctx.clone())?;
    let mut grouped: HashMap<String, (String, Vec<String>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let headers_list = Array::new(ctx.clone())?;
    for (i, (k, v)) in resp.headers_list.iter().enumerate() {
        let pair = Array::new(ctx.clone())?;
        pair.set(0, k.as_str())?;
        pair.set(1, v.as_str())?;
        headers_list.set(i, pair)?;
        let low = k.to_ascii_lowercase();
        if let Some((_, vals)) = grouped.get_mut(&low) {
            vals.push(v.clone());
        } else {
            order.push(low.clone());
            grouped.insert(low, (k.clone(), vec![v.clone()]));
        }
    }
    for low in order {
        if let Some((canonical_key, vals)) = grouped.get(&low) {
            if vals.len() == 1 {
                headers_obj.set(canonical_key.as_str(), vals[0].as_str())?;
            } else {
                let arr = Array::new(ctx.clone())?;
                for (i, v) in vals.iter().enumerate() {
                    arr.set(i, v.as_str())?;
                }
                headers_obj.set(canonical_key.as_str(), arr)?;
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
        let sc = Array::new(ctx.clone())?;
        for (j, c) in hop.set_cookies.iter().enumerate() {
            sc.set(j, c.as_str())?;
        }
        h.set("setCookies", sc)?;
        redirects.set(i, h)?;
    }
    obj.set("redirects", redirects)?;
    obj.set("truncated", resp.truncated)?;
    obj.set("attempts", attempts_to_js(ctx, &resp.attempts)?)?;
    match &resp.error {
        Some(err) => obj.set("error", err.as_str())?,
        None => obj.set("error", Value::new_null(ctx.clone()))?,
    }
    match &resp.error_detail {
        Some(detail) => {
            let d = Object::new(ctx.clone())?;
            d.set("kind", detail.kind.as_str())?;
            d.set("message", detail.message.as_str())?;
            if !detail.attempts.is_empty() {
                d.set("attempts", attempts_to_js(ctx, &detail.attempts)?)?;
            }
            obj.set("errorDetail", d)?;
        }
        None => obj.set("errorDetail", Value::new_null(ctx.clone()))?,
    }
    if let Ok(proto_val) = ctx.globals().get::<_, Value>("__floatsuite_http_resp_proto")
        && let Some(proto_obj) = proto_val.as_object()
    {
        let _ = obj.set_prototype(Some(proto_obj));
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

fn format_http_timeout_error(
    raw_err: String,
    clamped_by_hook: bool,
    hook_kind: HookKind,
    requested_ms: u64,
    effective_ms: u128,
) -> String {
    if clamped_by_hook && raw_err.contains("timed out") {
        let hook_label = match hook_kind {
            HookKind::Request | HookKind::Response | HookKind::WsMessage => {
                "onRequest/onResponse/onWsMessage 200ms"
            }
            HookKind::Action | HookKind::Event | HookKind::Lifecycle => {
                "onAction/onEvent/lifecycle 30s"
            }
            HookKind::Task => "onTask",
            HookKind::Render => "render 500ms",
            HookKind::Search => "onSearch 250ms",
            HookKind::Load => "load 1000ms",
        };
        format!(
            "hook deadline exceeded after {effective_ms}ms ({hook_label} budget clamped request timeoutMs={requested_ms}ms; use floatsuite.task.spawn() for active/slow network requests)"
        )
    } else {
        raw_err
    }
}

fn run_single_http<'js>(
    ctx: &Ctx<'js>,
    spec: HttpRequestSpec,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> Result<Value<'js>> {
    let throw_on_error = spec.throw_on_error;
    let display_url = spec_display_url(&spec);
    let requested_ms = spec.timeout_ms;
    let started = Instant::now();

    let (effective_timeout, clamped_by_hook, hook_kind) =
        match inv.remaining_timeout_detailed(requested_ms) {
            Ok(v) => v,
            Err(e) => {
                if !throw_on_error {
                    let resp = CompletedHttpResponse::from_error(display_url, e, 0);
                    return completed_response_to_js(ctx, &resp);
                }
                return Err(throw_err(ctx, e));
            }
        };
    if state.is_dry_run() {
        let resp = CompletedHttpResponse::dry_run_for_spec(&spec, state);
        return completed_response_to_js(ctx, &resp);
    }
    let cancel = inv.cancel_flag();
    let res = shared_tokio_runtime()
        .block_on(execute_http_spec(spec, effective_timeout, cancel, state.clone()))
        .map_err(|mut fail| {
            fail.message = format_http_timeout_error(
                fail.message,
                clamped_by_hook,
                hook_kind,
                requested_ms,
                effective_timeout.as_millis(),
            );
            fail.kind = classify_http_error(&fail.message);
            fail
        });
    match res {
        Ok(resp) => completed_response_to_js(ctx, &resp),
        Err(fail) => {
            if !throw_on_error {
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let resp = CompletedHttpResponse::from_failure(display_url, fail, elapsed);
                return completed_response_to_js(ctx, &resp);
            }
            Err(throw_err(ctx, fail.message))
        }
    }
}

fn merge_batch_item_with_defaults<'js>(
    ctx: &Ctx<'js>,
    item: Value<'js>,
    defaults: Option<&Object<'js>>,
) -> Result<Value<'js>> {
    let Some(def) = defaults else {
        return Ok(item);
    };
    let out = Object::new(ctx.clone())?;
    for prop in def.props::<String, Value<'js>>() {
        let (k, v) = prop?;
        if k != "baseUrl" && !v.is_undefined() {
            out.set(k, v)?;
        }
    }
    let base_url = opt_string(def, "baseUrl")?.unwrap_or_default();

    let item_obj = if let Some(s) = item.as_string() {
        let o = Object::new(ctx.clone())?;
        o.set("url", s.to_string()?)?;
        o
    } else if let Some(o) = item.as_object() {
        o.clone()
    } else {
        return Ok(item);
    };

    for prop in item_obj.props::<String, Value<'js>>() {
        let (k, v) = prop?;
        if v.is_undefined() {
            continue;
        }
        if k == "headers" {
            let merged_h = Object::new(ctx.clone())?;
            if let Ok(dh) = def.get::<_, Value>("headers")
                && let Some(dho) = dh.as_object()
            {
                for hp in dho.props::<String, Value<'js>>() {
                    let (hk, hv) = hp?;
                    if !hv.is_undefined() && !hv.is_null() {
                        merged_h.set(hk, hv)?;
                    }
                }
            }
            if let Some(iho) = v.as_object() {
                for hp in iho.props::<String, Value<'js>>() {
                    let (hk, hv) = hp?;
                    if hv.is_undefined() || hv.is_null() {
                        // Remove case-insensitive matching default header
                        let low = hk.to_ascii_lowercase();
                        let existing_keys: Vec<String> = merged_h
                            .props::<String, Value>()
                            .filter_map(|p| p.ok().map(|(ek, _)| ek))
                            .filter(|ek| ek.to_ascii_lowercase() == low)
                            .collect();
                        for ek in existing_keys {
                            let _ = merged_h.remove(ek);
                        }
                    } else {
                        let low = hk.to_ascii_lowercase();
                        let existing_keys: Vec<String> = merged_h
                            .props::<String, Value>()
                            .filter_map(|p| p.ok().map(|(ek, _)| ek))
                            .filter(|ek| ek.to_ascii_lowercase() == low && ek != &hk)
                            .collect();
                        for ek in existing_keys {
                            let _ = merged_h.remove(ek);
                        }
                        merged_h.set(hk, hv)?;
                    }
                }
            }
            out.set("headers", merged_h)?;
        } else if k == "cookies" {
            let merged_c = Object::new(ctx.clone())?;
            if let Ok(dc) = def.get::<_, Value>("cookies")
                && let Some(dco) = dc.as_object()
            {
                for cp in dco.props::<String, Value<'js>>() {
                    let (ck, cv) = cp?;
                    if !cv.is_undefined() && !cv.is_null() {
                        merged_c.set(ck, cv)?;
                    }
                }
            }
            if let Some(ico) = v.as_object() {
                for cp in ico.props::<String, Value<'js>>() {
                    let (ck, cv) = cp?;
                    if !cv.is_undefined() && !cv.is_null() {
                        merged_c.set(ck, cv)?;
                    }
                }
            }
            out.set("cookies", merged_c)?;
        } else {
            out.set(k, v)?;
        }
    }

    if !base_url.is_empty()
        && let Some(u) = opt_string(&out, "url")?
        && !u.starts_with("http://")
        && !u.starts_with("https://")
        && !u.starts_with("HTTP://")
        && !u.starts_with("HTTPS://")
    {
        let b = base_url.trim_end_matches('/');
        let joined = if u.starts_with('?') {
            format!("{b}/{u}")
        } else if u.starts_with('/') {
            format!("{b}{u}")
        } else {
            format!("{b}/{u}")
        };
        out.set("url", joined)?;
    }

    Ok(out.into_value())
}

fn build_http_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let http = Object::new(ctx.clone())?;

    // fs.http.request(opts) & fs.http.tryRequest(opts)
    for (fn_name, default_throw) in [("request", true), ("tryRequest", false)] {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            fn_name,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render(&format!("fs.http.{fn_name}"))
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = inv.get();
                let spec = parse_request_spec(
                    &ctx,
                    val,
                    None,
                    DEFAULT_HTTP_TIMEOUT_MS,
                    false,
                    default_throw,
                    &pid,
                    &state,
                )?;
                run_single_http(&ctx, spec, &inv, &state)
            })?,
        )?;
    }

    // fs.http.raw(opts) & fs.http.tryRaw(opts)
    for (fn_name, default_throw) in [("raw", true), ("tryRaw", false)] {
        let inv = inv.clone();
        let state = state.clone();
        http.set(
            fn_name,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, val: Value<'js>| -> Result<Value<'js>> {
                inv.ensure_not_render(&format!("fs.http.{fn_name}"))
                    .map_err(|e| throw_err(&ctx, e))?;
                let pid = inv.get();
                let spec = parse_request_spec(
                    &ctx,
                    val,
                    None,
                    DEFAULT_HTTP_TIMEOUT_MS,
                    false,
                    default_throw,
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

    // Method shortcuts: get/head/delete/options & tryGet/tryHead/tryDelete/tryOptions (url, opts?)
    for (name, method, default_throw) in [
        ("get", "GET", true),
        ("head", "HEAD", true),
        ("delete", "DELETE", true),
        ("options", "OPTIONS", true),
        ("tryGet", "GET", false),
        ("tryHead", "HEAD", false),
        ("tryDelete", "DELETE", false),
        ("tryOptions", "OPTIONS", false),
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
                        default_throw,
                        &pid,
                        &state,
                    )?;
                    run_single_http(&ctx, spec, &inv, &state)
                },
            )?,
        )?;
    }

    // Body method shortcuts: post/put/patch & tryPost/tryPut/tryPatch (url, body?, opts?)
    for (name, method, default_throw) in [
        ("post", "POST", true),
        ("put", "PUT", true),
        ("patch", "PATCH", true),
        ("tryPost", "POST", false),
        ("tryPut", "PUT", false),
        ("tryPatch", "PATCH", false),
    ] {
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
                        default_throw,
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
                    let defaults_obj: Option<Object<'_>> = match &opts_obj {
                        Some(o) => {
                            let v: Value = o.get("defaults")?;
                            v.as_object().cloned()
                        }
                        None => None,
                    };
                    let max_batch_concurrency = state
                        .runtime_config()
                        .max_batch_concurrency
                        .clamp(1, 512) as u64;
                    let concurrency = opts_obj
                        .as_ref()
                        .map(|o| opt_u64(o, "concurrency", DEFAULT_BATCH_CONCURRENCY as u64))
                        .transpose()?
                        .unwrap_or(DEFAULT_BATCH_CONCURRENCY as u64)
                        .clamp(1, max_batch_concurrency) as usize;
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
                        .map(|o| {
                            let v1: Value = o.get("recordToHistory")?;
                            if let Some(b) = v1.as_bool() {
                                Ok(b)
                            } else {
                                opt_bool(o, "recordHistory", false)
                            }
                        })
                        .transpose()?
                        .unwrap_or(false);
                    let on_result: Option<Function<'_>> = match &opts_obj {
                        Some(o) => {
                            let v: Value = o.get("onResult")?;
                            v.as_function().cloned()
                        }
                        None => None,
                    };
                    let on_progress: Option<Function<'_>> = match &opts_obj {
                        Some(o) => {
                            let v: Value = o.get("onProgress")?;
                            v.as_function().cloned()
                        }
                        None => None,
                    };
                    let task_progress_fn: Option<Function<'_>> = match &opts_obj {
                        Some(o) => {
                            let tv: Value = o.get("task")?;
                            tv.as_object().and_then(|to| {
                                to.get::<_, Value>("progress")
                                    .ok()
                                    .and_then(|f| f.as_function().cloned())
                            })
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
                        let raw_item: Value = reqs_arr.get(idx)?;
                        let merged_item =
                            merge_batch_item_with_defaults(&ctx, raw_item, defaults_obj.as_ref())?;
                        specs.push(parse_request_spec(
                            &ctx,
                            merged_item,
                            None,
                            default_timeout_ms,
                            default_record_history,
                            false,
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
                                CompletedHttpResponse::dry_run_for_spec(&spec, &state)
                            };
                            let js_resp = completed_response_to_js(&ctx, &resp)?;
                            let done_n = idx + 1;
                            if !stopped {
                                if let Some(cb) = &on_result {
                                    let _: Value = cb.call((js_resp.clone(), idx as i32))?;
                                }
                                if let Some(cb) = &on_progress {
                                    let _: Value =
                                        cb.call((done_n as i32, total as i32, js_resp.clone()))?;
                                }
                                if let Some(tp) = &task_progress_fn {
                                    let msg = format!("{done_n}/{total}");
                                    let _: Value = tp.call((done_n as f64, total as f64, msg))?;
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

                    // Single shared cancel/deadline watcher for the entire batch.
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
                                let item_resp = match execute_http_spec_with_retries(
                                    spec,
                                    item_deadline,
                                    item_cancel_rx,
                                    &st,
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(fail) => {
                                        let ms = u64::try_from(started.elapsed().as_millis())
                                            .unwrap_or(u64::MAX);
                                        if bc.load(Ordering::Acquire)
                                            || hc.load(Ordering::Acquire)
                                        {
                                            CompletedHttpResponse::from_error(
                                                url_copy,
                                                "cancelled".to_owned(),
                                                ms,
                                            )
                                        } else {
                                            CompletedHttpResponse::from_failure(url_copy, fail, ms)
                                        }
                                    }
                                };
                                let _ = tx_item.send((idx, item_resp));
                            });
                        }
                        while set.join_next().await.is_some() {}
                    });

                    let mut js_results: Vec<Option<Value<'js>>> = vec![None; total];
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
                                // Convert each completed response to JS once, reusing the same
                                // JS object for callbacks and the final returned array while
                                // dropping the Rust buffer immediately.
                                let js_resp = completed_response_to_js(&ctx, &resp)?;
                                drop(resp);
                                let mut triggered_stop = matched_rust;
                                if let Some(cb) = &on_result
                                    && !batch_cancel.load(Ordering::Acquire)
                                {
                                    let _: Value = cb.call((js_resp.clone(), idx as i32))?;
                                }
                                if let Some(cb) = &on_progress
                                    && !batch_cancel.load(Ordering::Acquire)
                                {
                                    let _: Value = cb.call((
                                        received as i32,
                                        total as i32,
                                        js_resp.clone(),
                                    ))?;
                                }
                                if let Some(pred) = &stop_fn
                                    && !batch_cancel.load(Ordering::Acquire)
                                {
                                    let m: Value = pred.call((js_resp.clone(), idx as i32))?;
                                    if is_truthy(&m) {
                                        triggered_stop = true;
                                    }
                                }
                                if let Some(tp) = &task_progress_fn
                                    && !batch_cancel.load(Ordering::Acquire)
                                {
                                    let msg = format!("{received}/{total}");
                                    let _: Value =
                                        tp.call((received as f64, total as f64, msg))?;
                                }
                                js_results[idx] = Some(js_resp);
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
                    for (idx, slot) in js_results.into_iter().enumerate() {
                        let js_item = match slot {
                            Some(v) => v,
                            None => completed_response_to_js(
                                &ctx,
                                &CompletedHttpResponse::from_error(
                                    urls_for_cancelled[idx].clone(),
                                    "cancelled".to_owned(),
                                    0,
                                ),
                            )?,
                        };
                        out.set(idx, js_item)?;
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
                    let deadline = tokio::time::Instant::now() + eff_timeout;
                    let bind_addr = if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
                        "[::]:0"
                    } else {
                        "0.0.0.0:0"
                    };
                    let sock = UdpSocket::bind(bind_addr)
                        .await
                        .map_err(|e| format!("UDP bind failed: {e}"))?;
                    let io_fut = async {
                        sock.connect((host.as_str(), port))
                            .await
                            .map_err(|e| format!("UDP connect failed: {e}"))?;
                        sock.send(&data)
                            .await
                            .map_err(|e| format!("UDP send failed: {e}"))?;
                        let mut received = Vec::new();
                        if wait_response {
                            let mut buf = vec![0u8; max_bytes];
                            if let Ok(Ok(n)) =
                                tokio::time::timeout_at(deadline, sock.recv(&mut buf)).await
                            {
                                received.extend_from_slice(&buf[..n]);
                            }
                        }
                        Ok::<Vec<u8>, String>(received)
                    };
                    let received = tokio::select! {
                        biased;
                        () = async {
                            while !*cancel_rx.borrow_and_update() {
                                if cancel_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => return Err("operation cancelled".to_owned()),
                        timed = tokio::time::timeout_at(deadline, io_fut) => match timed {
                            Ok(res) => res?,
                            Err(_) => return Err("UDP operation timed out".to_owned()),
                        }
                    };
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
        reached: res.reached,
        status: res.status,
        statusClass: res.statusClass,
        statusText: res.statusText,
        url: res.url,
        headers: new HeadersShim(res.headersList),
        redirected: Array.isArray(res.redirects) && res.redirects.length > 0,
        attempts: res.attempts,
        error: res.error,
        errorDetail: res.errorDetail,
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

fn downstream_rule_to_js<'js>(
    ctx: &Ctx<'js>,
    rule: &DownstreamProxyRule,
    is_default: bool,
) -> Result<Object<'js>> {
    let out = Object::new(ctx.clone())?;
    out.set("name", rule.name.clone())?;
    out.set("enabled", rule.enabled)?;
    out.set("isDefault", is_default)?;
    out.set("kind", rule.kind.scheme())?;
    out.set("host", rule.host.clone())?;
    out.set("port", i32::from(rule.port))?;
    out.set("url", rule.proxy_url())?;
    out.set("displayAddr", rule.display_addr())?;
    out.set("username", rule.username.clone())?;
    out.set("password", rule.password.clone())?;
    out.set("note", rule.note.clone())?;
    Ok(out)
}

struct DownstreamForwardOpts {
    timeout_ms: u64,
    follow_redirects: bool,
    insecure: bool,
    record_to_history: bool,
}

fn build_downstream_forward_spec<'js>(
    ctx: &Ctx<'js>,
    req_val: Value<'js>,
    proxy: ExternalProxy,
    opts: &DownstreamForwardOpts,
    plugin_id: &str,
    state: &PluginStateStore,
) -> Result<HttpRequestSpec> {
    let DownstreamForwardOpts {
        timeout_ms,
        follow_redirects,
        insecure,
        record_to_history,
    } = *opts;
    // Support: URL string, raw HTTP object `{ raw, scheme?, host?, port? }`,
    // history entry `{ scheme, host, port, request: { ... } }`,
    // hook/action `req` `{ scheme, host, port, method, path, query, headers, body / bodyBytes }`,
    // or standard `{ url, method?, headers?, params?, cookies?, json?, form?, body? }`.
    if req_val.is_string() {
        let mut spec = parse_request_spec(
            ctx,
            req_val,
            Some("GET"),
            timeout_ms,
            record_to_history,
            false,
            plugin_id,
            state,
        )?;
        spec.proxy = ProxySpec::External(proxy);
        spec.timeout_ms = timeout_ms;
        spec.follow_redirects = follow_redirects;
        spec.insecure = insecure;
        spec.record_to_history = record_to_history;
        spec.throw_on_error = false;
        return Ok(spec);
    }

    let Some(outer) = req_val.as_object() else {
        return Err(throw_err(
            ctx,
            "fs.downstream.forward expects a request object, history entry, or URL string",
        ));
    };

    // Unwrap history entry `{ request: { ... } }` if present.
    let nested_req: Value = outer.get("request")?;
    let (req_obj, outer_scheme, outer_host, outer_port) = if let Some(inner) = nested_req.as_object()
    {
        (
            inner.clone(),
            opt_string(outer, "scheme")?,
            opt_string(outer, "host")?,
            opt_u64(outer, "port", 0)?,
        )
    } else {
        (outer.clone(), None, None, 0)
    };

    let raw_val: Value = req_obj.get("raw")?;
    if !raw_val.is_undefined() && !raw_val.is_null() {
        let raw_wire = value_to_bytes(ctx, raw_val)?;
        let scheme = opt_string(&req_obj, "scheme")?
            .or(outer_scheme)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http".to_owned())
            .to_ascii_lowercase();
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let host = opt_string(&req_obj, "host")?
            .or(outer_host)
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| throw_err(ctx, "fs.downstream.forward raw request requires 'host'"))?;
        let port = {
            let pv: Value = req_obj.get("port")?;
            if !pv.is_undefined() && !pv.is_null() {
                parse_valid_port(ctx, &req_obj, Some(default_port), "fs.downstream.forward")?
            } else if outer_port > 0 && outer_port <= 65535 {
                outer_port as u16
            } else {
                default_port
            }
        };
        let (method, path, query) = extract_raw_request_line_meta(&raw_wire);
        let auto_cl = opt_bool(&req_obj, "autoContentLength", false)?;
        let history_tags = parse_history_tags(&req_obj, plugin_id)?;
        return Ok(HttpRequestSpec {
            kind: HttpRequestKind::Raw {
                target: TargetEndpoint { scheme, host, port },
                method,
                path,
                query,
                raw_wire,
                auto_content_length: auto_cl,
                auto_connection_close: true,
            },
            timeout_ms,
            read_idle_timeout_ms: Some(DEFAULT_HTTP_READ_IDLE_TIMEOUT_MS),
            follow_redirects: false,
            max_redirects: 0,
            insecure,
            sni: None,
            connect_host: None,
            record_to_history,
            history_tags,
            proxy: ProxySpec::External(proxy),
            fallback_plain_http: false,
            bypass_host_overrides: false,
            decompress: true,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            retries: 0,
            retry_delay_ms: DEFAULT_HTTP_RETRY_DELAY_MS,
            throw_on_error: false,
        });
    }

    // If structured host/scheme/path/query fields are present (e.g. hook `req` or history item),
    // read them cleanly without double-merging non-enumerable `params`/`cookies` getters.
    let explicit_host = opt_string(&req_obj, "host")?.or(outer_host);
    if let Some(host) = explicit_host.filter(|h| !h.trim().is_empty()) {
        let scheme = opt_string(&req_obj, "scheme")?
            .or(outer_scheme)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http".to_owned())
            .to_ascii_lowercase();
        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let port = {
            let pv: Value = req_obj.get("port")?;
            if !pv.is_undefined() && !pv.is_null() {
                parse_valid_port(ctx, &req_obj, Some(default_port), "fs.downstream.forward")?
            } else if outer_port > 0 && outer_port <= 65535 {
                outer_port as u16
            } else {
                default_port
            }
        };
        let path = opt_string(&req_obj, "path")?
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/".to_owned());
        let query = opt_string(&req_obj, "query")?.unwrap_or_default();
        let method = opt_string(&req_obj, "method")?
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "GET".to_owned())
            .to_ascii_uppercase();
        let headers = parse_headers_from_js(ctx, req_obj.get("headers")?)?;
        let auto_content_length = opt_bool(&req_obj, "autoContentLength", true)?;
        let body_bytes_val: Value = req_obj.get("bodyBytes")?;
        let body_val: Value = req_obj.get("body")?;
        let body = if !body_bytes_val.is_undefined() && !body_bytes_val.is_null() {
            value_to_bytes(ctx, body_bytes_val)?
        } else if !body_val.is_undefined() && !body_val.is_null() {
            value_to_bytes(ctx, body_val)?
        } else {
            Vec::new()
        };
        let history_tags = parse_history_tags(&req_obj, plugin_id)?;
        return Ok(HttpRequestSpec {
            kind: HttpRequestKind::Structured {
                url: ParsedUrl {
                    scheme,
                    host,
                    port,
                    path,
                    query,
                },
                method,
                headers,
                body,
                auto_content_length,
            },
            timeout_ms,
            read_idle_timeout_ms: Some(DEFAULT_HTTP_READ_IDLE_TIMEOUT_MS),
            follow_redirects,
            max_redirects: if follow_redirects { 5 } else { 0 },
            insecure,
            sni: None,
            connect_host: None,
            record_to_history,
            history_tags,
            proxy: ProxySpec::External(proxy),
            fallback_plain_http: false,
            bypass_host_overrides: false,
            decompress: true,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            retries: 0,
            retry_delay_ms: DEFAULT_HTTP_RETRY_DELAY_MS,
            throw_on_error: false,
        });
    }

    // Fallback to standard URL-based request spec (`{ url, method?, headers?, params?, json?, ... }`).
    let mut spec = parse_request_spec(
        ctx,
        req_obj.into_value(),
        Some("GET"),
        timeout_ms,
        record_to_history,
        false,
        plugin_id,
        state,
    )?;
    spec.proxy = ProxySpec::External(proxy);
    spec.timeout_ms = timeout_ms;
    spec.follow_redirects = follow_redirects;
    spec.insecure = insecure;
    spec.record_to_history = record_to_history;
    spec.throw_on_error = false;
    Ok(spec)
}

fn build_downstream_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let ds = Object::new(ctx.clone())?;

    // fs.downstream.list() -> Array<DownstreamInfo> (read-only, allowed in render)
    {
        let state = state.clone();
        ds.set(
            "list",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let rules = state.network_rules();
                let arr = Array::new(ctx.clone())?;
                for (idx, rule) in rules.downstreams.iter().enumerate() {
                    let is_def = rules.is_default_downstream(&rule.name);
                    arr.set(idx, downstream_rule_to_js(&ctx, rule, is_def)?)?;
                }
                Ok(arr.into_value())
            })?,
        )?;
    }

    // fs.downstream.default() -> DownstreamInfo | null (read-only, allowed in render)
    {
        let state = state.clone();
        ds.set(
            "default",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let rules = state.network_rules();
                match rules.resolve_default_downstream() {
                    Some(rule) => Ok(downstream_rule_to_js(&ctx, rule, true)?.into_value()),
                    None => Ok(Value::new_null(ctx)),
                }
            })?,
        )?;
    }

    // fs.downstream.get(name) -> DownstreamInfo | null (read-only, allowed in render)
    {
        let state = state.clone();
        ds.set(
            "get",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, name: String| -> Result<Value<'js>> {
                    let rules = state.network_rules();
                    match rules.find_downstream(&name) {
                        Some(rule) => {
                            let is_def = rules.is_default_downstream(&rule.name);
                            Ok(downstream_rule_to_js(&ctx, rule, is_def)?.into_value())
                        }
                        None => Ok(Value::new_null(ctx)),
                    }
                },
            )?,
        )?;
    }

    // fs.downstream.forward(req, nameOrOpts?) -> { ok, forwarded, downstream, proxyUrl, url, status, statusText, durationMs, error }
    {
        let inv = inv.clone();
        let state = state.clone();
        ds.set(
            "forward",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      req_val: Value<'js>,
                      name_or_opts: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    inv.ensure_not_render("fs.downstream.forward")
                        .map_err(|e| throw_err(&ctx, e))?;

                    let mut target_name: Option<String> = None;
                    let mut timeout_ms: u64 = 20_000;
                    let mut follow_redirects = false;
                    let mut insecure = true;
                    let mut record_to_history = false;

                    if let Some(opt_v) = name_or_opts.0
                        && !opt_v.is_undefined()
                        && !opt_v.is_null()
                    {
                        if let Some(s) = opt_v.as_string() {
                            let trimmed = s.to_string()?.trim().to_owned();
                            if !trimmed.is_empty() {
                                target_name = Some(trimmed);
                            }
                        } else if let Some(o) = opt_v.as_object() {
                            if let Some(n) = opt_string(o, "name")?
                                .or(opt_string(o, "downstream")?)
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                            {
                                target_name = Some(n);
                            }
                            timeout_ms =
                                opt_u64(o, "timeoutMs", 20_000)?.clamp(50, MAX_HTTP_TIMEOUT_MS);
                            follow_redirects = opt_bool(o, "followRedirects", false)?;
                            insecure = opt_bool(o, "insecure", true)?;
                            record_to_history = {
                                let v1: Value = o.get("recordToHistory")?;
                                if let Some(b) = v1.as_bool() {
                                    b
                                } else {
                                    opt_bool(o, "recordHistory", false)?
                                }
                            };
                        } else {
                            return Err(throw_err(
                                &ctx,
                                "fs.downstream.forward second argument must be a downstream name string or options object",
                            ));
                        }
                    }

                    let rules = state.network_rules();
                    let resolved = match target_name.as_deref() {
                        Some(name) => rules.resolve_downstream(Some(name)).cloned(),
                        None => rules.resolve_default_downstream().cloned(),
                    };
                    let Some(rule) = resolved else {
                        let out = Object::new(ctx.clone())?;
                        out.set("ok", false)?;
                        out.set("forwarded", false)?;
                        match target_name.as_deref() {
                            Some(n) => out.set("downstream", n)?,
                            None => out.set("downstream", Value::new_null(ctx.clone()))?,
                        }
                        out.set("proxyUrl", Value::new_null(ctx.clone()))?;
                        out.set("url", Value::new_null(ctx.clone()))?;
                        out.set("status", 0)?;
                        out.set("statusText", "")?;
                        out.set("durationMs", 0)?;
                        out.set(
                            "error",
                            resolve_downstream_proxy_error(&rules, target_name.as_deref()),
                        )?;
                        return Ok(out.into_value());
                    };

                    let pid = inv.get();
                    let proxy = downstream_rule_to_external_proxy(&rule);
                    let forward_opts = DownstreamForwardOpts {
                        timeout_ms,
                        follow_redirects,
                        insecure,
                        record_to_history,
                    };
                    let spec = build_downstream_forward_spec(
                        &ctx,
                        req_val,
                        proxy,
                        &forward_opts,
                        &pid,
                        &state,
                    )?;
                    let display_url = spec_display_url(&spec);
                    let requested_ms = spec.timeout_ms;
                    let started = Instant::now();

                    let (effective_timeout, clamped_by_hook, hook_kind) =
                        match inv.remaining_timeout_detailed(requested_ms) {
                            Ok(v) => v,
                            Err(e) => {
                                let out = Object::new(ctx.clone())?;
                                out.set("ok", false)?;
                                out.set("forwarded", false)?;
                                out.set("downstream", rule.name.as_str())?;
                                out.set("proxyUrl", rule.proxy_url())?;
                                out.set("url", display_url)?;
                                out.set("status", 0)?;
                                out.set("statusText", "")?;
                                out.set("durationMs", 0)?;
                                out.set("error", e)?;
                                return Ok(out.into_value());
                            }
                        };

                    if state.is_dry_run() {
                        let out = Object::new(ctx.clone())?;
                        out.set("ok", true)?;
                        out.set("forwarded", true)?;
                        out.set("dryRun", true)?;
                        out.set("downstream", rule.name.as_str())?;
                        out.set("proxyUrl", rule.proxy_url())?;
                        out.set("url", display_url)?;
                        out.set("status", 200)?;
                        out.set("statusText", "OK")?;
                        out.set("durationMs", 0)?;
                        out.set("error", Value::new_null(ctx.clone()))?;
                        return Ok(out.into_value());
                    }

                    let cancel = inv.cancel_flag();
                    let res = shared_tokio_runtime()
                        .block_on(execute_http_spec(
                            spec,
                            effective_timeout,
                            cancel,
                            state.clone(),
                        ))
                        .map_err(|mut fail| {
                            fail.message = format_http_timeout_error(
                                fail.message,
                                clamped_by_hook,
                                hook_kind,
                                requested_ms,
                                effective_timeout.as_millis(),
                            );
                            fail
                        });

                    let out = Object::new(ctx.clone())?;
                    out.set("downstream", rule.name.as_str())?;
                    out.set("proxyUrl", rule.proxy_url())?;
                    match res {
                        Ok(resp) => {
                            out.set("ok", resp.ok)?;
                            out.set("forwarded", true)?;
                            out.set("url", resp.url)?;
                            out.set("status", i32::from(resp.status))?;
                            out.set("statusText", resp.status_text)?;
                            out.set("durationMs", resp.duration_ms as f64)?;
                            out.set("error", Value::new_null(ctx.clone()))?;
                        }
                        Err(fail) => {
                            let elapsed =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            out.set("ok", false)?;
                            out.set("forwarded", false)?;
                            out.set("url", display_url)?;
                            out.set("status", 0)?;
                            out.set("statusText", "")?;
                            out.set("durationMs", elapsed as f64)?;
                            out.set("error", fail.message)?;
                        }
                    }
                    Ok(out.into_value())
                },
            )?,
        )?;
    }

    Ok(ds)
}

/// Installs `fs.http`, `fs.downstream`, `fs.net`, `fs.dns`, `fs.tls`, and `globalThis.fetch` on the QuickJS context.
pub(crate) fn install_net_api<'js>(
    ctx: &Ctx<'js>,
    fs_obj: &Object<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<()> {
    fs_obj.set("http", build_http_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set(
        "downstream",
        build_downstream_obj(ctx, inv.clone(), state.clone())?,
    )?;
    fs_obj.set("net", build_net_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("dns", build_dns_obj(ctx, inv.clone(), state.clone())?)?;
    fs_obj.set("tls", build_tls_obj(ctx, inv, state)?)?;
    ctx.eval::<(), _>(FETCH_SHIM_JS)?;
    Ok(())
}

#[derive(Debug, Default)]
struct ParsedX509Info {
    subject: String,
    subject_cn: String,
    issuer: String,
    issuer_cn: String,
    serial_hex: String,
    not_before: String,
    not_after: String,
    sans: Vec<String>,
}

fn der_read_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return None;
        }
        let mut val = 0usize;
        for &b in &input[2..2 + count] {
            val = (val << 8) | usize::from(b);
        }
        (val, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, &input[hdr_len..end], &input[end..]))
}

fn parse_x509_name(name_bytes: &[u8]) -> (String, String) {
    let mut parts = Vec::new();
    let mut cn = String::new();
    let mut rest = name_bytes;
    while let Some((tag, set_val, next)) = der_read_tlv(rest) {
        rest = next;
        if tag != 0x31 {
            continue;
        }
        let mut set_rest = set_val;
        while let Some((seq_tag, seq_val, set_next)) = der_read_tlv(set_rest) {
            set_rest = set_next;
            if seq_tag != 0x30 {
                continue;
            }
            let Some((oid_tag, oid_val, after_oid)) = der_read_tlv(seq_val) else {
                continue;
            };
            if oid_tag != 0x06 {
                continue;
            }
            let Some((_, str_val, _)) = der_read_tlv(after_oid) else {
                continue;
            };
            let text = String::from_utf8_lossy(str_val).into_owned();
            let key = match oid_val {
                [0x55, 0x04, 0x03] => {
                    if cn.is_empty() {
                        cn = text.clone();
                    }
                    "CN"
                }
                [0x55, 0x04, 0x0a] => "O",
                [0x55, 0x04, 0x0b] => "OU",
                [0x55, 0x04, 0x06] => "C",
                [0x55, 0x04, 0x07] => "L",
                [0x55, 0x04, 0x08] => "ST",
                _ => continue,
            };
            parts.push(format!("{key}={text}"));
        }
    }
    (parts.join(", "), cn)
}

fn format_asn1_time(tag: u8, bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    if tag == 0x17 && raw.len() >= 12 {
        // UTCTime: YYMMDDHHMMSSZ
        let yy: u32 = raw[0..2].parse().unwrap_or(0);
        let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
        return format!(
            "{year:04}-{}-{}T{}:{}:{}Z",
            &raw[2..4],
            &raw[4..6],
            &raw[6..8],
            &raw[8..10],
            &raw[10..12]
        );
    }
    if tag == 0x18 && raw.len() >= 14 {
        // GeneralizedTime: YYYYMMDDHHMMSSZ
        return format!(
            "{}-{}-{}T{}:{}:{}Z",
            &raw[0..4],
            &raw[4..6],
            &raw[6..8],
            &raw[8..10],
            &raw[10..12],
            &raw[12..14]
        );
    }
    raw.into_owned()
}

fn parse_x509_sans(ext_bytes: &[u8], out: &mut Vec<String>) {
    // Extensions ::= SEQUENCE OF Extension
    let Some((0x30, mut rest, _)) = der_read_tlv(ext_bytes) else {
        return;
    };
    while let Some((0x30, ext_val, next)) = der_read_tlv(rest) {
        rest = next;
        let Some((0x06, oid, after_oid)) = der_read_tlv(ext_val) else {
            continue;
        };
        // OID 2.5.29.17 (id-ce-subjectAltName)
        if oid != [0x55, 0x1d, 0x11] {
            continue;
        }
        let mut ext_rest = after_oid;
        while let Some((tag, val, n)) = der_read_tlv(ext_rest) {
            ext_rest = n;
            if tag == 0x04 {
                if let Some((0x30, mut gn_rest, _)) = der_read_tlv(val) {
                    while let Some((gn_tag, gn_val, gn_next)) = der_read_tlv(gn_rest) {
                        gn_rest = gn_next;
                        match gn_tag {
                            0x82 => {
                                // dNSName (IA5String)
                                let dns = String::from_utf8_lossy(gn_val).into_owned();
                                if !dns.is_empty() {
                                    out.push(dns);
                                }
                            }
                            0x87 if gn_val.len() == 4 => {
                                out.push(
                                    std::net::Ipv4Addr::new(
                                        gn_val[0], gn_val[1], gn_val[2], gn_val[3],
                                    )
                                    .to_string(),
                                );
                            }
                            0x87 if gn_val.len() == 16 => {
                                let mut arr = [0u8; 16];
                                arr.copy_from_slice(gn_val);
                                out.push(std::net::Ipv6Addr::from(arr).to_string());
                            }
                            _ => {}
                        }
                    }
                }
                break;
            }
        }
    }
}

fn parse_x509_cert_info(der: &[u8]) -> ParsedX509Info {
    let mut info = ParsedX509Info::default();
    let Some((0x30, cert_seq, _)) = der_read_tlv(der) else {
        return info;
    };
    let Some((0x30, mut tbs, _)) = der_read_tlv(cert_seq) else {
        return info;
    };
    // Optional [0] EXPLICIT Version
    if tbs.first() == Some(&0xa0)
        && let Some((_, _, next)) = der_read_tlv(tbs)
    {
        tbs = next;
    }
    // serialNumber (INTEGER)
    if let Some((0x02, serial, next)) = der_read_tlv(tbs) {
        info.serial_hex = hex::encode(serial);
        tbs = next;
    } else {
        return info;
    }
    // signature AlgorithmIdentifier
    let Some((_, _, next)) = der_read_tlv(tbs) else {
        return info;
    };
    tbs = next;
    // issuer Name
    if let Some((0x30, issuer_bytes, next)) = der_read_tlv(tbs) {
        let (full, cn) = parse_x509_name(issuer_bytes);
        info.issuer = full;
        info.issuer_cn = cn;
        tbs = next;
    } else {
        return info;
    }
    // validity SEQUENCE { notBefore, notAfter }
    if let Some((0x30, validity_bytes, next)) = der_read_tlv(tbs) {
        if let Some((t1, v1, rem)) = der_read_tlv(validity_bytes) {
            info.not_before = format_asn1_time(t1, v1);
            if let Some((t2, v2, _)) = der_read_tlv(rem) {
                info.not_after = format_asn1_time(t2, v2);
            }
        }
        tbs = next;
    } else {
        return info;
    }
    // subject Name
    if let Some((0x30, subject_bytes, next)) = der_read_tlv(tbs) {
        let (full, cn) = parse_x509_name(subject_bytes);
        info.subject = full;
        info.subject_cn = cn;
        tbs = next;
    } else {
        return info;
    }
    // subjectPublicKeyInfo + optional [1]/[2]/[3] extensions
    while let Some((tag, val, next)) = der_read_tlv(tbs) {
        tbs = next;
        if tag == 0xa3 {
            parse_x509_sans(val, &mut info.sans);
            break;
        }
    }
    info
}

fn build_tls_obj<'js>(
    ctx: &Ctx<'js>,
    inv: ActiveInvocationContext,
    state: PluginStateStore,
) -> Result<Object<'js>> {
    let tls_obj = Object::new(ctx.clone())?;
    tls_obj.set(
        "certInfo",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, first: Value<'js>, port_opt: Opt<i32>| -> Result<Value<'js>> {
                inv.ensure_not_render("floatsuite.tls.certInfo")
                    .map_err(|e| throw_err(&ctx, e))?;
                let (host, port, sni, timeout_ms, proxy_override) =
                    if let Some(s) = first.as_string() {
                        let h = s.to_string()?;
                        let p = port_opt.0.unwrap_or(443);
                        if !(1..=65535).contains(&p) {
                            return Err(throw_err(&ctx, "floatsuite.tls.certInfo: invalid port"));
                        }
                        (h, p as u16, None, 5_000u64, None)
                    } else if let Some(obj) = first.as_object() {
                        let h = opt_string(obj, "host")?
                            .filter(|s| !s.trim().is_empty())
                            .ok_or_else(|| {
                                throw_err(&ctx, "floatsuite.tls.certInfo requires 'host'")
                            })?;
                        let p = parse_valid_port(&ctx, obj, Some(443), "floatsuite.tls.certInfo")?;
                        let sni = opt_string(obj, "sni")?.filter(|s| !s.trim().is_empty());
                        let tms =
                            opt_u64(obj, "timeoutMs", 5_000)?.clamp(100, MAX_HTTP_TIMEOUT_MS);
                        let pxy = opt_string(obj, "proxy")?;
                        (h, p, sni, tms, pxy)
                    } else {
                        return Err(throw_err(
                            &ctx,
                            "floatsuite.tls.certInfo expects (host, port?) or { host, port?, sni?, timeoutMs? }",
                        ));
                    };

                if host.trim().is_empty() {
                    return Err(throw_err(&ctx, "floatsuite.tls.certInfo: empty host"));
                }
                let eff_timeout = inv
                    .remaining_timeout(timeout_ms)
                    .map_err(|e| throw_err(&ctx, e))?;

                if state.is_dry_run() {
                    let out = Object::new(ctx.clone())?;
                    out.set("host", host.as_str())?;
                    out.set("port", i32::from(port))?;
                    out.set("subject", format!("CN={host}"))?;
                    out.set("subjectCn", host.as_str())?;
                    out.set("issuer", "CN=DryRun CA")?;
                    out.set("issuerCn", "DryRun CA")?;
                    out.set("sans", Array::new(ctx.clone())?)?;
                    out.set("sha256", "0".repeat(64))?;
                    out.set("sha1", "0".repeat(40))?;
                    out.set("serialHex", "01")?;
                    out.set("notBefore", "")?;
                    out.set("notAfter", "")?;
                    out.set("selfSigned", false)?;
                    out.set("chainLength", 1i32)?;
                    out.set("derBase64", "")?;
                    out.set("durationMs", 0.0)?;
                    return Ok(out.into_value());
                }

                let rules = if proxy_override
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case("direct"))
                {
                    floatsuite_core::proxy_rules::ProxyRuntimeRules::default()
                } else {
                    state.network_rules()
                };
                let cancel = inv.cancel_flag();
                let (mut cancel_rx, stop_poller) = spawn_cancel_bridge(cancel);
                let host_owned = host.trim().to_owned();
                let sni_host = sni.unwrap_or_else(|| host_owned.clone());

                let res = shared_tokio_runtime().block_on(async move {
                    let started = Instant::now();
                    let deadline = tokio::time::Instant::now() + eff_timeout;
                    let fut = async {
                        let tcp = floatsuite_core::upstream::connect_raw_tcp(
                            &host_owned,
                            port,
                            &rules,
                        )
                        .await
                        .map_err(|e| format!("TCP connect failed: {e}"))?;
                        let server_name = ServerName::try_from(sni_host.clone())
                            .map_err(|e| format!("invalid TLS SNI '{sni_host}': {e}"))?;
                        let connector = TlsConnector::from(build_tls_client_config(false));
                        let tls = connector
                            .connect(server_name, tcp)
                            .await
                            .map_err(|e| format!("TLS handshake failed: {e}"))?;
                        let certs = tls.get_ref().1.peer_certificates().unwrap_or(&[]);
                        let chain_len = certs.len();
                        let leaf = certs
                            .first()
                            .map(|c| c.as_ref().to_vec())
                            .ok_or_else(|| "peer presented no TLS certificate".to_owned())?;
                        Ok::<(Vec<u8>, usize), String>((leaf, chain_len))
                    };
                    let (leaf_der, chain_len) = tokio::select! {
                        biased;
                        () = async {
                            while !*cancel_rx.borrow_and_update() {
                                if cancel_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => return Err("operation cancelled".to_owned()),
                        timed = tokio::time::timeout_at(deadline, fut) => match timed {
                            Ok(r) => r?,
                            Err(_) => return Err("TLS certInfo timed out".to_owned()),
                        }
                    };
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    Ok::<(Vec<u8>, usize, u64), String>((leaf_der, chain_len, ms))
                });
                stop_poller.store(true, Ordering::Release);

                let (leaf_der, chain_len, ms) = res.map_err(|e| throw_err(&ctx, e))?;
                let parsed = parse_x509_cert_info(&leaf_der);
                let sha256 = hex::encode(Sha256::digest(&leaf_der));
                let sha1 = hex::encode(sha1::Sha1::digest(&leaf_der));
                let self_signed = !parsed.subject.is_empty() && parsed.subject == parsed.issuer;

                let out = Object::new(ctx.clone())?;
                out.set("host", host.as_str())?;
                out.set("port", i32::from(port))?;
                out.set("subject", parsed.subject)?;
                out.set("subjectCn", parsed.subject_cn)?;
                out.set("issuer", parsed.issuer)?;
                out.set("issuerCn", parsed.issuer_cn)?;
                let sans_arr = Array::new(ctx.clone())?;
                for (i, san) in parsed.sans.into_iter().enumerate() {
                    sans_arr.set(i, san)?;
                }
                out.set("sans", sans_arr)?;
                out.set("sha256", sha256)?;
                out.set("sha1", sha1)?;
                out.set("serialHex", parsed.serial_hex)?;
                out.set("notBefore", parsed.not_before)?;
                out.set("notAfter", parsed.not_after)?;
                out.set("selfSigned", self_signed)?;
                out.set("chainLength", chain_len as i32)?;
                out.set(
                    "derBase64",
                    base64::engine::general_purpose::STANDARD.encode(&leaf_der),
                )?;
                out.set("durationMs", ms as f64)?;
                Ok(out.into_value())
            },
        )?,
    )?;
    Ok(tls_obj)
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

    #[test]
    fn response_headers_grouped_case_insensitively_and_batch_reuses_js_object() {
        let rt = rquickjs::Runtime::new().expect("rt");
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        let resp = CompletedHttpResponse {
            ok: true,
            reached: true,
            status: 200,
            status_text: "OK".to_owned(),
            http_version: "HTTP/1.1".to_owned(),
            url: "http://example.test/".to_owned(),
            headers_list: vec![
                ("Set-Cookie".to_owned(), "a=1".to_owned()),
                ("set-cookie".to_owned(), "b=2".to_owned()),
                ("X-Trace".to_owned(), "v1".to_owned()),
                ("x-trace".to_owned(), "v2".to_owned()),
            ],
            body_bytes: b"ok".to_vec(),
            raw_head: "HTTP/1.1 200 OK".to_owned(),
            raw_bytes: b"HTTP/1.1 200 OK\r\n\r\nok".to_vec(),
            duration_ms: 1,
            redirects: Vec::new(),
            truncated: false,
            error: None,
            error_detail: None,
            attempts: Vec::new(),
        };
        ctx.with(|c| {
            let val = completed_response_to_js(&c, &resp).expect("to js");
            c.globals().set("__r", val).expect("set");
            let ok: bool = c
                .eval(
                    r#"(function() {
                        const h = __r.headers;
                        const keys = Object.keys(h);
                        if (keys.length !== 2) throw new Error("expected 2 merged keys, got " + keys.join(","));
                        if (!Array.isArray(h["Set-Cookie"]) || h["Set-Cookie"].length !== 2) {
                            throw new Error("Set-Cookie not merged: " + JSON.stringify(h));
                        }
                        if (h["Set-Cookie"][0] !== "a=1" || h["Set-Cookie"][1] !== "b=2") {
                            throw new Error("Set-Cookie values wrong");
                        }
                        if (!Array.isArray(h["X-Trace"]) || h["X-Trace"].length !== 2) {
                            throw new Error("X-Trace not merged");
                        }
                        return true;
                    })()"#,
                )
                .expect("eval");
            assert!(ok);
        });

        // Verify fs.http.batch passes the same JS object to onResult and final array (no double convert)
        let dry_state = PluginStateStore::new();
        dry_state.set_mode(crate::host_api::PluginHostMode::DryRun);
        let reused: bool = run_js_with_state(
            dry_state,
            HookKind::Event,
            2_000,
            r#"(function() {
                const seen = [];
                const res = fs.http.batch(
                    [{ url: "http://example.test/a" }, { url: "http://example.test/b" }],
                    { onResult(r, idx) { seen[idx] = r; } }
                );
                return res.length === 2 && res[0] === seen[0] && res[1] === seen[1];
            })()"#,
        )
        .expect("batch dry run");
        assert!(reused, "fs.http.batch should reuse JS response objects instead of double-converting");
    }

    #[test]
    fn plugin_internal_token_attached_when_configured() {
        let url = ParsedUrl {
            scheme: "http".to_owned(),
            host: "example.test".to_owned(),
            port: 80,
            path: "/probe".to_owned(),
            query: String::new(),
        };
        let wire = build_structured_wire(&url, "GET", &[], &[], true, false, Some("deadbeef01234567"));
        let text = String::from_utf8_lossy(&wire);
        assert!(
            text.contains("X-FloatSuite-Plugin-Internal: deadbeef01234567\r\n"),
            "expected configured token in wire: {text}"
        );
    }

    #[test]
    fn tls_cert_info_parses_x509_der_and_supports_dry_run() {
        // Dry-run JS surface check
        let state = PluginStateStore::new();
        state.set_mode(crate::host_api::PluginHostMode::DryRun);
        let ok: bool = run_js_with_state(
            state,
            HookKind::Task,
            5_000,
            r#"(function() {
                const info = floatsuite.tls.certInfo("demo.local", 8443);
                return info.host === "demo.local"
                    && info.port === 8443
                    && info.subjectCn === "demo.local"
                    && info.sha256.length === 64
                    && Array.isArray(info.sans);
            })()"#,
        )
        .expect("tls certInfo dry run");
        assert!(ok);

        // ASN.1 DER parser unit check on a real self-signed cert generated by floatsuite_core::ca
        let ca_dir = tempfile::tempdir().expect("ca dir");
        let ca = floatsuite_core::ca::CaAuthority::load_or_generate(ca_dir.path()).expect("ca");
        let parsed = parse_x509_cert_info(ca.ca_cert_der());
        assert!(
            parsed.subject.contains("CN="),
            "expected parsed CN in root CA subject: {:?}",
            parsed
        );
        assert!(!parsed.serial_hex.is_empty());
        assert!(!parsed.not_before.is_empty());
        assert!(!parsed.not_after.is_empty());
    }

    #[test]
    fn classify_http_error_handles_windows_winsock_messages() {
        assert_eq!(
            classify_http_error(
                "connect error: 127.0.0.1:59067: No connection could be made because the target machine actively refused it. (os error 10061)"
            ),
            HttpErrorKind::ConnectRefused
        );
        assert_eq!(
            classify_http_error("connect error: A connection attempt failed (os error 10060)"),
            HttpErrorKind::Timeout
        );
        assert_eq!(
            classify_http_error("lookup failed: No such host is known. (os error 11001)"),
            HttpErrorKind::Dns
        );
    }

    #[test]
    fn downstream_api_lists_resolves_and_forwards_live_and_dry_run() {
        // 1) Read-only APIs work in Render mode, and respect optional default_downstream = None
        let mut rules = ProxyRuntimeRules::default();
        rules.downstreams.push(DownstreamProxyRule {
            name: "xray".to_owned(),
            enabled: true,
            kind: DownstreamProxyKind::Http,
            host: "127.0.0.1".to_owned(),
            port: 7777,
            username: String::new(),
            password: String::new(),
            note: "passive scanner".to_owned(),
        });
        rules.downstreams.push(DownstreamProxyRule {
            name: "burp".to_owned(),
            enabled: false,
            kind: DownstreamProxyKind::Socks5,
            host: "127.0.0.1".to_owned(),
            port: 8081,
            username: "u".to_owned(),
            password: "p".to_owned(),
            note: "disabled target".to_owned(),
        });

        let state = PluginStateStore::new();
        state.set_mode(crate::host_api::PluginHostMode::DryRun);
        state.set_network_rules(rules.clone());

        let render_ok: bool = run_js_with_state(
            state.clone(),
            HookKind::Render,
            2_000,
            r#"(function() {
                const list = floatsuite.downstream.list();
                const def = floatsuite.downstream.default();
                const xray = floatsuite.downstream.get("XRAY");
                const burp = floatsuite.downstream.get("burp");
                const missing = floatsuite.downstream.get("nope");
                return list.length === 2
                    && def === null
                    && xray !== null && xray.url === "http://127.0.0.1:7777" && xray.isDefault === false
                    && burp !== null && burp.enabled === false && burp.url === "socks5://u:p@127.0.0.1:8081"
                    && missing === null;
            })()"#,
        )
        .expect("render downstream queries");
        assert!(render_ok);

        // forward() is blocked in Render mode
        assert!(
            run_js_with_state::<bool>(
                state.clone(),
                HookKind::Render,
                2_000,
                r#"Boolean(floatsuite.downstream.forward("http://example.test/a"))"#,
            )
            .is_err()
        );

        // DryRun forward: no default -> graceful { forwarded: false }; named enabled -> dryRun ok; disabled -> error
        let dry_ok: bool = run_js_with_state(
            state.clone(),
            HookKind::Action,
            2_000,
            r#"(function() {
                const noDef = floatsuite.downstream.forward("http://example.test/a");
                const named = floatsuite.downstream.forward(
                    { scheme: "http", host: "example.test", port: 80, method: "POST", path: "/api", query: "k=1", headers: { "X-Test": "1" }, body: "hi" },
                    "xray"
                );
                const disabled = floatsuite.downstream.forward("http://example.test/a", "burp");
                return noDef.ok === false && noDef.forwarded === false && noDef.downstream === null
                    && named.ok === true && named.forwarded === true && named.dryRun === true && named.downstream === "xray"
                    && disabled.ok === false && disabled.forwarded === false && String(disabled.error).includes("disabled");
            })()"#,
        )
        .expect("dry run forward");
        assert!(dry_ok);

        // 2) Live forwarding against a real local mock HTTP downstream proxy
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock downstream");
        let proxy_port = listener.local_addr().expect("addr").port();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_bg = Arc::clone(&captured);
        let server_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                use std::io::{Read as _, Write as _};
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                captured_bg.lock().unwrap().push(text);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nvia-downstream",
                );
                let _ = stream.flush();
            }
        });

        let live_rules = ProxyRuntimeRules {
            default_downstream: Some("xray".to_owned()),
            downstreams: vec![DownstreamProxyRule {
                name: "xray".to_owned(),
                enabled: true,
                kind: DownstreamProxyKind::Http,
                host: "127.0.0.1".to_owned(),
                port: proxy_port,
                username: String::new(),
                password: String::new(),
                note: String::new(),
            }],
            ..Default::default()
        };
        let live_state = PluginStateStore::new();
        live_state.set_network_rules(live_rules);

        let live_ok: bool = run_js_with_state(
            live_state,
            HookKind::Action,
            5_000,
            r#"(function() {
                const r1 = floatsuite.downstream.forward({
                    scheme: "http",
                    host: "target.invalid",
                    port: 80,
                    method: "GET",
                    path: "/from-forward",
                    query: "a=1",
                    headers: { "X-Tag": "fwd" }
                });
                const r2 = floatsuite.http.get("http://target.invalid/from-proxy-opt", {
                    proxy: "downstream:xray",
                    timeoutMs: 3000
                });
                return r1.ok === true && r1.forwarded === true && r1.downstream === "xray" && r1.status === 200
                    && r2.ok === true && r2.status === 200 && r2.body.startsWith("via-downstrea");
            })()"#,
        )
        .expect("live downstream forward");
        assert!(live_ok);
        let _ = server_thread.join();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2, "expected 2 forwarded requests to mock downstream");
        assert!(
            reqs[0].starts_with("GET http://target.invalid")
                && reqs[0].contains("/from-forward?a=1 HTTP/1.1\r\n")
                && reqs[0].contains("X-Tag: fwd\r\n"),
            "unexpected first forwarded wire: {}",
            reqs[0]
        );
        assert!(
            reqs[1].starts_with("GET http://target.invalid")
                && reqs[1].contains("/from-proxy-opt HTTP/1.1\r\n"),
            "unexpected second forwarded wire: {}",
            reqs[1]
        );
    }

    #[test]
    fn stacked_content_encoding_decompresses_and_302_redirect_strips_transfer_encoding() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::{Read as _, Write as _};

        // 1) Stacked Content-Encoding: gzip (inner) then br (outer) across two separate headers.
        let plain = b"stacked-encoding-payload-ok";
        let mut gz_enc = GzEncoder::new(Vec::new(), Compression::default());
        gz_enc.write_all(plain).expect("gz write");
        let gz_bytes = gz_enc.finish().expect("gz finish");

        let mut br_bytes = Vec::new();
        {
            let mut br_enc = brotli::CompressorWriter::new(&mut br_bytes, 4096, 4, 22);
            br_enc.write_all(&gz_bytes).expect("br write");
            br_enc.flush().expect("br flush");
        }

        let raw_head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}",
            br_bytes.len()
        );
        let raw_resp = RawHttpResponse {
            raw_head: raw_head.into_bytes(),
            body: br_bytes.clone(),
            status_code: 200,
            reason: "OK".to_owned(),
            content_type: None,
            content_encoding: Some("gzip, br".to_owned()),
            is_chunked: false,
            keep_alive: false,
            is_upgrade_101: false,
            truncated: false,
        };
        let finalized = finalize_raw_response(
            &raw_resp,
            "http://example.test/stacked".to_owned(),
            5,
            Vec::new(),
            true,
            1024 * 1024,
            Vec::new(),
        );
        assert_eq!(
            finalized.body_bytes, plain,
            "stacked Content-Encoding headers must both be decompressed via raw.content_encoding"
        );

        // 2) Live server test: POST with Transfer-Encoding: chunked redirected 302 -> GET
        //    must strip Transfer-Encoding on the redirected GET request, and live multi-header
        //    Content-Encoding response must decompress cleanly end-to-end.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
        let port = listener.local_addr().expect("addr").port();
        let captured_get = Arc::new(std::sync::Mutex::new(String::new()));
        let captured_get_srv = Arc::clone(&captured_get);
        let br_body_srv = br_bytes;

        let srv = std::thread::spawn(move || {
            for step in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                if step == 0 {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /after\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    *captured_get_srv.lock().unwrap() = req;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        br_body_srv.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&br_body_srv);
                }
                let _ = stream.flush();
            }
        });

        let state = PluginStateStore::new();
        let body: String = run_js_with_state(
            state,
            HookKind::Task,
            5_000,
            &format!(
                r#"
                const r = fs.http.request({{
                    method: "POST",
                    url: "http://127.0.0.1:{port}/start",
                    headers: {{
                        "Transfer-Encoding": "chunked",
                        "Content-Type": "text/plain"
                    }},
                    body: "4\r\ntest\r\n0\r\n\r\n",
                    autoContentLength: false,
                    followRedirects: true
                }});
                if (r.status !== 200) throw new Error("expected 200, got " + r.status);
                r.body
                "#
            ),
        )
        .expect("redirect + stacked encoding request");
        let _ = srv.join();

        assert_eq!(body, "stacked-encoding-payload-ok");
        let get_req = captured_get.lock().unwrap().clone();
        assert!(
            get_req.starts_with("GET /after HTTP/1.1\r\n"),
            "expected GET /after on redirect, got: {get_req}"
        );
        let get_lower = get_req.to_ascii_lowercase();
        assert!(
            !get_lower.contains("transfer-encoding:"),
            "Transfer-Encoding must be stripped on 302 POST->GET redirect: {get_req}"
        );
        assert!(
            !get_lower.contains("content-type:"),
            "Content-Type must be stripped on 302 POST->GET redirect: {get_req}"
        );
    }
}
