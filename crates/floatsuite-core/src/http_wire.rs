//! Raw HTTP/1.1 wire framing codec shared by Proxy and Repeater.
//!
//! Uses `httparse` purely to inspect framing headers while keeping `raw_head`
//! bytes verbatim (preserving original header casing, order, and spacing).

use std::io::{Cursor, Read};

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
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
const DRAIN_BUF_SIZE: usize = 16 * 1024;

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
        let mut host_header = None;
        let mut content_length: Option<usize> = None;
        let mut content_type = None;
        let mut content_encoding = None;
        let mut has_transfer_encoding = false;
        let mut last_transfer_coding: Option<String> = None;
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
                if raw_val.is_empty() || !raw_val.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(WireError::InvalidContentLength(format!(
                        "{raw_val:?}: must contain only ASCII digits"
                    )));
                }
                let parsed = raw_val
                    .parse::<usize>()
                    .map_err(|e| WireError::InvalidContentLength(format!("{raw_val:?}: {e}")))?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err(WireError::InvalidContentLength(format!(
                            "conflicting Content-Length values: {prev} vs {parsed}"
                        )));
                    }
                } else {
                    content_length = Some(parsed);
                }
            } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                has_transfer_encoding = true;
                let v = val_str.ok_or_else(|| {
                    WireError::InvalidChunkedEncoding("non-UTF-8 Transfer-Encoding header".into())
                })?;
                for part in v.split(',') {
                    let token = part.trim();
                    if !token.is_empty() {
                        last_transfer_coding = Some(token.to_ascii_lowercase());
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
                content_encoding = match content_encoding {
                    Some(prev) => Some(format!("{prev}, {v}")),
                    None => Some(v.to_string()),
                };
            }
        }

        let is_chunked = last_transfer_coding.as_deref() == Some("chunked");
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
    let mut i = start;
    while i < buf.len() {
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, i + 4));
        }
        if buf[i..].starts_with(b"\n\n") {
            let head_end = if i > 0 && buf[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            return Some((head_end, i + 2));
        }
        i += 1;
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

/// Builds a CRLF-terminated copy of `raw_head` strictly for `httparse`, leaving `raw_head` untouched.
pub fn normalize_head_for_parse(raw_head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw_head.len() + 8);
    let mut prev = 0u8;
    for &b in raw_head {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out.extend_from_slice(b"\r\n\r\n");
    out
}

/// Parses HTTP/1.1 request line and framing headers from `raw_head` without modifying it.
pub fn parse_request_head(raw_head: &[u8]) -> Result<ParsedRequestHead, WireError> {
    let parse_buf = normalize_head_for_parse(raw_head);
    let mut header_cap = INITIAL_HEADERS;
    let (method, target, minor_version, framing) = loop {
        let mut headers = vec![httparse::EMPTY_HEADER; header_cap];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&parse_buf) {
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
                break (method, target, minor, framing);
            }
            Ok(httparse::Status::Partial) => {
                return Err(WireError::InvalidRequest("incomplete request head".into()));
            }
            Err(httparse::Error::TooManyHeaders) if header_cap < MAX_HEADERS => {
                header_cap = (header_cap * 2).min(MAX_HEADERS);
            }
            Err(e) => return Err(WireError::InvalidRequest(e.to_string())),
        }
    };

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

/// Parses HTTP/1.1 response status line and framing headers from `raw_head` without modifying it.
pub fn parse_response_head(
    raw_head: &[u8],
    request_method: &str,
) -> Result<ParsedResponseHead, WireError> {
    let parse_buf = normalize_head_for_parse(raw_head);
    let mut header_cap = INITIAL_HEADERS;
    let (status_code, reason, minor_version, framing) = loop {
        let mut headers = vec![httparse::EMPTY_HEADER; header_cap];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&parse_buf) {
            Ok(httparse::Status::Complete(_)) => {
                let code = resp
                    .code
                    .ok_or_else(|| WireError::InvalidResponse("missing status code".into()))?;
                let reason = resp.reason.unwrap_or("").to_string();
                let minor = resp.version.unwrap_or(1);
                let framing = FramingHeaders::from_httparse(resp.headers)?;
                break (code, reason, minor, framing);
            }
            Ok(httparse::Status::Partial) => {
                return Err(WireError::InvalidResponse("incomplete response head".into()));
            }
            Err(httparse::Error::TooManyHeaders) if header_cap < MAX_HEADERS => {
                header_cap = (header_cap * 2).min(MAX_HEADERS);
            }
            Err(e) => return Err(WireError::InvalidResponse(e.to_string())),
        }
    };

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
    let mut drain = [0u8; DRAIN_BUF_SIZE];

    while remaining > 0 {
        let keep_room = max_body.saturating_sub(out.len());
        if keep_room > 0 {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                return Err(WireError::UnexpectedEof);
            }
            let take = chunk.len().min(remaining).min(keep_room);
            out.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            remaining -= take;
        } else {
            truncated = true;
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                return Err(WireError::UnexpectedEof);
            }
            let take = chunk.len().min(remaining).min(drain.len());
            drain[..take].copy_from_slice(&chunk[..take]);
            reader.consume(take);
            remaining -= take;
        }
    }
    Ok(truncated)
}

/// Parses the hexadecimal chunk size from a chunk size line (ignoring optional `;ext`).
pub fn parse_chunk_size(line: &[u8]) -> Result<usize, WireError> {
    let s = std::str::from_utf8(line)
        .map_err(|_| WireError::InvalidChunkedEncoding("non-UTF-8 chunk size line".into()))?;
    let size_part = s.split(';').next().unwrap_or("").trim();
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
        let mut body = Vec::with_capacity(len.min(max_body));
        let truncated = read_exact_capped(reader, len, &mut body, max_body).await?;
        (body, truncated)
    } else {
        (Vec::new(), false)
    };

    Ok(Some((
        RawHttpRequest {
            raw_head,
            body,
            method: parsed.method,
            target: parsed.target,
            version: format!("HTTP/1.{}", parsed.minor_version),
            host_header: parsed.framing.host_header,
            content_length: parsed.framing.content_length,
            is_chunked: parsed.framing.is_chunked,
            keep_alive: parsed.keep_alive,
        },
        truncated,
    )))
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
            let mut body = Vec::with_capacity(len.min(max_body));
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
    head.trim_end_matches(['\r', '\n'])
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Normalizes header line endings to CRLF and updates `Content-Length` without reordering or
/// changing header name casing.
///
/// When `strip_chunked` is `true`, removes the `chunked` token from `Transfer-Encoding` (dropping
/// the header entirely if it contained only `chunked`).
pub fn apply_auto_content_length(head: &str, body: &[u8], strip_chunked: bool) -> String {
    let trimmed = head.trim_end_matches(['\r', '\n']);
    let mut lines: Vec<String> = Vec::new();
    let mut updated_cl = false;
    let mut stripped_chunked = false;

    for raw_line in trimmed.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((name, value)) = line.split_once(':') {
            let name_trimmed = name.trim();
            if strip_chunked && name_trimmed.eq_ignore_ascii_case("transfer-encoding") {
                let remaining: Vec<&str> = value
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .filter(|t| {
                        if t.eq_ignore_ascii_case("chunked") {
                            stripped_chunked = true;
                            false
                        } else {
                            true
                        }
                    })
                    .collect();
                if remaining.is_empty() {
                    continue;
                }
                lines.push(format!("{name}: {}", remaining.join(", ")));
                continue;
            }

            if name_trimmed.eq_ignore_ascii_case("content-length") {
                if !updated_cl {
                    lines.push(format!("{name}: {}", body.len()));
                    updated_cl = true;
                }
                continue;
            }
        }
        lines.push(line.to_string());
    }

    if !updated_cl && (!body.is_empty() || stripped_chunked) {
        lines.push(format!("Content-Length: {}", body.len()));
    }

    lines.join("\r\n")
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body slice into raw payload bytes.
pub fn dechunk_bytes(chunked: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut pos = 0usize;
    let mut out = Vec::new();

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
    let mut out = Vec::new();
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
    encodings: &[String],
    use_raw_deflate: bool,
) -> Option<Box<dyn Read + 'a>> {
    let mut reader: Box<dyn Read + 'a> = Box::new(Cursor::new(body));
    for enc in encodings.iter().rev() {
        reader = match enc.as_str() {
            "gzip" | "x-gzip" => Box::new(GzDecoder::new(reader)),
            "deflate" if use_raw_deflate => Box::new(DeflateDecoder::new(reader)),
            "deflate" => Box::new(ZlibDecoder::new(reader)),
            "br" => Box::new(brotli::Decompressor::new(reader, 4096)),
            _ => return None,
        };
    }
    Some(reader)
}

fn parse_content_encodings(content_encoding: Option<&str>) -> Option<Vec<String>> {
    let encoding_header = content_encoding?.trim();
    if encoding_header.is_empty() {
        return None;
    }
    let encodings: Vec<String> = encoding_header
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "identity")
        .collect();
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
    let has_deflate = encodings.iter().any(|e| e == "deflate");

    let primary = build_decoder_chain(body, &encodings, false)
        .and_then(|reader| read_prefix(reader, max_bytes));
    if primary.is_some() || !has_deflate {
        return primary;
    }

    build_decoder_chain(body, &encodings, true)
        .and_then(|reader| read_prefix(reader, max_bytes))
}

/// Decompresses `body` according to `Content-Encoding` (`gzip`, `x-gzip`, `deflate`, `br`).
///
/// Returns `None` if no decompression applies or if decompression fails.
pub fn decompress_body(body: &[u8], content_encoding: Option<&str>) -> Option<Vec<u8>> {
    let encodings = parse_content_encodings(content_encoding)?;

    let mut current = body.to_vec();
    for enc in encodings.into_iter().rev() {
        current = match enc.as_str() {
            "gzip" | "x-gzip" => read_capped(GzDecoder::new(Cursor::new(&current)))?,
            "deflate" => read_capped(ZlibDecoder::new(Cursor::new(&current)))
                .or_else(|| read_capped(DeflateDecoder::new(Cursor::new(&current))))?,
            "br" => read_capped(brotli::Decompressor::new(Cursor::new(&current), 4096))?,
            _ => return None,
        };
    }

    Some(current)
}

/// Formats an HTTP head and body for human inspection (decompressing and pretty-printing JSON).
pub fn format_pretty_message(
    raw_head: &[u8],
    body: &[u8],
    content_type: Option<&str>,
    content_encoding: Option<&str>,
) -> String {
    let head_str = String::from_utf8_lossy(raw_head)
        .replace("\r\n", "\n")
        .trim_end_matches('\n')
        .to_string();

    let decompressed = decompress_body(body, content_encoding);
    let effective = decompressed.as_deref().unwrap_or(body);
    if effective.is_empty() {
        return head_str;
    }

    let formatted_body = if let Ok(text) = std::str::from_utf8(effective) {
        let trimmed = text.trim_start();
        let looks_json = content_type
            .map(|ct| ct.to_ascii_lowercase().contains("json"))
            .unwrap_or(false)
            || trimmed.starts_with('{')
            || trimmed.starts_with('[');
        if looks_json
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
            && let Ok(pretty) = serde_json::to_string_pretty(&val)
        {
            pretty
        } else {
            text.to_string()
        }
    } else {
        format!("[binary body: {} bytes]", effective.len())
    };

    format!("{head_str}\n\n{formatted_body}")
}

fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn format_target_url(target: &TargetEndpoint, req_target: &str) -> String {
    if req_target.starts_with("http://") || req_target.starts_with("https://") {
        return req_target.to_string();
    }

    let is_default_port = (target.scheme.eq_ignore_ascii_case("http") && target.port == 80)
        || (target.scheme.eq_ignore_ascii_case("https") && target.port == 443);
    let host = if target.host.contains(':') && !target.host.starts_with('[') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    let authority = if is_default_port {
        host
    } else {
        format!("{host}:{}", target.port)
    };
    let path = if req_target.is_empty() {
        "/"
    } else if req_target.starts_with('/') {
        req_target
    } else {
        return format!("{}://{authority}/{req_target}", target.scheme);
    };
    format!("{}://{authority}{path}", target.scheme)
}

/// Converts a raw HTTP request and target endpoint into a shell-escaped `curl` command.
pub fn to_curl_command(target: &TargetEndpoint, req: &RawHttpRequest) -> String {
    let mut parts = Vec::new();
    parts.push("curl".to_string());

    if !req.method.eq_ignore_ascii_case("GET") {
        let method_token = if !req.method.is_empty()
            && req
                .method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            req.method.clone()
        } else {
            shell_quote(&req.method)
        };
        parts.push(format!("-X {method_token}"));
    }

    let url = format_target_url(target, &req.target);
    parts.push(shell_quote(&url));

    let head_lossy = String::from_utf8_lossy(&req.raw_head);
    for raw_line in head_lossy.split('\n').skip(1) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name_trimmed = name.trim();
        if !req.body.is_empty()
            && (name_trimmed.eq_ignore_ascii_case("content-length")
                || name_trimmed.eq_ignore_ascii_case("transfer-encoding"))
        {
            continue;
        }
        parts.push(format!("-H {}", shell_quote(&format!("{name_trimmed}: {}", value.trim()))));
    }

    if !req.body.is_empty() {
        if let Ok(text) = std::str::from_utf8(&req.body)
            && !text.contains('\0')
        {
            parts.push(format!("--data-raw {}", shell_quote(text)));
        } else {
            let mut hex = String::with_capacity(req.body.len() * 4 + 3);
            hex.push_str("$'");
            for &b in &req.body {
                use std::fmt::Write;
                let _ = write!(hex, "\\x{b:02x}");
            }
            hex.push('\'');
            parts.push(format!("--data-binary {hex}"));
        }
    }

    parts.join(" ")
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
}
