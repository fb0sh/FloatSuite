//! Zero-overhead plugin hook seam for `floatsuite-proxy`.
//!
//! `floatsuite-proxy` stays completely decoupled from any scripting VM (QuickJS, WASM, etc.) by
//! depending only on [`ProxyPluginHook`].

use std::fmt::Write as _;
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
/// Input passed to [`ProxyPluginHook::on_ws_message`] for each reassembled WebSocket data frame.
#[derive(Debug, Clone)]
pub struct ProxyWsMessageHookInput {
    pub connection_id: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: String,
    pub direction: floatsuite_core::ws_wire::WsDirection,
    pub opcode: floatsuite_core::ws_wire::WsOpcode,
    pub payload: Vec<u8>,
    pub truncated: bool,
}

/// Decision returned by [`ProxyPluginHook::on_ws_message`].
#[derive(Debug, Clone, Default)]
pub struct ProxyWsMessageDecision {
    pub drop: bool,
    pub payload: Option<Vec<u8>>,
    pub opcode: Option<floatsuite_core::ws_wire::WsOpcode>,
    pub note: Option<String>,
}

pub trait ProxyPluginHook: Send + Sync + 'static {
    fn has_request_hooks(&self) -> bool;
    fn has_response_hooks(&self) -> bool;
    fn has_ws_message_hooks(&self) -> bool {
        false
    }
    fn matches_ws_message(
        &self,
        _scheme: &str,
        _host: &str,
        _port: u16,
        _path: &str,
        _payload_len: usize,
    ) -> bool {
        true
    }
    fn matches_request(&self, meta: &ProxyRequestMeta) -> bool;
    fn matches_response(&self, meta: &ProxyResponseMeta) -> bool;
    fn on_request(&self, input: ProxyRequestHookInput) -> ProxyRequestDecision;
    fn on_response(&self, input: ProxyResponseHookInput) -> ProxyResponseDecision;
    fn on_ws_message(&self, _input: ProxyWsMessageHookInput) -> ProxyWsMessageDecision {
        ProxyWsMessageDecision::default()
    }
}

/// Parses raw HTTP/1.1 header lines (excluding the start-line) into `(name, value)` pairs
/// preserving original header casing and order.
pub(crate) fn extract_raw_headers(raw_head: &[u8]) -> Vec<(String, String)> {
    let mut lines = raw_head.split(|&b| b == b'\n');
    let _start_line = lines.next();
    let mut out = Vec::with_capacity(16);
    for raw_line in lines {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = line[..colon].trim_ascii();
            if !name.is_empty() {
                let val = line[colon + 1..].trim_ascii();
                out.push((
                    String::from_utf8_lossy(name).into_owned(),
                    String::from_utf8_lossy(val).into_owned(),
                ));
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
    let had_framing_header = headers.iter().any(|(k, _)| {
        k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding")
    });
    let method_expects_body = method.eq_ignore_ascii_case("POST")
        || method.eq_ignore_ascii_case("PUT")
        || method.eq_ignore_ascii_case("PATCH");
    let should_emit_cl = body_len > 0 || had_framing_header || method_expects_body;

    let header_bytes: usize = headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum();
    let mut out = String::with_capacity(
        method.len() + path.len() + query.len() + header_bytes + 64,
    );
    if query.is_empty() {
        let _ = write!(out, "{method} {path} HTTP/1.{minor_version}");
    } else {
        let _ = write!(out, "{method} {path}?{query} HTTP/1.{minor_version}");
    }
    let mut wrote_cl = false;
    for (k, v) in headers {
        if auto_content_length
            && (k.eq_ignore_ascii_case("transfer-encoding")
                || k.eq_ignore_ascii_case("content-length"))
        {
            if k.eq_ignore_ascii_case("content-length") && !wrote_cl && should_emit_cl {
                let _ = write!(out, "\r\nContent-Length: {body_len}");
                wrote_cl = true;
            }
            continue;
        }
        out.push_str("\r\n");
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
    }
    if auto_content_length && !wrote_cl && should_emit_cl {
        let _ = write!(out, "\r\nContent-Length: {body_len}");
    }
    out.into_bytes()
}

/// Rebuilds an HTTP/1.1 response head (`HTTP/1.1 STATUS REASON\r\n...`) from structured mutation.
///
/// When `body_modified` is true, strips conflicting `Content-Encoding` and `Transfer-Encoding`
/// headers and sets an exact `Content-Length` if `auto_content_length` is enabled.
/// Honors RFC 9110 §8.6: omits `Content-Length` for `1xx`/`204`/`304` and preserves original
/// `Content-Length` metadata on `HEAD` responses when the body was not replaced.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rebuild_response_head(
    minor_version: u8,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body_len: usize,
    body_modified: bool,
    auto_content_length: bool,
    request_method: &str,
) -> Vec<u8> {
    let reason_str = if reason.is_empty() {
        default_reason_phrase(status)
    } else {
        reason
    };
    let status_forbids_cl = (100..200).contains(&status) || matches!(status, 204 | 304);
    let is_head = request_method.eq_ignore_ascii_case("HEAD");
    let rewrite_cl = auto_content_length && !status_forbids_cl && !is_head;

    let header_bytes: usize = headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum();
    let mut out = String::with_capacity(reason_str.len() + header_bytes + 64);
    let _ = write!(out, "HTTP/1.{minor_version} {status} {reason_str}");
    let mut wrote_cl = false;
    for (k, v) in headers {
        if body_modified && k.eq_ignore_ascii_case("content-encoding") {
            continue;
        }
        if (auto_content_length || body_modified || status_forbids_cl)
            && k.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        if status_forbids_cl && auto_content_length && k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if rewrite_cl && k.eq_ignore_ascii_case("content-length") {
            if !wrote_cl {
                let _ = write!(out, "\r\nContent-Length: {body_len}");
                wrote_cl = true;
            }
            continue;
        }
        out.push_str("\r\n");
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
    }
    if rewrite_cl && !wrote_cl {
        let _ = write!(out, "\r\nContent-Length: {body_len}");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_request_head_emits_content_length_zero_for_empty_post_put_patch() {
        let headers = vec![
            ("Host".to_owned(), "api.test".to_owned()),
            ("Content-Length".to_owned(), "12".to_owned()),
        ];
        for method in ["POST", "PUT", "PATCH"] {
            let head = rebuild_request_head(method, "/items", "", 1, &headers, 0, true);
            let s = String::from_utf8(head).unwrap();
            assert!(
                s.contains("\r\nContent-Length: 0"),
                "expected Content-Length: 0 for empty {method}, got: {s:?}"
            );
        }

        // Empty POST even without prior CL/TE still emits Content-Length: 0.
        let bare_headers = vec![("Host".to_owned(), "api.test".to_owned())];
        let post_head = rebuild_request_head("POST", "/items", "", 1, &bare_headers, 0, true);
        assert!(String::from_utf8(post_head)
            .unwrap()
            .contains("\r\nContent-Length: 0"));

        // Empty GET without prior CL/TE omits Content-Length.
        let get_head = rebuild_request_head("GET", "/items", "", 1, &bare_headers, 0, true);
        assert!(
            !String::from_utf8(get_head)
                .unwrap()
                .to_ascii_lowercase()
                .contains("content-length")
        );
    }

    #[test]
    fn rebuild_response_head_omits_cl_for_204_304_1xx_and_preserves_head_cl() {
        let headers = vec![
            ("Content-Type".to_owned(), "text/plain".to_owned()),
            ("Content-Length".to_owned(), "1234".to_owned()),
            ("Transfer-Encoding".to_owned(), "chunked".to_owned()),
        ];

        for status in [100u16, 204, 304] {
            let head = rebuild_response_head(1, status, "", &headers, 5, false, true, "GET");
            let s = String::from_utf8(head).unwrap();
            assert!(
                !s.to_ascii_lowercase().contains("content-length"),
                "status {status} must omit Content-Length, got: {s:?}"
            );
            assert!(
                !s.to_ascii_lowercase().contains("transfer-encoding"),
                "status {status} must omit Transfer-Encoding, got: {s:?}"
            );
        }

        // HEAD response must preserve its original Content-Length: 1234 instead of clobbering to 0.
        let head_resp = rebuild_response_head(1, 200, "OK", &headers, 0, false, true, "HEAD");
        let s_head = String::from_utf8(head_resp).unwrap();
        assert!(
            s_head.contains("\r\nContent-Length: 1234"),
            "HEAD response must preserve Content-Length: 1234, got: {s_head:?}"
        );
    }
}
