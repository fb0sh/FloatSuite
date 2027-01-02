//! Raw HTTP/1.1 wire framing codec shared by Proxy and Repeater.
//!
//! Uses `httparse` purely to inspect framing headers while keeping `raw_head`
//! bytes verbatim (preserving original header casing, order, and spacing).

use std::fmt::Write as _;
use std::io::{Cursor, Read};
use std::time::Duration;

use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Default body capture limit (10 MiB) to prevent unbounded memory/database growth.
pub const MAX_CAPTURE_BODY_BYTES: usize = 10 * 1024 * 1024;

/// Default inline editable UTF-8 body threshold (512 KiB) for UI text editors.
pub const MAX_INLINE_EDIT_BYTES: usize = 512 * 1024;

pub const MAX_HEADER_BYTES: usize = 128 * 1024;
pub const MAX_CHUNK_SIZE_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 1024;
const INITIAL_HEADERS: usize = 64;
pub const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_DECOMPRESS_BYTES: usize = 32 * 1024 * 1024;
const MAX_INITIAL_BODY_CAPACITY: usize = 64 * 1024;

/// Structured HTTP request body separating UTF-8 text from arbitrary binary bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestBody {
    Utf8(String),
    RawBytes(Vec<u8>),
}

/// Target upstream endpoint metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetEndpoint {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

/// Parsed HTTP/1.1 request preserving exact `raw_head` bytes (without trailing blank line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHttpRequest {
    pub raw_head: Vec<u8>,
    pub body: Vec<u8>,
    pub method: String,
    pub target: String,
    pub version: String,
    pub host_header: Option<String>,
    pub content_length: Option<usize>,
    pub is_chunked: bool,
    pub keep_alive: bool,
}

/// Parsed HTTP/1.1 response preserving exact `raw_head` bytes (without trailing blank line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHttpResponse {
    pub raw_head: Vec<u8>,
    pub body: Vec<u8>,
    pub status_code: u16,
    pub reason: String,
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    pub is_chunked: bool,
    pub keep_alive: bool,
    pub is_upgrade_101: bool,
    pub truncated: bool,
}

/// Errors produced while reading or decoding raw HTTP/1.1 wire messages.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected EOF while reading HTTP message")]
    UnexpectedEof,
    #[error("HTTP header block exceeds maximum allowed size ({0} bytes)")]
    HeaderTooLarge(usize),
    #[error("missing HTTP header terminator")]
    MissingHeaderTerminator,
    #[error("invalid HTTP request: {0}")]
    InvalidRequest(String),
    #[error("invalid HTTP response: {0}")]
    InvalidResponse(String),
    #[error("invalid Content-Length header: {0}")]
    InvalidContentLength(String),
    #[error("invalid chunked transfer encoding: {0}")]
    InvalidChunkedEncoding(String),
}

/// Parsed HTTP/1.1 framing headers extracted without mutating raw header bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramingHeaders {
    pub host_header: Option<String>,
    pub content_length: Option<usize>,
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    pub has_transfer_encoding: bool,
    pub is_chunked: bool,
    pub has_conn_close: bool,
    pub has_conn_keep_alive: bool,
}

/// Parsed HTTP/1.1 request head metadata produced by [`parse_request_head`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRequestHead {
    pub method: String,
    pub target: String,
    pub minor_version: u8,
    pub framing: FramingHeaders,
    pub keep_alive: bool,
}

/// Parsed HTTP/1.1 response head metadata produced by [`parse_response_head`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedResponseHead {
    pub status_code: u16,
    pub reason: String,
    pub minor_version: u8,
    pub framing: FramingHeaders,
    pub keep_alive: bool,
    pub is_upgrade_101: bool,
    pub no_body: bool,
}

impl FramingHeaders {
    /// Parses HTTP/1.1 framing headers from `httparse` output, validating `Content-Length`.
    pub fn from_httparse(headers: &[httparse::Header<'_>]) -> Result<Self, WireError> {
        Self::from_httparse_inner(headers, false)
    }

    /// Lenient variant for active plugin HTTP clients that tolerates real-world quirky response
    /// headers (e.g. comma-separated identical `Content-Length: 42, 42`) while still rejecting
    /// conflicting `Content-Length` values.
    pub fn from_httparse_lenient(headers: &[httparse::Header<'_>]) -> Result<Self, WireError> {
        Self::from_httparse_inner(headers, true)
    }

    fn from_httparse_inner(
        headers: &[httparse::Header<'_>],
        lenient: bool,
    ) -> Result<Self, WireError> {
        let mut host_header = None;
        let mut content_length: Option<usize> = None;
        let mut content_type = None;
        let mut content_encoding: Option<String> = None;
        let mut has_transfer_encoding = false;
        let mut is_chunked = false;
        let mut has_conn_close = false;
        let mut has_conn_keep_alive = false;

        for h in headers {
            let val_str = std::str::from_utf8(h.value).ok().map(str::trim);

            if h.name.eq_ignore_ascii_case("host") {
                if host_header.is_none()
                    && let Some(v) = val_str
                {
                    host_header = Some(v.to_string());
                }
            } else if h.name.eq_ignore_ascii_case("content-length") {
                let raw_val = val_str.ok_or_else(|| {
                    WireError::InvalidContentLength("non-UTF-8 Content-Length value".to_string())
                })?;
                if lenient && raw_val.contains(',') {
                    let mut saw_part = false;
                    for part in raw_val.split(',') {
                        let p = part.trim();
                        if p.is_empty() {
                            continue;
                        }
                        saw_part = true;
                        if !p.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(WireError::InvalidContentLength(format!(
                                "{raw_val:?}: must contain only ASCII digits"
                            )));
                        }
                        let parsed = p.parse::<usize>().map_err(|e| {
                            WireError::InvalidContentLength(format!("{raw_val:?}: {e}"))
                        })?;
                        if let Some(prev) = content_length {
                            if prev != parsed {
                                return Err(WireError::InvalidContentLength(format!(
                                    "conflicting Content-Length values: {prev} vs {parsed}"
                                )));
                            }
                        } else {
                            content_length = Some(parsed);
                        }
                    }
                    if !saw_part {
                        return Err(WireError::InvalidContentLength(format!(
                            "{raw_val:?}: must contain only ASCII digits"
                        )));
                    }
                } else {
                    if raw_val.is_empty() || !raw_val.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(WireError::InvalidContentLength(format!(
                            "{raw_val:?}: must contain only ASCII digits"
                        )));
                    }
                    let parsed = raw_val.parse::<usize>().map_err(|e| {
                        WireError::InvalidContentLength(format!("{raw_val:?}: {e}"))
                    })?;
                    if let Some(prev) = content_length {
                        if prev != parsed {
                            return Err(WireError::InvalidContentLength(format!(
                                "conflicting Content-Length values: {prev} vs {parsed}"
                            )));
                        }
                    } else {
                        content_length = Some(parsed);
                    }
                }
            } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                has_transfer_encoding = true;
                let Some(v) = val_str else {
                    if lenient {
                        continue;
                    }
                    return Err(WireError::InvalidChunkedEncoding(
                        "non-UTF-8 Transfer-Encoding header".into(),
                    ));
                };
                for part in v.split(',') {
                    let token = part.trim();
                    if !token.is_empty() {
                        is_chunked = token.eq_ignore_ascii_case("chunked");
                    }
                }
            } else if h.name.eq_ignore_ascii_case("connection") {
                if let Some(v) = val_str {
                    if has_token_ci(v, "close") {
                        has_conn_close = true;
                    }
                    if has_token_ci(v, "keep-alive") {
                        has_conn_keep_alive = true;
                    }
                }
            } else if h.name.eq_ignore_ascii_case("content-type") {
                if content_type.is_none()
                    && let Some(v) = val_str
                {
                    content_type = Some(v.to_string());
                }
            } else if h.name.eq_ignore_ascii_case("content-encoding")
                && let Some(v) = val_str
                && !v.is_empty()
            {
                match &mut content_encoding {
                    Some(prev) => {
                        prev.push_str(", ");
                        prev.push_str(v);
                    }
                    None => content_encoding = Some(v.to_string()),
                }
            }
        }

        Ok(Self {
            host_header,
            content_length,
            content_type,
            content_encoding,
            has_transfer_encoding,
            is_chunked,
            has_conn_close,
            has_conn_keep_alive,
        })
    }

    /// Computes whether the connection stays alive according to HTTP version and `Connection`.
    pub fn compute_keep_alive(&self, minor_version: u8) -> bool {
        if minor_version >= 1 {
            !self.has_conn_close
        } else {
            self.has_conn_keep_alive && !self.has_conn_close
        }
    }
}

fn has_token_ci(header_value: &str, token: &str) -> bool {
    header_value
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

fn find_header_end(buf: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    while let Some(rel) = buf[pos..].iter().position(|&b| b == b'\n') {
        let nl = pos + rel;
        if nl + 1 < buf.len() && buf[nl + 1] == b'\n' {
            let head_end = if nl > 0 && buf[nl - 1] == b'\r' {
                nl - 1
            } else {
                nl
            };
            return Some((head_end, nl + 2));
        }
        if nl >= 1
            && buf[nl - 1] == b'\r'
            && nl + 2 < buf.len()
            && buf[nl + 1] == b'\r'
            && buf[nl + 2] == b'\n'
        {
            return Some((nl - 1, nl + 3));
        }
        pos = nl + 1;
    }
    None
}

/// Reads raw HTTP header bytes (without trailing blank line), capped at [`MAX_HEADER_BYTES`].
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
pub async fn read_head_bytes<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, WireError> {
    let mut buf = Vec::new();
    let max_total = MAX_HEADER_BYTES + 4;

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(WireError::UnexpectedEof);
        }

        // Fast path: when the entire header block is already in `BufReader`'s buffer, locate the
        // terminator directly on `chunk` so we never copy trailing body bytes into `buf` only to
        // truncate them away.
        if buf.is_empty() {
            let scan_limit = chunk.len().min(max_total);
            if let Some((head_end, consume_end)) = find_header_end(&chunk[..scan_limit], 0) {
                if head_end > MAX_HEADER_BYTES {
                    return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
                }
                let out = chunk[..head_end].to_vec();
                reader.consume(consume_end);
                return Ok(Some(out));
            }
            if chunk.len() >= max_total {
                reader.consume(max_total);
                return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
            }
            buf.reserve(chunk.len().max(1024).min(max_total));
            buf.extend_from_slice(chunk);
            let consumed = chunk.len();
            reader.consume(consumed);
            continue;
        }

        let prev_len = buf.len();
        let remaining = max_total.saturating_sub(prev_len);
        let to_take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..to_take]);

        let search_from = prev_len.saturating_sub(3);
        if let Some((head_end, consume_end)) = find_header_end(&buf, search_from) {
            if head_end > MAX_HEADER_BYTES {
                return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
            }
            let consume_from_chunk = consume_end - prev_len;
            reader.consume(consume_from_chunk);
            buf.truncate(head_end);
            return Ok(Some(buf));
        }

        reader.consume(to_take);
        if buf.len() >= max_total {
            return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
        }
    }
}

fn has_bare_lf(bytes: &[u8]) -> bool {
    let mut pos = 0;
    while let Some(rel) = bytes[pos..].iter().position(|&b| b == b'\n') {
        let nl = pos + rel;
        if nl == 0 || bytes[nl - 1] != b'\r' {
            return true;
        }
        pos = nl + 1;
    }
    false
}

/// Builds a CRLF-terminated copy of `raw_head` strictly for `httparse`, leaving `raw_head` untouched.
pub fn normalize_head_for_parse(raw_head: &[u8]) -> Vec<u8> {
    if !has_bare_lf(raw_head) {
        let mut out = Vec::with_capacity(raw_head.len() + 4);
        out.extend_from_slice(raw_head);
        out.extend_from_slice(b"\r\n\r\n");
        return out;
    }
    let mut out = Vec::with_capacity(raw_head.len() + 8);
    let mut pos = 0usize;
    while let Some(rel) = raw_head[pos..].iter().position(|&b| b == b'\n') {
        let nl = pos + rel;
        if nl > 0 && raw_head[nl - 1] == b'\r' {
            out.extend_from_slice(&raw_head[pos..=nl]);
        } else {
            out.extend_from_slice(&raw_head[pos..nl]);
            out.extend_from_slice(b"\r\n");
        }
        pos = nl + 1;
    }
    out.extend_from_slice(&raw_head[pos..]);
    out.extend_from_slice(b"\r\n\r\n");
    out
}

/// Executes `f` with a CRLF-terminated parse slice, avoiding any heap allocation on the common
/// fast path (already CRLF-normalized header <= 4092 bytes).
fn with_normalized_head_buf<R>(raw_head: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    const STACK_HEAD_CAP: usize = 4096;
    if raw_head.len() + 4 <= STACK_HEAD_CAP && !has_bare_lf(raw_head) {
        let mut stack_buf = [0u8; STACK_HEAD_CAP];
        let n = raw_head.len();
        stack_buf[..n].copy_from_slice(raw_head);
        stack_buf[n..n + 4].copy_from_slice(b"\r\n\r\n");
        return f(&stack_buf[..n + 4]);
    }
    let owned = normalize_head_for_parse(raw_head);
    f(&owned)
}

fn parse_request_with_headers<'a>(
    parse_buf: &'a [u8],
    headers: &mut [httparse::Header<'a>],
) -> Result<Option<(String, String, u8, FramingHeaders)>, WireError> {
    let mut req = httparse::Request::new(headers);
    match req.parse(parse_buf) {
        Ok(httparse::Status::Complete(_)) => {
            let method = req
                .method
                .ok_or_else(|| WireError::InvalidRequest("missing method".into()))?
                .to_string();
            let target = req
                .path
                .ok_or_else(|| WireError::InvalidRequest("missing request target".into()))?
                .to_string();
            let minor = req.version.unwrap_or(1);
            let framing = FramingHeaders::from_httparse(req.headers)?;
            Ok(Some((method, target, minor, framing)))
        }
        Ok(httparse::Status::Partial) => {
            Err(WireError::InvalidRequest("incomplete request head".into()))
        }
        Err(httparse::Error::TooManyHeaders) => Ok(None),
        Err(e) => Err(WireError::InvalidRequest(e.to_string())),
    }
}

/// Parses HTTP/1.1 request line and framing headers from `raw_head` without modifying it.
pub fn parse_request_head(raw_head: &[u8]) -> Result<ParsedRequestHead, WireError> {
    let (method, target, minor_version, framing) =
        with_normalized_head_buf(raw_head, |parse_buf| {
            let mut stack_headers = [httparse::EMPTY_HEADER; INITIAL_HEADERS];
            if let Some(parsed) = parse_request_with_headers(parse_buf, &mut stack_headers)? {
                return Ok(parsed);
            }
            let mut header_cap = (INITIAL_HEADERS * 2).min(MAX_HEADERS);
            loop {
                let mut headers = vec![httparse::EMPTY_HEADER; header_cap];
                if let Some(parsed) = parse_request_with_headers(parse_buf, &mut headers)? {
                    return Ok(parsed);
                }
                if header_cap >= MAX_HEADERS {
                    return Err(WireError::InvalidRequest(
                        httparse::Error::TooManyHeaders.to_string(),
                    ));
                }
                header_cap = (header_cap * 2).min(MAX_HEADERS);
            }
        })?;

    if framing.has_transfer_encoding && !framing.is_chunked {
        return Err(WireError::InvalidChunkedEncoding(
            "unsupported non-chunked final Transfer-Encoding on request".into(),
        ));
    }

    let has_te_and_cl = framing.has_transfer_encoding && framing.content_length.is_some();
    let keep_alive = !has_te_and_cl && framing.compute_keep_alive(minor_version);
    Ok(ParsedRequestHead {
        method,
        target,
        minor_version,
        framing,
        keep_alive,
    })
}

fn parse_response_with_headers<'a>(
    parse_buf: &'a [u8],
    headers: &mut [httparse::Header<'a>],
    lenient: bool,
) -> Result<Option<(u16, String, u8, FramingHeaders)>, WireError> {
    let mut resp = httparse::Response::new(headers);
    match resp.parse(parse_buf) {
        Ok(httparse::Status::Complete(_)) => {
            let code = resp
                .code
                .ok_or_else(|| WireError::InvalidResponse("missing status code".into()))?;
            let reason = resp.reason.unwrap_or("").to_string();
            let minor = resp.version.unwrap_or(1);
            let framing = if lenient {
                FramingHeaders::from_httparse_lenient(resp.headers)?
            } else {
                FramingHeaders::from_httparse(resp.headers)?
            };
            Ok(Some((code, reason, minor, framing)))
        }
        Ok(httparse::Status::Partial) => {
            Err(WireError::InvalidResponse("incomplete response head".into()))
        }
        Err(httparse::Error::TooManyHeaders) => Ok(None),
        Err(e) => Err(WireError::InvalidResponse(e.to_string())),
    }
}

/// Parses HTTP/1.1 response status line and framing headers from `raw_head` without modifying it.
pub fn parse_response_head(
    raw_head: &[u8],
    request_method: &str,
) -> Result<ParsedResponseHead, WireError> {
    parse_response_head_inner(raw_head, request_method, false)
}

/// Lenient variant of [`parse_response_head`] for active plugin HTTP clients.
pub fn parse_response_head_lenient(
    raw_head: &[u8],
    request_method: &str,
) -> Result<ParsedResponseHead, WireError> {
    parse_response_head_inner(raw_head, request_method, true)
}

fn parse_response_head_inner(
    raw_head: &[u8],
    request_method: &str,
    lenient: bool,
) -> Result<ParsedResponseHead, WireError> {
    let (status_code, reason, minor_version, framing) =
        with_normalized_head_buf(raw_head, |parse_buf| {
            let mut stack_headers = [httparse::EMPTY_HEADER; INITIAL_HEADERS];
            if let Some(parsed) =
                parse_response_with_headers(parse_buf, &mut stack_headers, lenient)?
            {
                return Ok(parsed);
            }
            let mut header_cap = (INITIAL_HEADERS * 2).min(MAX_HEADERS);
            loop {
                let mut headers = vec![httparse::EMPTY_HEADER; header_cap];
                if let Some(parsed) =
                    parse_response_with_headers(parse_buf, &mut headers, lenient)?
                {
                    return Ok(parsed);
                }
                if header_cap >= MAX_HEADERS {
                    return Err(WireError::InvalidResponse(
                        httparse::Error::TooManyHeaders.to_string(),
                    ));
                }
                header_cap = (header_cap * 2).min(MAX_HEADERS);
            }
        })?;

    let is_upgrade_101 = status_code == 101;
    let is_head = request_method.eq_ignore_ascii_case("HEAD");
    let no_body = is_upgrade_101 || is_head || status_code == 204 || status_code == 304;
    let has_te_and_cl = framing.has_transfer_encoding && framing.content_length.is_some();
    let body_framed = no_body
        || framing.is_chunked
        || (!framing.has_transfer_encoding && framing.content_length.is_some());
    let keep_alive =
        !is_upgrade_101 && body_framed && !has_te_and_cl && framing.compute_keep_alive(minor_version);

    Ok(ParsedResponseHead {
        status_code,
        reason,
        minor_version,
        framing,
        keep_alive,
        is_upgrade_101,
        no_body,
    })
}

/// Reads a single LF- or CRLF-terminated line capped at `max_len` content bytes.
pub async fn read_line_crlf_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_len: usize,
    too_large: fn(usize) -> WireError,
) -> Result<Vec<u8>, WireError> {
    let mut line = Vec::new();
    let max_with_cr = max_len.saturating_add(1);

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(WireError::UnexpectedEof);
        }

        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if line.is_empty() {
                let end = if pos > 0 && chunk[pos - 1] == b'\r' {
                    pos - 1
                } else {
                    pos
                };
                if end > max_len {
                    return Err(too_large(max_len));
                }
                let out = chunk[..end].to_vec();
                reader.consume(pos + 1);
                return Ok(out);
            }
            let effective_len = if pos > 0 && chunk[pos - 1] == b'\r' {
                line.len().saturating_add(pos - 1)
            } else if pos == 0 && line.last() == Some(&b'\r') {
                line.len().saturating_sub(1)
            } else {
                line.len().saturating_add(pos)
            };
            if effective_len > max_len {
                return Err(too_large(max_len));
            }
            line.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(line);
        }

        if line.len().saturating_add(chunk.len()) > max_with_cr {
            return Err(too_large(max_len));
        }
        line.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }
}

async fn read_exact_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    len: usize,
    out: &mut Vec<u8>,
    max_body: usize,
) -> Result<bool, WireError> {
    let mut remaining = len;
    let mut truncated = false;

    while remaining > 0 {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(WireError::UnexpectedEof);
        }
        let keep_room = max_body.saturating_sub(out.len());
        if keep_room > 0 {
            let take = chunk.len().min(remaining).min(keep_room);
            out.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            remaining -= take;
        } else {
            truncated = true;
            let take = chunk.len().min(remaining);
            reader.consume(take);
            remaining -= take;
        }
    }
    Ok(truncated)
}

/// Parses the hexadecimal chunk size from a chunk size line (ignoring optional `;ext`).
pub fn parse_chunk_size(line: &[u8]) -> Result<usize, WireError> {
    let size_bytes = match line.iter().position(|&b| b == b';') {
        Some(idx) => &line[..idx],
        None => line,
    };
    let size_part = std::str::from_utf8(size_bytes)
        .map_err(|_| WireError::InvalidChunkedEncoding("non-UTF-8 chunk size".into()))?
        .trim_ascii();
    if size_part.is_empty() || !size_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(WireError::InvalidChunkedEncoding(format!(
            "invalid chunk size {size_part:?}"
        )));
    }
    usize::from_str_radix(size_part, 16)
        .map_err(|e| WireError::InvalidChunkedEncoding(format!("{size_part:?}: {e}")))
}

/// Constructs the error returned when a chunk size line exceeds `max_len`.
pub fn chunk_size_line_too_large(max_len: usize) -> WireError {
    WireError::InvalidChunkedEncoding(format!("chunk size line exceeds {max_len} bytes"))
}

fn chunk_terminator_invalid(_max_len: usize) -> WireError {
    WireError::InvalidChunkedEncoding("expected CRLF after chunk payload".into())
}

/// Consumes the trailing CRLF/LF immediately following a chunk payload.
pub async fn consume_chunk_terminator<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<(), WireError> {
    let line = read_line_crlf_capped(reader, 0, chunk_terminator_invalid).await?;
    if !line.is_empty() {
        return Err(WireError::InvalidChunkedEncoding(
            "expected CRLF after chunk payload".into(),
        ));
    }
    Ok(())
}

async fn read_chunked_body<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body: usize,
) -> Result<(Vec<u8>, bool), WireError> {
    let mut body = Vec::new();
    let mut truncated = false;

    loop {
        let size_line =
            read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                .await?;
        let chunk_size = parse_chunk_size(&size_line)?;
        if chunk_size == 0 {
            // Drain optional trailer header lines until terminating blank line.
            let mut trailer_bytes = 0usize;
            loop {
                let remaining = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                let trailer =
                    read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge)
                        .await
                        .map_err(|e| match e {
                            WireError::HeaderTooLarge(_) => {
                                WireError::HeaderTooLarge(MAX_HEADER_BYTES)
                            }
                            other => other,
                        })?;
                if trailer.is_empty() {
                    break;
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > MAX_HEADER_BYTES {
                    return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
                }
            }
            return Ok((body, truncated));
        }

        let chunk_truncated = read_exact_capped(reader, chunk_size, &mut body, max_body).await?;
        truncated |= chunk_truncated;
        consume_chunk_terminator(reader).await?;
    }
}

async fn read_until_eof_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body: usize,
) -> Result<(Vec<u8>, bool), WireError> {
    let mut body = Vec::new();
    let mut truncated = false;

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        let keep_room = max_body.saturating_sub(body.len());
        if keep_room == 0 {
            truncated = true;
            break;
        }
        let take = chunk.len().min(keep_room);
        body.extend_from_slice(&chunk[..take]);
        reader.consume(take);
    }

    Ok((body, truncated))
}

/// Reads a single raw HTTP/1.1 request from `reader`.
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
/// The boolean in the returned tuple indicates whether the request body exceeded `max_body`.
pub async fn read_raw_request<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body: usize,
) -> Result<Option<(RawHttpRequest, bool)>, WireError> {
    let Some(raw_head) = read_head_bytes(reader).await? else {
        return Ok(None);
    };

    let parsed = parse_request_head(&raw_head)?;
    let (body, truncated) = if parsed.framing.is_chunked {
        read_chunked_body(reader, max_body).await?
    } else if let Some(len) = parsed.framing.content_length {
        let mut body = Vec::with_capacity(len.min(max_body).min(MAX_INITIAL_BODY_CAPACITY));
        let truncated = read_exact_capped(reader, len, &mut body, max_body).await?;
        (body, truncated)
    } else {
        (Vec::new(), false)
    };

    let version = match parsed.minor_version {
        1 => "HTTP/1.1".to_string(),
        0 => "HTTP/1.0".to_string(),
        v => format!("HTTP/1.{v}"),
    };

    Ok(Some((
        RawHttpRequest {
            raw_head,
            body,
            method: parsed.method,
            target: parsed.target,
            version,
            host_header: parsed.framing.host_header,
            content_length: parsed.framing.content_length,
            is_chunked: parsed.framing.is_chunked,
            keep_alive: parsed.keep_alive,
        },
        truncated,
    )))
}

/// Options for [`read_raw_response_with_options`], supporting lenient framing and per-read idle
/// timeouts for active plugin HTTP clients without changing strict Proxy/Repeater framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadResponseOptions {
    pub max_body_bytes: usize,
    /// Optional idle timeout applied after response headers arrive. When a close-delimited or
    /// keep-alive server stops sending bytes without closing the socket, returns the already-read
    /// headers and body with `truncated = true` instead of hanging until overall timeout.
    pub idle_timeout: Option<Duration>,
    /// Tolerates real-world quirky response headers (such as comma-separated identical
    /// `Content-Length`) and premature EOF/reset after headers arrive.
    pub lenient_framing: bool,
}

impl Default for ReadResponseOptions {
    fn default() -> Self {
        Self {
            max_body_bytes: MAX_CAPTURE_BODY_BYTES,
            idle_timeout: None,
            lenient_framing: false,
        }
    }
}

fn is_soft_lenient_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
    )
}

async fn read_until_eof_lenient<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body: usize,
    idle_timeout: Option<Duration>,
    lenient: bool,
) -> Result<(Vec<u8>, bool), WireError> {
    let mut body = Vec::new();
    let mut truncated = false;

    loop {
        let step = match idle_timeout {
            Some(idle) => match tokio::time::timeout(idle, reader.fill_buf()).await {
                Ok(res) => res,
                Err(_) => {
                    truncated = true;
                    break;
                }
            },
            None => reader.fill_buf().await,
        };
        let chunk = match step {
            Ok(c) => c,
            Err(e) if lenient && is_soft_lenient_io_error(&e) => {
                truncated = true;
                break;
            }
            Err(e) => return Err(WireError::Io(e)),
        };
        if chunk.is_empty() {
            break;
        }
        let keep_room = max_body.saturating_sub(body.len());
        if keep_room == 0 {
            truncated = true;
            break;
        }
        let take = chunk.len().min(keep_room);
        body.extend_from_slice(&chunk[..take]);
        reader.consume(take);
    }

    Ok((body, truncated))
}

async fn read_exact_lenient<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    len: usize,
    out: &mut Vec<u8>,
    max_body: usize,
    idle_timeout: Option<Duration>,
    lenient: bool,
) -> Result<bool, WireError> {
    let mut remaining = len;
    let mut truncated = false;

    while remaining > 0 {
        let step = match idle_timeout {
            Some(idle) => match tokio::time::timeout(idle, reader.fill_buf()).await {
                Ok(res) => res,
                Err(_) => {
                    return Ok(true);
                }
            },
            None => reader.fill_buf().await,
        };
        let chunk = match step {
            Ok(c) => c,
            Err(e) if lenient && is_soft_lenient_io_error(&e) => {
                return Ok(true);
            }
            Err(e) => return Err(WireError::Io(e)),
        };
        if chunk.is_empty() {
            if lenient {
                return Ok(true);
            }
            return Err(WireError::UnexpectedEof);
        }
        let keep_room = max_body.saturating_sub(out.len());
        if keep_room > 0 {
            let take = chunk.len().min(remaining).min(keep_room);
            out.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            remaining -= take;
        } else {
            truncated = true;
            let take = chunk.len().min(remaining);
            reader.consume(take);
            remaining -= take;
        }
    }
    Ok(truncated)
}

async fn read_chunked_body_lenient<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body: usize,
    idle_timeout: Option<Duration>,
    lenient: bool,
) -> Result<(Vec<u8>, bool), WireError> {
    let mut body = Vec::new();
    let mut truncated = false;

    loop {
        let size_line_res = match idle_timeout {
            Some(idle) => match tokio::time::timeout(
                idle,
                read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => return Ok((body, true)),
            },
            None => {
                read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                    .await
            }
        };
        let size_line = match size_line_res {
            Ok(line) => line,
            Err(WireError::UnexpectedEof) if lenient => return Ok((body, true)),
            Err(WireError::Io(e)) if lenient && is_soft_lenient_io_error(&e) => {
                return Ok((body, true));
            }
            Err(e) => return Err(e),
        };
        let chunk_size = parse_chunk_size(&size_line)?;
        if chunk_size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let remaining = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                let tr_res = match idle_timeout {
                    Some(idle) => match tokio::time::timeout(
                        idle,
                        read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => return Ok((body, true)),
                    },
                    None => read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge).await,
                };
                let trailer = match tr_res {
                    Ok(t) => t,
                    Err(WireError::HeaderTooLarge(_)) => {
                        return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
                    }
                    Err(WireError::UnexpectedEof) if lenient => return Ok((body, truncated)),
                    Err(WireError::Io(e)) if lenient && is_soft_lenient_io_error(&e) => {
                        return Ok((body, truncated));
                    }
                    Err(other) => return Err(other),
                };
                if trailer.is_empty() {
                    break;
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > MAX_HEADER_BYTES {
                    return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
                }
            }
            return Ok((body, truncated));
        }

        let chunk_truncated =
            read_exact_lenient(reader, chunk_size, &mut body, max_body, idle_timeout, lenient)
                .await?;
        truncated |= chunk_truncated;
        let term_res = match idle_timeout {
            Some(idle) => match tokio::time::timeout(idle, consume_chunk_terminator(reader)).await {
                Ok(r) => r,
                Err(_) => return Ok((body, true)),
            },
            None => consume_chunk_terminator(reader).await,
        };
        match term_res {
            Ok(()) => {}
            Err(WireError::UnexpectedEof) if lenient => return Ok((body, true)),
            Err(WireError::Io(e)) if lenient && is_soft_lenient_io_error(&e) => {
                return Ok((body, true));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Reads a single raw HTTP/1.1 response from `reader` with customizable framing leniency and
/// optional post-header idle timeout.
pub async fn read_raw_response_with_options<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    request_method: &str,
    opts: ReadResponseOptions,
) -> Result<RawHttpResponse, WireError> {
    if opts.idle_timeout.is_none() && !opts.lenient_framing {
        return read_raw_response(reader, request_method, opts.max_body_bytes).await;
    }

    for _ in 0..=MAX_INTERIM_RESPONSES {
        let raw_head = read_head_bytes(reader)
            .await?
            .ok_or(WireError::UnexpectedEof)?;

        let parsed = parse_response_head_inner(&raw_head, request_method, opts.lenient_framing)?;
        if parsed.is_upgrade_101 {
            return Ok(RawHttpResponse {
                raw_head,
                body: Vec::new(),
                status_code: parsed.status_code,
                reason: parsed.reason,
                content_type: parsed.framing.content_type,
                content_encoding: parsed.framing.content_encoding,
                is_chunked: false,
                keep_alive: false,
                is_upgrade_101: true,
                truncated: false,
            });
        }

        if (100..200).contains(&parsed.status_code) {
            continue;
        }

        let max_body = opts.max_body_bytes;
        let (body, truncated) = if parsed.no_body {
            (Vec::new(), false)
        } else if parsed.framing.is_chunked {
            read_chunked_body_lenient(reader, max_body, opts.idle_timeout, opts.lenient_framing)
                .await?
        } else if parsed.framing.has_transfer_encoding {
            read_until_eof_lenient(reader, max_body, opts.idle_timeout, opts.lenient_framing)
                .await?
        } else if let Some(len) = parsed.framing.content_length {
            let mut body = Vec::with_capacity(len.min(max_body).min(MAX_INITIAL_BODY_CAPACITY));
            let truncated = read_exact_lenient(
                reader,
                len,
                &mut body,
                max_body,
                opts.idle_timeout,
                opts.lenient_framing,
            )
            .await?;
            (body, truncated)
        } else {
            read_until_eof_lenient(reader, max_body, opts.idle_timeout, opts.lenient_framing)
                .await?
        };

        return Ok(RawHttpResponse {
            raw_head,
            body,
            status_code: parsed.status_code,
            reason: parsed.reason,
            content_type: parsed.framing.content_type,
            content_encoding: parsed.framing.content_encoding,
            is_chunked: parsed.framing.is_chunked,
            keep_alive: parsed.keep_alive,
            is_upgrade_101: false,
            truncated,
        });
    }

    Err(WireError::InvalidResponse(
        "too many interim 1xx responses".into(),
    ))
}

/// Reads a single raw HTTP/1.1 response from `reader`, skipping interim `1xx` (except `101`).
///
/// Honors zero-body rules for `HEAD`, `204`, `304`, and `101 Switching Protocols`.
pub async fn read_raw_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    request_method: &str,
    max_body: usize,
) -> Result<RawHttpResponse, WireError> {

    for _ in 0..=MAX_INTERIM_RESPONSES {
        let raw_head = read_head_bytes(reader)
            .await?
            .ok_or(WireError::UnexpectedEof)?;

        let parsed = parse_response_head(&raw_head, request_method)?;
        if parsed.is_upgrade_101 {
            return Ok(RawHttpResponse {
                raw_head,
                body: Vec::new(),
                status_code: parsed.status_code,
                reason: parsed.reason,
                content_type: parsed.framing.content_type,
                content_encoding: parsed.framing.content_encoding,
                is_chunked: false,
                keep_alive: false,
                is_upgrade_101: true,
                truncated: false,
            });
        }

        if (100..200).contains(&parsed.status_code) {
            continue;
        }

        let (body, truncated) = if parsed.no_body {
            (Vec::new(), false)
        } else if parsed.framing.is_chunked {
            read_chunked_body(reader, max_body).await?
        } else if parsed.framing.has_transfer_encoding {
            // RFC 9112 §6.3: non-chunked final Transfer-Encoding on response is close-delimited.
            read_until_eof_capped(reader, max_body).await?
        } else if let Some(len) = parsed.framing.content_length {
            let mut body = Vec::with_capacity(len.min(max_body).min(MAX_INITIAL_BODY_CAPACITY));
            let truncated = read_exact_capped(reader, len, &mut body, max_body).await?;
            (body, truncated)
        } else {
            read_until_eof_capped(reader, max_body).await?
        };

        return Ok(RawHttpResponse {
            raw_head,
            body,
            status_code: parsed.status_code,
            reason: parsed.reason,
            content_type: parsed.framing.content_type,
            content_encoding: parsed.framing.content_encoding,
            is_chunked: parsed.framing.is_chunked,
            keep_alive: parsed.keep_alive,
            is_upgrade_101: false,
            truncated,
        });
    }

    Err(WireError::InvalidResponse(
        "too many interim 1xx responses".into(),
    ))
}

/// Splits a raw HTTP message into borrowed head (without trailing blank line) and body slices.
pub fn split_head_and_body(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let (head_end, body_start) = find_header_end(raw, 0)?;
    Some((&raw[..head_end], &raw[body_start..]))
}

/// Splits a raw HTTP message into exact head bytes (without trailing blank line) and body bytes.
pub fn parse_raw_head_bytes(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>), WireError> {
    let (head, body) = split_head_and_body(raw).ok_or(WireError::MissingHeaderTerminator)?;
    Ok((head.to_vec(), body.to_vec()))
}

/// Normalizes header line endings to CRLF without reordering headers, altering header casing,
/// or modifying `Content-Length`.
pub fn normalize_head_crlf(head: &str) -> String {
    let trimmed = head.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return String::new();
    }
    if !has_bare_lf(trimmed.as_bytes()) {
        return trimmed.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len() + 16);
    for (idx, raw_line) in trimmed.split('\n').enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        out.push_str(raw_line.strip_suffix('\r').unwrap_or(raw_line));
    }
    out
}

/// Removes any `Content-Encoding` header from `head` (used after auto-decompressing a response
/// body for interactive Response Interception editing).
pub fn strip_content_encoding_header(head: &str) -> String {
    let trimmed = head.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    for raw_line in trimmed.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((name, _)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-encoding")
        {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        out.push_str(line);
    }
    out
}

/// Burp-style `Change request method` transform (GET ↔ POST):
/// - `GET` -> `POST`: moves `?query` parameters into a `application/x-www-form-urlencoded` body.
/// - Non-`GET` (e.g. `POST`) -> `GET`: moves form body parameters onto the URL query string and
///   strips `Content-Type` / `Content-Length`.
pub fn toggle_request_method(head_text: &str, body: &RequestBody) -> (String, RequestBody) {
    let normalized = normalize_head_crlf(head_text);
    let mut lines: Vec<String> = normalized.split("\r\n").map(str::to_owned).collect();
    let Some(first) = lines.first().cloned() else {
        return (head_text.to_owned(), body.clone());
    };
    let mut parts = first.splitn(3, ' ');
    let Some(method) = parts.next() else {
        return (head_text.to_owned(), body.clone());
    };
    let Some(target) = parts.next() else {
        return (head_text.to_owned(), body.clone());
    };
    let version = parts.next().unwrap_or("HTTP/1.1");

    if method.eq_ignore_ascii_case("GET") {
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target, ""),
        };
        let new_body = if query.is_empty() {
            match body {
                RequestBody::Utf8(s) => s.clone(),
                RequestBody::RawBytes(_) => String::new(),
            }
        } else {
            query.to_owned()
        };
        lines[0] = format!("POST {path} {version}");
        let mut has_ct = false;
        for line in lines.iter().skip(1) {
            if let Some((name, _)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-type")
            {
                has_ct = true;
                break;
            }
        }
        if !has_ct {
            lines.push("Content-Type: application/x-www-form-urlencoded".to_owned());
        }
        let new_head = apply_auto_content_length(&lines.join("\r\n"), new_body.as_bytes(), true);
        (new_head, RequestBody::Utf8(new_body))
    } else {
        let form_body = match body {
            RequestBody::Utf8(s) => encode_query_for_get_toggle(s.trim()),
            RequestBody::RawBytes(_) => String::new(),
        };
        let new_target = if form_body.is_empty() {
            target.to_owned()
        } else if target.contains('?') {
            format!("{target}&{form_body}")
        } else {
            format!("{target}?{form_body}")
        };
        lines[0] = format!("GET {new_target} {version}");
        let mut filtered = Vec::with_capacity(lines.len());
        filtered.push(lines[0].clone());
        for line in lines.into_iter().skip(1) {
            if let Some((name, _)) = line.split_once(':')
                && (name.trim().eq_ignore_ascii_case("content-type")
                    || name.trim().eq_ignore_ascii_case("content-length")
                    || name.trim().eq_ignore_ascii_case("transfer-encoding"))
            {
                continue;
            }
            filtered.push(line);
        }
        (filtered.join("\r\n"), RequestBody::Utf8(String::new()))
    }
}

fn encode_query_for_get_toggle(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        let is_valid_pct = b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit();
        // RFC 3986 query characters (pchar / '/' / '?'), preserving existing valid %XX escapes
        // while percent-encoding spaces, CR/LF, control chars, non-ASCII, and unsafe delimiters.
        let keep_verbatim = is_valid_pct
            || b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
                    | b'?'
            );
        if keep_verbatim {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Normalizes header line endings to CRLF and updates `Content-Length` without reordering or
/// changing header name casing.
///
/// When `strip_chunked` is `true`, removes the `chunked` token from `Transfer-Encoding` (dropping
/// the header entirely if it contained only `chunked`). Per RFC 9112 §6.3, if any
/// `Transfer-Encoding` header remains in the output, `Content-Length` is omitted rather than
/// emitted alongside `Transfer-Encoding`.
pub fn apply_auto_content_length(head: &str, body: &[u8], strip_chunked: bool) -> String {
    let trimmed = head.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return String::new();
    }

    let mut has_remaining_te = false;
    for raw_line in trimmed.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
        {
            if !strip_chunked {
                has_remaining_te = true;
                break;
            }
            let mut saw_chunked = false;
            let mut saw_other = false;
            for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if token.eq_ignore_ascii_case("chunked") {
                    saw_chunked = true;
                } else {
                    saw_other = true;
                }
            }
            if saw_other || !saw_chunked {
                has_remaining_te = true;
                break;
            }
        }
    }

    let mut out = String::with_capacity(trimmed.len() + 32);
    let mut updated_cl = false;
    let mut stripped_chunked = false;

    for raw_line in trimmed.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((name, value)) = line.split_once(':') {
            let name_trimmed = name.trim();
            if strip_chunked && name_trimmed.eq_ignore_ascii_case("transfer-encoding") {
                let mut line_had_chunked = false;
                let mut remaining_count = 0usize;
                for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    if token.eq_ignore_ascii_case("chunked") {
                        line_had_chunked = true;
                    } else {
                        remaining_count += 1;
                    }
                }
                if line_had_chunked {
                    stripped_chunked = true;
                    if remaining_count == 0 {
                        continue;
                    }
                    if !out.is_empty() {
                        out.push_str("\r\n");
                    }
                    out.push_str(name);
                    out.push_str(": ");
                    let mut first = true;
                    for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                        if !token.eq_ignore_ascii_case("chunked") {
                            if !first {
                                out.push_str(", ");
                            }
                            out.push_str(token);
                            first = false;
                        }
                    }
                    continue;
                }
            }

            if name_trimmed.eq_ignore_ascii_case("content-length") {
                if has_remaining_te {
                    continue;
                }
                if !updated_cl {
                    if !out.is_empty() {
                        out.push_str("\r\n");
                    }
                    let _ = write!(out, "{name}: {}", body.len());
                    updated_cl = true;
                }
                continue;
            }
        }
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        out.push_str(line);
    }

    if !has_remaining_te && !updated_cl && (!body.is_empty() || stripped_chunked) {
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        let _ = write!(out, "Content-Length: {}", body.len());
    }

    out
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body slice into raw payload bytes.
pub fn dechunk_bytes(chunked: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(chunked.len().min(MAX_INITIAL_BODY_CAPACITY));

    loop {
        let line_end = chunked[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| {
                WireError::InvalidChunkedEncoding("unexpected EOF reading chunk size".into())
            })?;
        let raw_line = &chunked[pos..pos + line_end];
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        pos += line_end + 1;

        let chunk_size = parse_chunk_size(line)?;
        if chunk_size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let line_end = chunked[pos..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .ok_or_else(|| {
                        WireError::InvalidChunkedEncoding(
                            "unexpected EOF reading chunk trailer".into(),
                        )
                    })?;
                let raw_trailer = &chunked[pos..pos + line_end];
                let trailer = raw_trailer.strip_suffix(b"\r").unwrap_or(raw_trailer);
                pos += line_end + 1;
                if trailer.is_empty() {
                    return Ok(out);
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > MAX_HEADER_BYTES {
                    return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
                }
            }
        }

        let end = pos
            .checked_add(chunk_size)
            .filter(|&e| e <= chunked.len())
            .ok_or_else(|| {
                WireError::InvalidChunkedEncoding("unexpected EOF in chunk payload".into())
            })?;
        out.extend_from_slice(&chunked[pos..end]);
        pos = end;

        if chunked[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if chunked[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return Err(WireError::InvalidChunkedEncoding(
                "missing CRLF after chunk payload".into(),
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
}

fn read_capped<R: Read>(mut reader: R) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = (&mut reader).take(MAX_DECOMPRESS_BYTES as u64 + 1);
    limited.read_to_end(&mut out).ok()?;
    if out.len() > MAX_DECOMPRESS_BYTES {
        return None;
    }
    Some(out)
}

fn read_prefix<R: Read>(mut reader: R, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(max_bytes.min(8192));
    let mut buf = [0u8; 8192];
    while out.len() < max_bytes {
        let want = buf.len().min(max_bytes - out.len());
        let n = reader.read(&mut buf[..want]).ok()?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn build_decoder_chain<'a>(
    body: &'a [u8],
    encodings: &[ContentEncoding],
    use_raw_deflate: bool,
) -> Box<dyn Read + 'a> {
    let mut reader: Box<dyn Read + 'a> = Box::new(Cursor::new(body));
    for &enc in encodings.iter().rev() {
        reader = match enc {
            ContentEncoding::Gzip => Box::new(MultiGzDecoder::new(reader)),
            ContentEncoding::Deflate if use_raw_deflate => Box::new(DeflateDecoder::new(reader)),
            ContentEncoding::Deflate => Box::new(ZlibDecoder::new(reader)),
            ContentEncoding::Brotli => Box::new(brotli::Decompressor::new(reader, 4096)),
        };
    }
    reader
}

fn parse_content_encodings(content_encoding: Option<&str>) -> Option<Vec<ContentEncoding>> {
    let encoding_header = content_encoding?.trim();
    if encoding_header.is_empty() {
        return None;
    }
    let mut encodings = Vec::new();
    for part in encoding_header.split(',') {
        let token = part.trim();
        if token.is_empty() || token.eq_ignore_ascii_case("identity") {
            continue;
        }
        let enc = if token.eq_ignore_ascii_case("gzip") || token.eq_ignore_ascii_case("x-gzip") {
            ContentEncoding::Gzip
        } else if token.eq_ignore_ascii_case("deflate") {
            ContentEncoding::Deflate
        } else if token.eq_ignore_ascii_case("br") {
            ContentEncoding::Brotli
        } else {
            return None;
        };
        encodings.push(enc);
    }
    if encodings.is_empty() {
        None
    } else {
        Some(encodings)
    }
}

/// Decompresses up to the first `max_bytes` bytes of `body` according to `Content-Encoding`
/// (`gzip`, `x-gzip`, `deflate`, `br`), stopping cleanly at `max_bytes` instead of failing or
/// allocating beyond the limit.
///
/// Returns `None` if no decompression applies, an encoding is unsupported, or decoding fails.
pub fn decompress_body_prefix(
    body: &[u8],
    content_encoding: Option<&str>,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let encodings = parse_content_encodings(content_encoding)?;
    let has_deflate = encodings.contains(&ContentEncoding::Deflate);

    let primary = read_prefix(build_decoder_chain(body, &encodings, false), max_bytes);
    if primary.is_some() || !has_deflate {
        return primary;
    }

    read_prefix(build_decoder_chain(body, &encodings, true), max_bytes)
}

/// Decompresses `body` according to `Content-Encoding` (`gzip`, `x-gzip`, `deflate`, `br`).
///
/// Returns `None` if no decompression applies or if decompression fails.
pub fn decompress_body(body: &[u8], content_encoding: Option<&str>) -> Option<Vec<u8>> {
    let encodings = parse_content_encodings(content_encoding)?;

    let mut owned: Option<Vec<u8>> = None;
    for enc in encodings.into_iter().rev() {
        let src: &[u8] = owned.as_deref().unwrap_or(body);
        let decoded = match enc {
            ContentEncoding::Gzip => read_capped(MultiGzDecoder::new(Cursor::new(src)))?,
            ContentEncoding::Deflate => read_capped(ZlibDecoder::new(Cursor::new(src)))
                .or_else(|| read_capped(DeflateDecoder::new(Cursor::new(src))))?,
            ContentEncoding::Brotli => {
                read_capped(brotli::Decompressor::new(Cursor::new(src), 4096))?
            }
        };
        owned = Some(decoded);
    }

    owned
}

fn contains_ascii_ci(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Maximum body size (bytes) eligible for structural pretty-printing (HTML/XML/CSS/JS/Form).
const MAX_STRUCTURAL_PRETTY_BYTES: usize = 256 * 1024;

/// Formats an HTTP head and body for human inspection (decompressing and pretty-printing JSON,
/// HTML/XML/SVG, CSS, minified JS, and form-urlencoded bodies).
pub fn format_pretty_message(
    raw_head: &[u8],
    body: &[u8],
    content_type: Option<&str>,
    content_encoding: Option<&str>,
) -> String {
    let mut out = String::from_utf8_lossy(raw_head).replace("\r\n", "\n");
    while out.ends_with('\n') {
        out.pop();
    }

    let decompressed = decompress_body(body, content_encoding);
    let effective = decompressed.as_deref().unwrap_or(body);
    if effective.is_empty() {
        return out;
    }

    out.push_str("\n\n");
    if let Ok(text) = std::str::from_utf8(effective) {
        let trimmed = text.trim_start();
        let ct = content_type.unwrap_or("");
        let looks_json = contains_ascii_ci(ct, b"json")
            || trimmed.starts_with('{')
            || trimmed.starts_with('[');
        let looks_markup = contains_ascii_ci(ct, b"html")
            || contains_ascii_ci(ct, b"xml")
            || contains_ascii_ci(ct, b"svg")
            || trimmed.starts_with("<!")
            || trimmed.starts_with("<?")
            || (trimmed.starts_with('<') && trimmed.contains('>'));
        let looks_css = contains_ascii_ci(ct, b"text/css");
        let looks_js = contains_ascii_ci(ct, b"javascript")
            || contains_ascii_ci(ct, b"ecmascript");
        let looks_form = contains_ascii_ci(ct, b"x-www-form-urlencoded");

        if looks_json
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
            && let Ok(pretty) = serde_json::to_string_pretty(&val)
        {
            out.push_str(&pretty);
        } else if text.len() <= MAX_STRUCTURAL_PRETTY_BYTES && looks_markup {
            out.push_str(&pretty_print_markup(text));
        } else if text.len() <= MAX_STRUCTURAL_PRETTY_BYTES && looks_css {
            out.push_str(&pretty_print_css(text, 0));
        } else if text.len() <= MAX_STRUCTURAL_PRETTY_BYTES && looks_js {
            out.push_str(&pretty_print_js_if_minified(text));
        } else if text.len() <= MAX_STRUCTURAL_PRETTY_BYTES && looks_form {
            out.push_str(&pretty_print_form_urlencoded(text));
        } else {
            out.push_str(text);
        }
    } else {
        let _ = write!(out, "[binary body: {} bytes]", effective.len());
    }

    out
}

fn is_html_void_tag(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn extract_tag_name(tag_inner: &str) -> &str {
    let trimmed = tag_inner
        .trim_start_matches('<')
        .trim_start_matches('/')
        .trim_start();
    let end = trimmed
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

fn find_tag_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn find_ascii_ci_tag_close(s: &str, from: usize, tag_lower: &str) -> Option<usize> {
    let needle = format!("</{tag_lower}");
    let hay = s.as_bytes();
    let nb = needle.as_bytes();
    if from + nb.len() > hay.len() {
        return None;
    }
    for i in from..=hay.len() - nb.len() {
        if hay[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            let after = i + nb.len();
            if after < hay.len() && (hay[after] == b'>' || hay[after].is_ascii_whitespace()) {
                return Some(i);
            }
        }
    }
    None
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth.min(24) {
        out.push_str("  ");
    }
}

/// Indents minified or flat HTML/XML/SVG markup cleanly for inspection in Pretty mode.
fn pretty_print_markup(src: &str) -> String {
    let mut out = String::with_capacity(src.len() + src.len() / 4);
    let mut i = 0;
    let mut depth: usize = 0;
    let len = src.len();

    while i < len {
        let rest = &src[i..];
        if rest.starts_with("<!--") {
            let end = rest.find("-->").map(|p| i + p + 3).unwrap_or(len);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            push_indent(&mut out, depth);
            out.push_str(src[i..end].trim());
            out.push('\n');
            i = end;
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            let end = find_tag_end(src, i);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            push_indent(&mut out, depth);
            out.push_str(src[i..end].trim());
            out.push('\n');
            i = end;
            continue;
        }
        if rest.starts_with("</") {
            let end = find_tag_end(src, i);
            depth = depth.saturating_sub(1);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            push_indent(&mut out, depth);
            out.push_str(src[i..end].trim());
            out.push('\n');
            i = end;
            continue;
        }
        if rest.starts_with('<') {
            let end = find_tag_end(src, i);
            let tag = src[i..end].trim();
            let name = extract_tag_name(tag);
            let name_lower = name.to_ascii_lowercase();
            let self_closing = tag.ends_with("/>") || is_html_void_tag(name);

            if !self_closing && (name_lower == "style" || name_lower == "script") {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                push_indent(&mut out, depth);
                out.push_str(tag);
                if let Some(close_at) = find_ascii_ci_tag_close(src, end, &name_lower) {
                    let close_end = find_tag_end(src, close_at);
                    let inner = src[end..close_at].trim();
                    if inner.is_empty() {
                        out.push_str(src[close_at..close_end].trim());
                        out.push('\n');
                    } else {
                        out.push('\n');
                        if name_lower == "style" {
                            out.push_str(&pretty_print_css(inner, depth + 1));
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                        } else {
                            let formatted = pretty_print_js_if_minified(inner);
                            for line in formatted.lines() {
                                push_indent(&mut out, depth + 1);
                                out.push_str(line);
                                out.push('\n');
                            }
                        }
                        push_indent(&mut out, depth);
                        out.push_str(src[close_at..close_end].trim());
                        out.push('\n');
                    }
                    i = close_end;
                    continue;
                }
                out.push('\n');
                depth = depth.saturating_add(1);
                i = end;
                continue;
            }

            // Keep short leaf elements like `<title>Example</title>` compact on one line.
            if !self_closing && !name.is_empty() {
                let after = &src[end..];
                if let Some(next_lt) = after.find('<') {
                    let inner_text = after[..next_lt].trim();
                    let close_start = end + next_lt;
                    if src[close_start..].starts_with("</")
                        && !inner_text.contains('\n')
                        && inner_text.len() <= 80
                    {
                        let close_end = find_tag_end(src, close_start);
                        let close_tag = src[close_start..close_end].trim();
                        if extract_tag_name(close_tag).eq_ignore_ascii_case(name) {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            push_indent(&mut out, depth);
                            out.push_str(tag);
                            out.push_str(inner_text);
                            out.push_str(close_tag);
                            out.push('\n');
                            i = close_end;
                            continue;
                        }
                    }
                }
            }

            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            push_indent(&mut out, depth);
            out.push_str(tag);
            out.push('\n');
            if !self_closing && !name.is_empty() {
                depth = depth.saturating_add(1);
            }
            i = end;
            continue;
        }

        // Plain text chunk between tags
        let next_lt = rest.find('<').map(|p| i + p).unwrap_or(len);
        let chunk = src[i..next_lt].trim();
        if !chunk.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            for line in chunk.lines() {
                let l = line.trim();
                if !l.is_empty() {
                    push_indent(&mut out, depth);
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
        i = next_lt;
    }

    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Pretty-prints CSS rules and declarations with clean 2-space indentation.
fn pretty_print_css(src: &str, base_depth: usize) -> String {
    let mut out = String::with_capacity(src.len() + src.len() / 4);
    let mut depth = base_depth;
    let mut chars = src.chars().peekable();
    let mut in_quote: Option<char> = None;
    let mut line_buf = String::new();

    let flush_line = |buf: &mut String, out: &mut String, d: usize| {
        let t = buf.trim();
        if !t.is_empty() {
            push_indent(out, d);
            out.push_str(t);
            out.push('\n');
        }
        buf.clear();
    };

    while let Some(ch) = chars.next() {
        if let Some(q) = in_quote {
            line_buf.push(ch);
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                line_buf.push(next);
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            line_buf.push(ch);
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            flush_line(&mut line_buf, &mut out, depth);
            let mut comment = String::from("/*");
            while let Some(c) = chars.next() {
                comment.push(c);
                if c == '*' && chars.peek() == Some(&'/') {
                    comment.push('/');
                    chars.next();
                    break;
                }
            }
            push_indent(&mut out, depth);
            out.push_str(&comment);
            out.push('\n');
            continue;
        }
        match ch {
            '{' => {
                let sel = line_buf.trim();
                push_indent(&mut out, depth);
                if !sel.is_empty() {
                    out.push_str(sel);
                    out.push(' ');
                }
                out.push_str("{\n");
                line_buf.clear();
                depth = depth.saturating_add(1);
            }
            '}' => {
                flush_line(&mut line_buf, &mut out, depth);
                depth = depth.saturating_sub(1);
                push_indent(&mut out, depth);
                out.push_str("}\n");
            }
            ';' => {
                line_buf.push(';');
                flush_line(&mut line_buf, &mut out, depth);
            }
            '\n' | '\r' => {
                if !line_buf.ends_with(' ') && !line_buf.is_empty() {
                    line_buf.push(' ');
                }
            }
            _ => line_buf.push(ch),
        }
    }
    flush_line(&mut line_buf, &mut out, depth);
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Formats single-line/minified JavaScript with clean statement & block breaks while leaving
/// already multi-line formatted scripts untouched.
fn pretty_print_js_if_minified(src: &str) -> String {
    let trimmed = src.trim();
    let max_line = trimmed.lines().map(str::len).max().unwrap_or(0);
    if trimmed.lines().count() > 3 && max_line < 180 {
        return trimmed.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len() + trimmed.len() / 5);
    let mut depth: usize = 0;
    let mut chars = trimmed.chars().peekable();
    let mut in_quote: Option<char> = None;
    let mut paren_depth: usize = 0;
    let mut line_buf = String::new();

    let flush = |buf: &mut String, out: &mut String, d: usize| {
        let t = buf.trim();
        if !t.is_empty() {
            push_indent(out, d);
            out.push_str(t);
            out.push('\n');
        }
        buf.clear();
    };

    while let Some(ch) = chars.next() {
        if let Some(q) = in_quote {
            line_buf.push(ch);
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                line_buf.push(next);
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            in_quote = Some(ch);
            line_buf.push(ch);
            continue;
        }
        match ch {
            '(' => {
                paren_depth = paren_depth.saturating_add(1);
                line_buf.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                line_buf.push(ch);
            }
            '{' => {
                line_buf.push('{');
                flush(&mut line_buf, &mut out, depth);
                depth = depth.saturating_add(1);
            }
            '}' => {
                flush(&mut line_buf, &mut out, depth);
                depth = depth.saturating_sub(1);
                if matches!(chars.peek(), Some(';' | ',' | ')')) {
                    let next = chars.next().unwrap();
                    push_indent(&mut out, depth);
                    out.push('}');
                    out.push(next);
                    out.push('\n');
                } else {
                    push_indent(&mut out, depth);
                    out.push_str("}\n");
                }
            }
            ';' if paren_depth == 0 => {
                line_buf.push(';');
                flush(&mut line_buf, &mut out, depth);
            }
            '\n' | '\r' => {
                flush(&mut line_buf, &mut out, depth);
            }
            _ => line_buf.push(ch),
        }
    }
    flush(&mut line_buf, &mut out, depth);
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Splits `application/x-www-form-urlencoded` bodies onto one `key=value` pair per line.
fn pretty_print_form_urlencoded(src: &str) -> String {
    let trimmed = src.trim();
    if !trimmed.contains('&') {
        return trimmed.to_owned();
    }
    trimmed.split('&').collect::<Vec<_>>().join("\n&")
}

fn push_shell_quoted(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

fn starts_with_http_scheme(s: &str) -> bool {
    (s.len() >= 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"http://"))
        || (s.len() >= 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"https://"))
}

fn format_target_url(target: &TargetEndpoint, req_target: &str) -> String {
    if starts_with_http_scheme(req_target) {
        return req_target.to_string();
    }

    let is_default_port = (target.scheme.eq_ignore_ascii_case("http") && target.port == 80)
        || (target.scheme.eq_ignore_ascii_case("https") && target.port == 443);
    let needs_brackets = target.host.contains(':') && !target.host.starts_with('[');

    let mut url = String::with_capacity(
        target.scheme.len() + target.host.len() + req_target.len() + 16,
    );
    url.push_str(&target.scheme);
    url.push_str("://");
    if needs_brackets {
        url.push('[');
        url.push_str(&target.host);
        url.push(']');
    } else {
        url.push_str(&target.host);
    }
    if !is_default_port {
        let _ = write!(url, ":{}", target.port);
    }

    if req_target == "*" {
        return url;
    }
    if req_target.is_empty() {
        url.push('/');
    } else if req_target.starts_with('/') {
        url.push_str(req_target);
    } else {
        url.push('/');
        url.push_str(req_target);
    }
    url
}

/// Converts a raw HTTP request and target endpoint into a shell-escaped `curl` command.
pub fn to_curl_command(target: &TargetEndpoint, req: &RawHttpRequest) -> String {
    let mut out = String::with_capacity(req.raw_head.len() + req.body.len() + 64);
    out.push_str("curl");

    if !req.method.eq_ignore_ascii_case("GET") || !req.body.is_empty() {
        out.push_str(" -X ");
        if !req.method.is_empty()
            && req
                .method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            out.push_str(&req.method);
        } else {
            push_shell_quoted(&mut out, &req.method);
        }
    }

    if req.target == "*" {
        out.push_str(" --request-target '*'");
    }

    let url = format_target_url(target, &req.target);
    out.push(' ');
    push_shell_quoted(&mut out, &url);

    let head_lossy = String::from_utf8_lossy(&req.raw_head);
    for raw_line in head_lossy.split('\n').skip(1) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name_trimmed = name.trim();
        let value_trimmed = value.trim();
        if name_trimmed.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if name_trimmed.eq_ignore_ascii_case("content-length")
            && (!req.body.is_empty() || value_trimmed != "0")
        {
            continue;
        }
        out.push_str(" -H ");
        out.push('\'');
        for part in [name_trimmed, ": ", value_trimmed] {
            for ch in part.chars() {
                if ch == '\'' {
                    out.push_str("'\\''");
                } else {
                    out.push(ch);
                }
            }
        }
        out.push('\'');
    }

    if !req.body.is_empty() {
        if let Ok(text) = std::str::from_utf8(&req.body)
            && !text.contains('\0')
        {
            out.push_str(" --data-raw ");
            push_shell_quoted(&mut out, text);
        } else {
            out.push_str(" --data-binary $'");
            for &b in &req.body {
                let _ = write!(out, "\\x{b:02x}");
            }
            out.push('\'');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    /// Yields at most 1 byte per poll to test incremental header/body boundary framing.
    struct OneByteReader<'a>(&'a [u8]);

    impl AsyncRead for OneByteReader<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some((&first, rest)) = self.0.split_first() {
                buf.put_slice(&[first]);
                self.0 = rest;
            }
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn preserves_header_casing_order_and_handles_head_204_followed_by_chunked() {
        let raw_req = b"POST /v1/Items?a=1 HTTP/1.1\r\nX-Custom-AbC: Val1\r\nHost: api.test\r\nContent-Length: 5\r\n\r\nhello";
        let mut req_reader = Cursor::new(raw_req.as_slice());
        let (req, truncated) = read_raw_request(&mut req_reader, MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("request parse should succeed")
            .expect("request should not be EOF");

        assert!(!truncated);
        assert_eq!(
            req.raw_head,
            b"POST /v1/Items?a=1 HTTP/1.1\r\nX-Custom-AbC: Val1\r\nHost: api.test\r\nContent-Length: 5"
        );
        assert_eq!(req.body, b"hello");
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/v1/Items?a=1");
        assert_eq!(req.version, "HTTP/1.1");
        assert_eq!(req.host_header.as_deref(), Some("api.test"));
        assert_eq!(req.content_length, Some(5));
        assert!(!req.is_chunked);
        assert!(req.keep_alive);

        // Two back-to-back responses: 204 followed by chunked 200.
        let stream_204 = concat!(
            "HTTP/1.1 204 No Content\r\nX-A: 1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        );
        let mut resp_reader = Cursor::new(stream_204.as_bytes());
        let r1 = read_raw_response(&mut resp_reader, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("204 response should parse");
        assert_eq!(r1.status_code, 204);
        assert!(r1.body.is_empty());
        assert!(r1.keep_alive);
        assert!(!r1.is_upgrade_101);

        let r2 = read_raw_response(&mut resp_reader, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("chunked response should parse");
        assert_eq!(r2.status_code, 200);
        assert!(r2.is_chunked);
        assert_eq!(r2.body, b"hello");

        // HEAD response with Content-Length: 999 followed by chunked 200.
        let stream_head = concat!(
            "HTTP/1.1 200 OK\r\nContent-Length: 999\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        );
        let mut head_reader = Cursor::new(stream_head.as_bytes());
        let h1 = read_raw_response(&mut head_reader, "HEAD", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("HEAD response should parse");
        assert_eq!(h1.status_code, 200);
        assert!(h1.body.is_empty());

        let h2 = read_raw_response(&mut head_reader, "GET", MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("response after HEAD should parse");
        assert_eq!(h2.status_code, 200);
        assert_eq!(h2.body, b"hello");

        // Byte-by-byte stream delivery splits CRLFCRLF across reads.
        let mut slow = tokio::io::BufReader::new(OneByteReader(raw_req));
        let (slow_req, _) = read_raw_request(&mut slow, MAX_CAPTURE_BODY_BYTES)
            .await
            .expect("1-byte stream parse")
            .expect("not EOF");
        assert_eq!(slow_req.raw_head, req.raw_head);
        assert_eq!(slow_req.body, b"hello");
    }

    #[test]
    fn auto_content_length_updates_without_reordering_or_lowercasing_headers() {
        let head = "X-Foo: bar\nContent-Length: 1\nHost: a.test";
        let updated = apply_auto_content_length(head, b"hello", false);
        assert_eq!(updated, "X-Foo: bar\r\nContent-Length: 5\r\nHost: a.test");

        let chunked_head = "POST /up HTTP/1.1\nX-AbC: 1\nTransfer-Encoding: chunked\nHost: a.test";
        let stripped = apply_auto_content_length(chunked_head, b"hello", true);
        assert_eq!(
            stripped,
            "POST /up HTTP/1.1\r\nX-AbC: 1\r\nHost: a.test\r\nContent-Length: 5"
        );
    }

    #[test]
    fn decompress_and_pretty_prints_gzip_json_and_builds_curl() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(br#"{"a":1}"#).expect("gzip write");
        let gz = encoder.finish().expect("gzip finish");

        let raw_head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip";
        let pretty = format_pretty_message(raw_head, &gz, Some("application/json"), Some("gzip"));
        assert!(pretty.contains("HTTP/1.1 200 OK"));
        assert!(pretty.contains("{\n  \"a\": 1\n}"));

        // Minified HTML is indented cleanly across multiple lines with void tags preserved.
        let html_head = b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8";
        let html_body = b"<!doctype html><html lang=en><head><meta charset=utf-8><title>Hi</title></head><body><div class=\"main\"><p>hello</p></div></body></html>";
        let pretty_html =
            format_pretty_message(html_head, html_body, Some("text/html; charset=utf-8"), None);
        assert!(
            pretty_html.contains("<!doctype html>\n<html lang=en>\n  <head>\n    <meta charset=utf-8>\n    <title>Hi</title>\n  </head>"),
            "unexpected pretty HTML:\n{pretty_html}"
        );
        assert!(pretty_html.contains("    <div class=\"main\">\n      <p>hello</p>\n    </div>"));

        // Form-urlencoded splits cleanly per parameter.
        let form = format_pretty_message(
            b"POST /login HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded",
            b"user=admin&remember=1",
            Some("application/x-www-form-urlencoded"),
            None,
        );
        assert!(form.contains("user=admin\n&remember=1"));

        let target = TargetEndpoint {
            scheme: "https".to_string(),
            host: "api.example.com".to_string(),
            port: 443,
        };
        let req = RawHttpRequest {
            raw_head:
                b"POST /v1/login HTTP/1.1\r\nHost: api.example.com\r\nX-Token: a'b\r\nContent-Length: 7"
                    .to_vec(),
            body: br#"{"a":1}"#.to_vec(),
            method: "POST".to_string(),
            target: "/v1/login".to_string(),
            version: "HTTP/1.1".to_string(),
            host_header: Some("api.example.com".to_string()),
            content_length: Some(7),
            is_chunked: false,
            keep_alive: true,
        };
        let curl = to_curl_command(&target, &req);
        assert!(curl.starts_with("curl "));
        assert!(curl.contains("-X POST"));
        assert!(curl.contains("'https://api.example.com/v1/login'"));
        assert!(curl.contains("-H 'X-Token: a'\\''b'"));
        assert!(curl.contains("--data-raw '{\"a\":1}'"));
    }

    #[tokio::test]
    async fn handles_100_continue_101_upgrade_304_clean_eof_and_truncation() {
        let mut empty = Cursor::new(b"".as_slice());
        assert!(
            read_raw_request(&mut empty, MAX_CAPTURE_BODY_BYTES)
                .await
                .expect("clean EOF")
                .is_none()
        );

        let interim = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok",
        );
        let r = read_raw_response(&mut Cursor::new(interim.as_bytes()), "POST", 1024)
            .await
            .expect("100 continue followed by 201");
        assert_eq!(r.status_code, 201);
        assert_eq!(r.reason, "Created");
        assert_eq!(r.body, b"ok");

        let upgrade =
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let u = read_raw_response(&mut Cursor::new(upgrade.as_bytes()), "GET", 1024)
            .await
            .expect("101 upgrade");
        assert_eq!(u.status_code, 101);
        assert!(u.is_upgrade_101);
        assert!(!u.keep_alive);
        assert!(u.body.is_empty());

        let r304 = concat!(
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 100\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi",
        );
        let mut r304_reader = Cursor::new(r304.as_bytes());
        let first = read_raw_response(&mut r304_reader, "GET", 1024)
            .await
            .expect("304");
        assert!(first.body.is_empty());
        let second = read_raw_response(&mut r304_reader, "GET", 1024)
            .await
            .expect("after 304");
        assert_eq!(second.body, b"hi");

        // Truncation drains remaining framed bytes on keep-alive connection.
        let truncated_stream = concat!(
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
        );
        let mut tr_reader = Cursor::new(truncated_stream.as_bytes());
        let t1 = read_raw_response(&mut tr_reader, "GET", 4)
            .await
            .expect("truncated response");
        assert!(t1.truncated);
        assert_eq!(t1.body, b"0123");
        let t2 = read_raw_response(&mut tr_reader, "GET", 1024)
            .await
            .expect("next response after truncation");
        assert_eq!(t2.body, b"ok");
    }

    #[test]
    fn parses_raw_head_bytes_and_dechunks_with_extensions_and_trailers() {
        let (head, body) =
            parse_raw_head_bytes(b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\nbody\r\n\r\nmore")
                .expect("split CRLF");
        assert_eq!(head, b"GET / HTTP/1.1\r\nHost: a.test");
        assert_eq!(body, b"body\r\n\r\nmore");

        let (head_lf, body_lf) =
            parse_raw_head_bytes(b"GET / HTTP/1.1\nHost: a.test\n\nxy").expect("split LF");
        assert_eq!(head_lf, b"GET / HTTP/1.1\nHost: a.test");
        assert_eq!(body_lf, b"xy");

        assert!(parse_raw_head_bytes(b"GET / HTTP/1.1\r\nHost: a.test").is_err());

        let chunked = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: yes\r\n\r\n";
        assert_eq!(dechunk_bytes(chunked).expect("dechunk"), b"hello world");
    }

    #[test]
    fn decompresses_deflate_and_brotli_and_handles_invalid_safely() {
        use flate2::write::{DeflateEncoder, ZlibEncoder};

        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(b"zlib-ok").expect("zlib write");
        let zlib_bytes = zlib.finish().expect("zlib finish");
        assert_eq!(
            decompress_body(&zlib_bytes, Some("deflate")).as_deref(),
            Some(b"zlib-ok".as_slice())
        );

        let mut raw_deflate = DeflateEncoder::new(Vec::new(), Compression::default());
        raw_deflate.write_all(b"raw-ok").expect("deflate write");
        let deflate_bytes = raw_deflate.finish().expect("deflate finish");
        assert_eq!(
            decompress_body(&deflate_bytes, Some("deflate")).as_deref(),
            Some(b"raw-ok".as_slice())
        );

        let mut br_out = Vec::new();
        {
            let mut br = brotli::CompressorWriter::new(&mut br_out, 4096, 4, 22);
            br.write_all(b"brotli-ok").expect("br write");
        }
        assert_eq!(
            decompress_body(&br_out, Some("br")).as_deref(),
            Some(b"brotli-ok".as_slice())
        );

        assert_eq!(decompress_body(b"not-gzip", Some("gzip")), None);
        assert_eq!(decompress_body(b"plain", Some("identity")), None);
        assert_eq!(decompress_body(b"plain", None), None);
    }

    #[tokio::test]
    async fn chunked_line_limits_midline_eof_and_dechunk_trailers_are_enforced() {
        // Mid-line EOF on chunk size line must return UnexpectedEof (not Ok).
        let mut mid_eof = Cursor::new(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5".as_slice());
        let err = read_raw_response(&mut mid_eof, "GET", 1024)
            .await
            .expect_err("mid-line EOF must fail");
        assert!(matches!(err, WireError::UnexpectedEof));

        // Oversized chunk-size line must fail cleanly.
        let mut huge_size_line = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;".to_vec();
        huge_size_line.extend(std::iter::repeat_n(b'a', MAX_CHUNK_SIZE_LINE_BYTES));
        huge_size_line.extend_from_slice(b"\r\nhello\r\n0\r\n\r\n");
        let err = read_raw_response(&mut Cursor::new(huge_size_line), "GET", 1024)
            .await
            .expect_err("oversized chunk-size line must fail");
        assert!(matches!(err, WireError::InvalidChunkedEncoding(_)));

        // Oversized total trailer block in read_chunked_body must fail with HeaderTooLarge.
        let mut huge_trailers = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n".to_vec();
        let line = format!("X-Pad: {}\r\n", "a".repeat(1024));
        for _ in 0..((MAX_HEADER_BYTES / line.len()) + 2) {
            huge_trailers.extend_from_slice(line.as_bytes());
        }
        huge_trailers.extend_from_slice(b"\r\n");
        let err = read_raw_response(&mut Cursor::new(huge_trailers), "GET", 1024)
            .await
            .expect_err("oversized trailers must fail");
        assert!(matches!(err, WireError::HeaderTooLarge(_)));

        // dechunk_bytes must reject truncated or unterminated trailer sections after 0 chunk.
        assert!(matches!(
            dechunk_bytes(b"5\r\nhello\r\n0\r\n"),
            Err(WireError::InvalidChunkedEncoding(_))
        ));
        assert!(matches!(
            dechunk_bytes(b"0\r\nX-Trailer: 1\r\n"),
            Err(WireError::InvalidChunkedEncoding(_))
        ));
        assert!(matches!(
            dechunk_bytes(b"0\r\nX-Trailer: 1"),
            Err(WireError::InvalidChunkedEncoding(_))
        ));
        assert_eq!(
            dechunk_bytes(b"0\r\nX-Trailer: 1\r\n\r\n").expect("valid trailer terminator"),
            b""
        );
    }

    #[tokio::test]
    async fn strict_framing_rejects_plus_lengths_non_final_chunked_and_closes_te_cl() {
        // Leading '+' in Content-Length must be rejected.
        let plus_cl = b"POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: +5\r\n\r\nhello";
        let err = read_raw_request(&mut Cursor::new(plus_cl.as_slice()), 1024)
            .await
            .expect_err("leading '+' in Content-Length must fail");
        assert!(matches!(err, WireError::InvalidContentLength(_)));

        // Leading '+' in chunk size must be rejected in both dechunk_bytes and async reader.
        assert!(matches!(
            dechunk_bytes(b"+5\r\nhello\r\n0\r\n\r\n"),
            Err(WireError::InvalidChunkedEncoding(_))
        ));
        let plus_chunk = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n";
        assert!(matches!(
            read_raw_response(&mut Cursor::new(plus_chunk.as_slice()), "GET", 1024).await,
            Err(WireError::InvalidChunkedEncoding(_))
        ));

        // Non-final chunked Transfer-Encoding on request must be rejected.
        let non_final_req =
            b"POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked, gzip\r\n\r\n0\r\n\r\n";
        assert!(matches!(
            read_raw_request(&mut Cursor::new(non_final_req.as_slice()), 1024).await,
            Err(WireError::InvalidChunkedEncoding(_))
        ));

        // Stacked Transfer-Encoding headers with chunked NOT last must also fail on request.
        let stacked_non_final_req = b"POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: gzip\r\n\r\n";
        assert!(matches!(
            read_raw_request(&mut Cursor::new(stacked_non_final_req.as_slice()), 1024).await,
            Err(WireError::InvalidChunkedEncoding(_))
        ));

        // Non-final chunked on response reads close-delimited and disables keep-alive.
        let non_final_resp =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n\r\nraw-bytes";
        let resp = read_raw_response(&mut Cursor::new(non_final_resp.as_slice()), "GET", 1024)
            .await
            .expect("non-final TE response falls back to close-delimited");
        assert!(!resp.is_chunked);
        assert!(!resp.keep_alive);
        assert_eq!(resp.body, b"raw-bytes");

        // Both Transfer-Encoding: chunked and Content-Length must force keep_alive = false.
        let te_cl_req = b"POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let (req, _) = read_raw_request(&mut Cursor::new(te_cl_req.as_slice()), 1024)
            .await
            .expect("TE+CL request parses")
            .expect("not EOF");
        assert!(req.is_chunked);
        assert!(!req.keep_alive);
        assert_eq!(req.body, b"hello");

        let te_cl_resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let resp = read_raw_response(&mut Cursor::new(te_cl_resp.as_slice()), "GET", 1024)
            .await
            .expect("TE+CL response parses");
        assert!(resp.is_chunked);
        assert!(!resp.keep_alive);
        assert_eq!(resp.body, b"hello");
    }

    #[test]
    fn to_curl_command_escapes_unusual_http_method() {
        let target = TargetEndpoint {
            scheme: "https".to_string(),
            host: "example.com".to_string(),
            port: 443,
        };
        let req = RawHttpRequest {
            raw_head: b"GET / HTTP/1.1\r\nHost: example.com".to_vec(),
            body: Vec::new(),
            method: "POST; echo 'pwn'".to_string(),
            target: "/".to_string(),
            version: "HTTP/1.1".to_string(),
            host_header: Some("example.com".to_string()),
            content_length: None,
            is_chunked: false,
            keep_alive: true,
        };
        let curl = to_curl_command(&target, &req);
        assert!(curl.contains("-X 'POST; echo '\\''pwn'\\'''"));

        let safe_hyphen = RawHttpRequest {
            method: "M-SEARCH".to_string(),
            ..req
        };
        assert!(to_curl_command(&target, &safe_hyphen).contains("-X M-SEARCH "));
    }

    #[test]
    fn split_head_and_body_returns_borrowed_slices() {
        let crlf = b"HTTP/1.1 200 OK\r\nHost: a.test\r\n\r\nbody-data";
        let (head, body) = split_head_and_body(crlf).expect("CRLF split");
        assert_eq!(head, b"HTTP/1.1 200 OK\r\nHost: a.test");
        assert_eq!(body, b"body-data");
        assert_eq!(head.as_ptr(), crlf.as_ptr());
        assert_eq!(body.as_ptr(), unsafe { crlf.as_ptr().add(33) });

        let lf = b"GET / HTTP/1.1\nHost: a.test\n\nhello";
        let (head, body) = split_head_and_body(lf).expect("LF split");
        assert_eq!(head, b"GET / HTTP/1.1\nHost: a.test");
        assert_eq!(body, b"hello");

        let cr_lf_lf = b"GET / HTTP/1.1\r\n\n";
        let (head, body) = split_head_and_body(cr_lf_lf).expect("CRLF+LF split");
        assert_eq!(head, b"GET / HTTP/1.1");
        assert!(body.is_empty());

        assert!(split_head_and_body(b"GET / HTTP/1.1\r\nHost: a.test").is_none());
    }

    #[test]
    fn decompress_body_prefix_stops_cleanly_at_limit() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"0123456789abcdef_trailing_data")
            .expect("gzip write");
        let gz = encoder.finish().expect("gzip finish");

        let prefix = decompress_body_prefix(&gz, Some("gzip"), 16).expect("gzip prefix");
        assert_eq!(prefix, b"0123456789abcdef");

        let empty = decompress_body_prefix(&gz, Some("gzip"), 0).expect("zero prefix");
        assert!(empty.is_empty());

        assert!(decompress_body_prefix(&gz, Some("zstd"), 16).is_none());
        assert!(decompress_body_prefix(b"not-gzip", Some("gzip"), 16).is_none());

        // Raw deflate fallback works with prefix streaming too.
        let mut raw_deflate = flate2::write::DeflateEncoder::new(Vec::new(), Compression::default());
        raw_deflate
            .write_all(b"deflate_prefix_and_more")
            .expect("deflate write");
        let deflated = raw_deflate.finish().expect("deflate finish");
        let def_prefix =
            decompress_body_prefix(&deflated, Some("deflate"), 14).expect("deflate prefix");
        assert_eq!(def_prefix, b"deflate_prefix");
    }

    #[test]
    fn parse_chunk_size_allows_non_utf8_in_chunk_extension() {
        let line = b"1a;ext=\"\xff\xfe\"";
        assert_eq!(parse_chunk_size(line).expect("non-utf8 ext allowed"), 0x1a);

        // Non-UTF-8 before `;` is still rejected.
        assert!(matches!(
            parse_chunk_size(b"1\xff;ext=ok"),
            Err(WireError::InvalidChunkedEncoding(_))
        ));
    }

    #[test]
    fn apply_auto_content_length_handles_empty_head_and_compound_transfer_encoding() {
        assert_eq!(apply_auto_content_length("", b"hello", false), "");
        assert_eq!(apply_auto_content_length("", b"hello", true), "");
        assert_eq!(apply_auto_content_length("\r\n\r\n", b"hello", true), "");

        // `Transfer-Encoding: gzip, chunked` strips `chunked` and must NOT emit Content-Length
        // alongside the remaining `Transfer-Encoding: gzip`.
        let compound = "POST /up HTTP/1.1\nHost: a.test\nTransfer-Encoding: gzip, chunked";
        assert_eq!(
            apply_auto_content_length(compound, b"hello", true),
            "POST /up HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: gzip"
        );

        // Even if an existing Content-Length was present, remaining Transfer-Encoding suppresses it.
        let compound_with_cl =
            "POST /up HTTP/1.1\nContent-Length: 99\nTransfer-Encoding: gzip, chunked\nHost: a.test";
        assert_eq!(
            apply_auto_content_length(compound_with_cl, b"hello", true),
            "POST /up HTTP/1.1\r\nTransfer-Encoding: gzip\r\nHost: a.test"
        );

        // When strip_chunked is false and TE remains, do not append Content-Length.
        let keep_chunked = "POST /up HTTP/1.1\nTransfer-Encoding: chunked\nHost: a.test";
        assert_eq!(
            apply_auto_content_length(keep_chunked, b"5\r\nhello\r\n0\r\n\r\n", false),
            "POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\nHost: a.test"
        );

        // Pure chunked with empty body becomes Content-Length: 0 when stripped.
        assert_eq!(
            apply_auto_content_length(keep_chunked, b"", true),
            "POST /up HTTP/1.1\r\nHost: a.test\r\nContent-Length: 0"
        );
    }

    #[test]
    fn to_curl_command_handles_options_asterisk_empty_chunked_and_get_with_body() {
        let target = TargetEndpoint {
            scheme: "https".to_string(),
            host: "api.example.com".to_string(),
            port: 443,
        };

        // OPTIONS * uses --request-target '*' and origin URL without `/*`.
        let options_req = RawHttpRequest {
            raw_head: b"OPTIONS * HTTP/1.1\r\nHost: api.example.com".to_vec(),
            body: Vec::new(),
            method: "OPTIONS".to_string(),
            target: "*".to_string(),
            version: "HTTP/1.1".to_string(),
            host_header: Some("api.example.com".to_string()),
            content_length: None,
            is_chunked: false,
            keep_alive: true,
        };
        let options_curl = to_curl_command(&target, &options_req);
        assert!(options_curl.contains("-X OPTIONS"));
        assert!(options_curl.contains("--request-target '*'"));
        assert!(options_curl.contains("'https://api.example.com'"));
        assert!(!options_curl.contains("/*"));

        // Empty body with Transfer-Encoding: chunked must NOT emit Transfer-Encoding header.
        let empty_chunked = RawHttpRequest {
            raw_head:
                b"POST /empty HTTP/1.1\r\nHost: api.example.com\r\nTransfer-Encoding: chunked\r\nX-A: 1"
                    .to_vec(),
            body: Vec::new(),
            method: "POST".to_string(),
            target: "/empty".to_string(),
            version: "HTTP/1.1".to_string(),
            host_header: Some("api.example.com".to_string()),
            content_length: None,
            is_chunked: true,
            keep_alive: true,
        };
        let empty_chunked_curl = to_curl_command(&target, &empty_chunked);
        assert!(!empty_chunked_curl.to_ascii_lowercase().contains("transfer-encoding"));
        assert!(empty_chunked_curl.contains("-H 'X-A: 1'"));

        // GET with non-empty body must keep explicit -X GET so curl does not switch to POST.
        let get_with_body = RawHttpRequest {
            raw_head: b"GET /search HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 4".to_vec(),
            body: b"q=hi".to_vec(),
            method: "GET".to_string(),
            target: "/search".to_string(),
            version: "HTTP/1.1".to_string(),
            host_header: Some("api.example.com".to_string()),
            content_length: Some(4),
            is_chunked: false,
            keep_alive: true,
        };
        let get_body_curl = to_curl_command(&target, &get_with_body);
        assert!(get_body_curl.contains("-X GET "));
        assert!(get_body_curl.contains("--data-raw 'q=hi'"));
    }

    #[tokio::test]
    async fn huge_content_length_eof_does_not_overallocate_and_over_64k_headers_parse() {
        // Huge declared Content-Length with immediate EOF fails cleanly without eagerly allocating 10 MiB.
        let truncated_req = b"POST /big HTTP/1.1\r\nHost: a.test\r\nContent-Length: 10485760\r\n\r\nabc";
        let err = read_raw_request(&mut Cursor::new(truncated_req.as_slice()), MAX_CAPTURE_BODY_BYTES)
            .await
            .expect_err("truncated huge Content-Length must fail with UnexpectedEof");
        assert!(matches!(err, WireError::UnexpectedEof));

        // Request with > INITIAL_HEADERS (e.g. 80 headers) falls back cleanly from stack array to heap Vec.
        let mut many_headers = String::from("GET /many HTTP/1.1\r\nHost: a.test\r\n");
        for i in 0..80 {
            let _ = write!(many_headers, "X-H-{i}: val-{i}\r\n");
        }
        many_headers.push_str("\r\n");
        let (req, truncated) =
            read_raw_request(&mut Cursor::new(many_headers.as_bytes()), 1024)
                .await
                .expect("80 headers should parse")
                .expect("not EOF");
        assert!(!truncated);
        assert_eq!(req.host_header.as_deref(), Some("a.test"));
    }

    #[test]
    fn decompress_body_and_prefix_handle_multi_member_gzip_streams() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut combined = Vec::new();
        for part in [b"hello ".as_slice(), b"multi-member gzip!".as_slice()] {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(part).expect("gzip write");
            combined.extend_from_slice(&enc.finish().expect("gzip finish"));
        }

        let full = decompress_body(&combined, Some("gzip")).expect("decompress multi-member");
        assert_eq!(full, b"hello multi-member gzip!");

        let prefix =
            decompress_body_prefix(&combined, Some("gzip"), 1024).expect("prefix multi-member");
        assert_eq!(prefix, b"hello multi-member gzip!");
    }

    #[test]
    fn toggle_request_method_post_to_get_percent_encodes_spaces_and_newlines() {
        let head = "POST /api/items HTTP/1.1\r\nHost: api.test\r\nContent-Type: application/json\r\nContent-Length: 36";
        let body = RequestBody::Utf8("{\n  \"name\": \"a b\",\n  \"pct\": \"100%\"\n}".to_owned());
        let (get_head, get_body) = toggle_request_method(head, &body);
        assert_eq!(get_body, RequestBody::Utf8(String::new()));

        let first_line = get_head.lines().next().expect("request line");
        assert!(first_line.starts_with("GET /api/items?"));
        assert!(first_line.ends_with(" HTTP/1.1"));
        assert_eq!(
            first_line.split_whitespace().count(),
            3,
            "request line must not contain raw spaces or newlines: {first_line:?}"
        );
        let parsed = parse_request_head(get_head.as_bytes()).expect("valid HTTP/1.1 request head");
        assert_eq!(parsed.method, "GET");
        assert!(parsed.target.contains("%20"));
        assert!(parsed.target.contains("%0A"));
        assert!(parsed.target.contains("%25"));

        // Standard urlencoded body preserves `&`, `=`, `+`, and existing `%20`.
        let form = RequestBody::Utf8("a=1&b=hello+world&c=%20".to_owned());
        let (form_head, _) = toggle_request_method("POST /q HTTP/1.1\r\nHost: a.test", &form);
        let parsed_form = parse_request_head(form_head.as_bytes()).expect("valid form GET");
        assert_eq!(parsed_form.target, "/q?a=1&b=hello+world&c=%20");
    }

    #[tokio::test]
    async fn lenient_response_reader_handles_idle_close_delimited_and_duplicate_cl() {
        // 1) Comma-separated identical Content-Length rejected in strict mode, accepted in lenient mode.
        let dup_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\nhello";
        assert!(read_raw_response(&mut Cursor::new(dup_cl.as_slice()), "GET", 1024).await.is_err());
        let ok = read_raw_response_with_options(
            &mut Cursor::new(dup_cl.as_slice()),
            "GET",
            ReadResponseOptions {
                max_body_bytes: 1024,
                idle_timeout: Some(Duration::from_millis(200)),
                lenient_framing: true,
            },
        )
        .await
        .expect("lenient should accept identical comma Content-Length");
        assert_eq!(ok.status_code, 200);
        assert_eq!(ok.body, b"hello");
        assert!(!ok.truncated);

        // Conflicting comma Content-Length must still be rejected even in lenient mode.
        let bad_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 5, 6\r\n\r\nhello";
        assert!(
            read_raw_response_with_options(
                &mut Cursor::new(bad_cl.as_slice()),
                "GET",
                ReadResponseOptions {
                    max_body_bytes: 1024,
                    idle_timeout: Some(Duration::from_millis(200)),
                    lenient_framing: true,
                },
            )
            .await
            .is_err()
        );

        // 2) Close-delimited server that sends headers + body and keeps socket open returns
        //    already-received response on idle_timeout with truncated=true.
        let (mut client, mut server) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            server
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\npartial-ok")
                .await
                .expect("write");
            server.flush().await.expect("flush");
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut reader = tokio::io::BufReader::new(&mut client);
        let partial = read_raw_response_with_options(
            &mut reader,
            "GET",
            ReadResponseOptions {
                max_body_bytes: 1024,
                idle_timeout: Some(Duration::from_millis(80)),
                lenient_framing: true,
            },
        )
        .await
        .expect("idle timeout should return received partial body");
        assert_eq!(partial.status_code, 200);
        assert_eq!(partial.body, b"partial-ok");
        assert!(partial.truncated);
        writer.abort();
    }
}
