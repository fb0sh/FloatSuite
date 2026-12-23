//! Zero-overhead plugin hook seam for `floatsuite-proxy`.
//!
//! `floatsuite-proxy` stays completely decoupled from any scripting VM (QuickJS, WASM, etc.) by
//! depending only on [`ProxyPluginHook`].

use std::sync::Arc;

/// Lightweight request metadata evaluated before entering any plugin runtime.
#[derive(Debug, Clone)]
pub struct ProxyRequestMeta {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub content_type: Option<String>,
    pub body_len: usize,
}

/// Request payload handed to [`ProxyPluginHook::on_request`].
#[derive(Debug, Clone)]
pub struct ProxyRequestHookInput {
    pub meta: ProxyRequestMeta,
    pub headers: Vec<(String, String)>,
    pub body: Arc<[u8]>,
}

/// Request modification produced by [`ProxyPluginHook::on_request`].
#[derive(Debug, Clone)]
pub struct ProxyRequestMutation {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub auto_content_length: bool,
}

/// Outcome of running request plugins.
#[derive(Debug, Clone)]
pub enum ProxyRequestDecision {
    Pass,
    Drop,
    Modify(ProxyRequestMutation),
}

/// Lightweight response metadata evaluated on the Rust fast path before buffering response body.
#[derive(Debug, Clone)]
pub struct ProxyResponseMeta {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<usize>,
}

/// Response payload handed to [`ProxyPluginHook::on_response`].
#[derive(Debug, Clone)]
pub struct ProxyResponseHookInput {
    pub req_meta: ProxyRequestMeta,
    pub req_headers: Vec<(String, String)>,
    pub req_body: Arc<[u8]>,
    pub status: u16,
    pub reason: String,
    pub resp_headers: Vec<(String, String)>,
    pub resp_body: Arc<[u8]>,
    pub content_encoding: Option<String>,
}

/// Outcome of running response plugins (wire edits and/or History metadata tags/note).
#[derive(Debug, Clone, Default)]
pub struct ProxyResponseDecision {
    pub status: Option<u16>,
    pub reason: Option<String>,
    pub headers: Option<Vec<(String, String)>>,
    pub body: Option<Vec<u8>>,
    pub auto_content_length: bool,
    pub tags: Vec<String>,
    pub note: Option<String>,
}

impl ProxyResponseDecision {
    pub fn modifies_wire(&self) -> bool {
        self.status.is_some()
            || self.reason.is_some()
            || self.headers.is_some()
            || self.body.is_some()
    }
}

/// Trait implemented by the plugin host (`floatsuite-plugin::PluginManager` adapter in `floatsuite-app`).
pub trait ProxyPluginHook: Send + Sync + 'static {
    fn has_request_hooks(&self) -> bool;
    fn has_response_hooks(&self) -> bool;
    fn matches_request(&self, meta: &ProxyRequestMeta) -> bool;
    fn matches_response(&self, meta: &ProxyResponseMeta) -> bool;
    fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision;
    fn on_response(&self, input: ProxyResponseHookInput) -> ProxyResponseDecision;
}

/// Parses raw HTTP/1.1 header lines (excluding the start-line) into `(name, value)` pairs
/// preserving original header casing and order.
pub(crate) fn extract_raw_headers(raw_head: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw_head);
    let mut lines = text.split('\n');
    let _start_line = lines.next();
    let mut out = Vec::new();
    for line in lines {
        let trimmed = line.trim_end_matches('\r');
        if let Some((name, val)) = trimmed.split_once(':') {
            let k = name.trim();
            if !k.is_empty() {
                out.push((k.to_string(), val.trim().to_string()));
            }
        }
    }
    out
}

/// Rebuilds an HTTP/1.1 request head (`METHOD target HTTP/1.1\r\n...`) from structured mutation.
pub(crate) fn rebuild_request_head(
    method: &str,
    path: &str,
    query: &str,
    minor_version: u8,
    headers: &[(String, String)],
    body_len: usize,
    auto_content_length: bool,
) -> Vec<u8> {
    let target = if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    };
    let mut out = format!("{method} {target} HTTP/1.{minor_version}");
    let mut wrote_cl = false;
    for (k, v) in headers {
        if auto_content_length
            && (k.eq_ignore_ascii_case("transfer-encoding")
                || k.eq_ignore_ascii_case("content-length"))
        {
            if k.eq_ignore_ascii_case("content-length") && !wrote_cl && body_len > 0 {
                out.push_str("\r\nContent-Length: ");
                out.push_str(&body_len.to_string());
                wrote_cl = true;
            }
            continue;
        }
        out.push_str("\r\n");
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
    }
    if auto_content_length && !wrote_cl && body_len > 0 {
        out.push_str("\r\nContent-Length: ");
        out.push_str(&body_len.to_string());
    }
    out.into_bytes()
}

/// Rebuilds an HTTP/1.1 response head (`HTTP/1.1 STATUS REASON\r\n...`) from structured mutation.
///
/// When `body_modified` is true, strips conflicting `Content-Encoding` and `Transfer-Encoding`
/// headers and sets an exact `Content-Length` if `auto_content_length` is enabled.
pub(crate) fn rebuild_response_head(
    minor_version: u8,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body_len: usize,
    body_modified: bool,
    auto_content_length: bool,
) -> Vec<u8> {
    let reason_str = if reason.is_empty() {
        default_reason_phrase(status)
    } else {
        reason
    };
    let mut out = format!("HTTP/1.{minor_version} {status} {reason_str}");
    let mut wrote_cl = false;
    for (k, v) in headers {
        if body_modified && k.eq_ignore_ascii_case("content-encoding") {
            continue;
        }
        if (auto_content_length || body_modified) && k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if auto_content_length && k.eq_ignore_ascii_case("content-length") {
            if !wrote_cl {
                out.push_str("\r\nContent-Length: ");
                out.push_str(&body_len.to_string());
                wrote_cl = true;
            }
            continue;
        }
        out.push_str("\r\n");
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
    }
    if auto_content_length && !wrote_cl {
        out.push_str("\r\nContent-Length: ");
        out.push_str(&body_len.to_string());
    }
    out.into_bytes()
}

fn default_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    }
}
