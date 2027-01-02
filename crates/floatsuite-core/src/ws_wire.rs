//! Pure-Rust RFC 6455 WebSocket framing, fragmentation reassembly, RFC 7692
//! `permessage-deflate` decompression, and raw-handshake client dialer.
//!
//! Zero external WebSocket crate dependencies — reuses workspace `sha1`, `base64`, `rand`,
//! `flate2`, `tokio`, and `tokio-rustls` so binary footprint stays minimal while preserving
//! Burp-level control over raw handshake headers, masking, opcodes, and frame boundaries.

use std::io::{self, Read as _};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use flate2::read::DeflateDecoder;
use rand::RngCore as _;
use rustls::pki_types::ServerName;
use sha1::{Digest as _, Sha1};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RawHttpResponse, TargetEndpoint, normalize_head_crlf,
    parse_response_head, read_head_bytes,
};
use crate::repeater::{SendOptions, build_tls_client_config};

/// RFC 6455 Section 1.3 WebSocket GUID used for `Sec-WebSocket-Accept`.
const WS_ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Default maximum single WebSocket frame / reassembled message size captured in memory (10 MiB).
pub const MAX_WS_CAPTURE_BYTES: usize = MAX_CAPTURE_BODY_BYTES;

/// Direction of a WebSocket frame or message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WsDirection {
    ClientToServer,
    ServerToClient,
}

impl WsDirection {
    pub fn as_i64(self) -> i64 {
        match self {
            Self::ClientToServer => 0,
            Self::ServerToClient => 1,
        }
    }

    pub fn from_i64(v: i64) -> Self {
        if v == 0 {
            Self::ClientToServer
        } else {
            Self::ServerToClient
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::ClientToServer => "C→S",
            Self::ServerToClient => "S→C",
        }
    }
}

/// RFC 6455 frame opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WsOpcode {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
    Other(u8),
}

impl WsOpcode {
    pub fn from_u8(byte: u8) -> Self {
        match byte & 0x0F {
            0x0 => Self::Continuation,
            0x1 => Self::Text,
            0x2 => Self::Binary,
            0x8 => Self::Close,
            0x9 => Self::Ping,
            0xA => Self::Pong,
            other => Self::Other(other),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
            Self::Other(b) => b & 0x0F,
        }
    }

    pub fn is_control(self) -> bool {
        (self.to_u8() & 0x08) != 0
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Continuation => "Cont",
            Self::Text => "Text",
            Self::Binary => "Binary",
            Self::Close => "Close",
            Self::Ping => "Ping",
            Self::Pong => "Pong",
            Self::Other(_) => "Other",
        }
    }
}

/// Single parsed RFC 6455 frame (payload already unmasked when `masked == true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrame {
    pub fin: bool,
    pub rsv1: bool,
    pub rsv2: bool,
    pub rsv3: bool,
    pub opcode: WsOpcode,
    pub masked: bool,
    pub payload: Vec<u8>,
}

/// Errors produced during WebSocket handshake or frame I/O.
#[derive(Debug, Error)]
pub enum WsWireError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("TLS error: {0}")]
    Tls(#[source] io::Error),
    #[error("unsupported WebSocket scheme: {0}")]
    UnsupportedScheme(String),
    #[error("invalid TLS server name {host:?}: {source}")]
    InvalidServerName {
        host: String,
        #[source]
        source: rustls::pki_types::InvalidDnsNameError,
    },
    #[error("WebSocket handshake failed: {0}")]
    Handshake(String),
    #[error("WebSocket frame too large ({0} bytes)")]
    FrameTooLarge(u64),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
}

/// Computes the RFC 6455 `Sec-WebSocket-Accept` value for a client `Sec-WebSocket-Key`.
pub fn compute_ws_accept_key(sec_websocket_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(sec_websocket_key.trim().as_bytes());
    hasher.update(WS_ACCEPT_GUID.as_bytes());
    BASE64_STANDARD.encode(hasher.finalize())
}

/// Generates a fresh RFC 6455 16-byte random base64 `Sec-WebSocket-Key`.
pub fn generate_ws_key() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    BASE64_STANDARD.encode(bytes)
}

/// Returns `true` when raw HTTP/1.1 headers contain `Upgrade: websocket` (case-insensitive,
/// supporting comma-separated token lists such as `Upgrade: h2c, websocket`).
pub fn is_websocket_upgrade_head(raw_head: &[u8]) -> bool {
    let mut lines = raw_head.split(|&b| b == b'\n');
    let _first = lines.next();
    for raw_line in lines {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':')
            && line[..colon].trim_ascii().eq_ignore_ascii_case(b"upgrade")
            && line[colon + 1..]
                .split(|&b| b == b',')
                .any(|tok| tok.trim_ascii().eq_ignore_ascii_case(b"websocket"))
        {
            return true;
        }
    }
    false
}

/// Strips `Sec-WebSocket-Extensions` headers from an HTTP/1.1 upgrade request head so
/// MITM proxy interception negotiates uncompressed plaintext RFC 6455 frames cleanly.
/// Operates directly on raw bytes without UTF-8 lossy conversion so non-UTF-8 headers stay intact.
pub fn strip_ws_extensions_header(raw_head: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw_head.len());
    let mut first = true;
    let mut past_headers = false;
    for raw_line in raw_head.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if !first && !past_headers {
            if line.is_empty() {
                past_headers = true;
            } else if let Some(colon) = line.iter().position(|&b| b == b':')
                && line[..colon]
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"sec-websocket-extensions")
            {
                continue;
            }
        }
        if !first {
            out.extend_from_slice(b"\r\n");
        }
        first = false;
        out.extend_from_slice(line);
    }
    out
}

/// XOR-masks or unmasks `buf` in place using the 4-byte RFC 6455 masking key,
/// processing 8 bytes per iteration via SWAR `u64` operations.
#[inline]
pub fn apply_ws_mask_in_place(buf: &mut [u8], mask: [u8; 4]) {
    let mask64 = u64::from_ne_bytes([
        mask[0], mask[1], mask[2], mask[3], mask[0], mask[1], mask[2], mask[3],
    ]);
    let mut chunks = buf.chunks_exact_mut(8);
    for chunk in &mut chunks {
        let v = u64::from_ne_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        chunk.copy_from_slice(&(v ^ mask64).to_ne_bytes());
    }
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= mask[i & 3];
    }
}

/// Attempts RFC 7692 `permessage-deflate` raw-DEFLATE decompression on a single message payload.
pub fn inflate_permessage_deflate(payload: &[u8], max_out: usize) -> Option<Vec<u8>> {
    const DEFLATE_TAIL: &[u8] = &[0x00, 0x00, 0xff, 0xff];
    let mut decoder = DeflateDecoder::new(io::Read::chain(payload, DEFLATE_TAIL));
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = decoder.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_out {
            let room = max_out.saturating_sub(out.len());
            out.extend_from_slice(&buf[..room]);
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

/// Reads a single RFC 6455 frame from `reader`. Returns `Ok(None)` on clean EOF at frame boundary.
pub async fn read_ws_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload_bytes: usize,
) -> Result<Option<WsFrame>, WsWireError> {
    let mut hdr = [0u8; 2];
    match reader.read(&mut hdr).await {
        Ok(0) => return Ok(None),
        Ok(1) => {
            reader.read_exact(&mut hdr[1..2]).await?;
        }
        Ok(_) => {}
        Err(e) => return Err(WsWireError::Io(e)),
    }

    let fin = (hdr[0] & 0x80) != 0;
    let rsv1 = (hdr[0] & 0x40) != 0;
    let rsv2 = (hdr[0] & 0x20) != 0;
    let rsv3 = (hdr[0] & 0x10) != 0;
    let opcode = WsOpcode::from_u8(hdr[0] & 0x0F);
    let masked = (hdr[1] & 0x80) != 0;
    let len_code = hdr[1] & 0x7F;

    // RFC 6455 §5.5: Control frames MUST NOT be fragmented and MUST have payload length <= 125.
    if opcode.is_control() && (!fin || len_code > 125) {
        return Err(WsWireError::Handshake(format!(
            "invalid RFC 6455 control frame {opcode:?} (fin={fin}, len_code={len_code})"
        )));
    }

    let payload_len: u64 = match len_code {
        0..=125 => u64::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            u64::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            // RFC 6455 §5.2: The most significant bit of a 64-bit payload length MUST be 0.
            if (ext[0] & 0x80) != 0 {
                return Err(WsWireError::Handshake(
                    "invalid RFC 6455 64-bit payload length with MSB set".to_owned(),
                ));
            }
            u64::from_be_bytes(ext)
        }
    };

    if payload_len > max_payload_bytes as u64 {
        return Err(WsWireError::FrameTooLarge(payload_len));
    }

    let mut mask = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask).await?;
    }

    let len = payload_len as usize;
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
        if masked {
            apply_ws_mask_in_place(&mut payload, mask);
        }
    }

    Ok(Some(WsFrame {
        fin,
        rsv1,
        rsv2,
        rsv3,
        opcode,
        masked,
        payload,
    }))
}

/// Encodes an RFC 6455 frame header into `hdr` and returns the number of header bytes written.
#[inline]
fn encode_ws_header(
    hdr: &mut [u8; 10],
    opcode: WsOpcode,
    payload_len: usize,
    mask: bool,
    fin: bool,
    rsv1: bool,
) -> usize {
    hdr[0] = (if fin { 0x80 } else { 0x00 }) | (if rsv1 { 0x40 } else { 0x00 }) | opcode.to_u8();
    let mask_bit = if mask { 0x80 } else { 0x00 };
    if payload_len < 126 {
        hdr[1] = mask_bit | (payload_len as u8);
        2
    } else if payload_len <= u16::MAX as usize {
        hdr[1] = mask_bit | 126;
        hdr[2..4].copy_from_slice(&(payload_len as u16).to_be_bytes());
        4
    } else {
        hdr[1] = mask_bit | 127;
        hdr[2..10].copy_from_slice(&(payload_len as u64).to_be_bytes());
        10
    }
}

/// Encodes an RFC 6455 frame to bytes (`mask = true` for Client→Server, `false` for Server→Client).
pub fn encode_ws_frame(
    opcode: WsOpcode,
    payload: &[u8],
    mask: bool,
    fin: bool,
    rsv1: bool,
) -> Vec<u8> {
    let mut hdr = [0u8; 10];
    let hdr_len = encode_ws_header(&mut hdr, opcode, payload.len(), mask, fin, rsv1);
    let mut out = Vec::with_capacity(hdr_len + if mask { 4 } else { 0 } + payload.len());
    out.extend_from_slice(&hdr[..hdr_len]);

    if mask {
        let mut mask_key = [0u8; 4];
        rand::rng().fill_bytes(&mut mask_key);
        out.extend_from_slice(&mask_key);
        let payload_start = out.len();
        out.extend_from_slice(payload);
        apply_ws_mask_in_place(&mut out[payload_start..], mask_key);
    } else {
        out.extend_from_slice(payload);
    }

    out
}

/// Writes and flushes a single RFC 6455 frame onto `writer`.
///
/// Uses stack buffers for small frames and zero-copy header+payload writes for unmasked frames
/// (all Server→Client frames), eliminating per-frame heap allocations on the hot path.
pub async fn write_ws_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: WsOpcode,
    payload: &[u8],
    mask: bool,
    fin: bool,
    rsv1: bool,
) -> Result<(), WsWireError> {
    const STACK_INLINE_LIMIT: usize = 1024;
    let mut hdr = [0u8; 10];
    let hdr_len = encode_ws_header(&mut hdr, opcode, payload.len(), mask, fin, rsv1);

    if !mask {
        if payload.len() <= STACK_INLINE_LIMIT {
            let mut stack_buf = [0u8; 10 + STACK_INLINE_LIMIT];
            stack_buf[..hdr_len].copy_from_slice(&hdr[..hdr_len]);
            stack_buf[hdr_len..hdr_len + payload.len()].copy_from_slice(payload);
            writer.write_all(&stack_buf[..hdr_len + payload.len()]).await?;
        } else {
            writer.write_all(&hdr[..hdr_len]).await?;
            writer.write_all(payload).await?;
        }
        writer.flush().await?;
        return Ok(());
    }

    if payload.len() <= STACK_INLINE_LIMIT {
        let mut mask_key = [0u8; 4];
        rand::rng().fill_bytes(&mut mask_key);
        let mut stack_buf = [0u8; 14 + STACK_INLINE_LIMIT];
        stack_buf[..hdr_len].copy_from_slice(&hdr[..hdr_len]);
        stack_buf[hdr_len..hdr_len + 4].copy_from_slice(&mask_key);
        let payload_start = hdr_len + 4;
        let total = payload_start + payload.len();
        stack_buf[payload_start..total].copy_from_slice(payload);
        apply_ws_mask_in_place(&mut stack_buf[payload_start..total], mask_key);
        writer.write_all(&stack_buf[..total]).await?;
        writer.flush().await?;
        return Ok(());
    }

    let encoded = encode_ws_frame(opcode, payload, true, fin, rsv1);
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

/// Decodes a WebSocket Close frame payload into `(close_code, reason_text)`.
pub fn parse_close_payload(payload: &[u8]) -> (Option<u16>, String) {
    if payload.len() >= 2 {
        let code = u16::from_be_bytes([payload[0], payload[1]]);
        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
        (Some(code), reason)
    } else {
        (None, String::new())
    }
}

/// Unified TCP or TLS stream for [`WsClientStream`].
pub enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Connected raw-handshake WebSocket client stream split-ready for full-duplex UI Repeater sessions.
pub struct WsClientStream {
    pub reader: BufReader<MaybeTlsStream>,
}

impl WsClientStream {
    /// Splits into buffered reader and underlying stream parts via `tokio::io::split`.
    pub fn into_inner(self) -> BufReader<MaybeTlsStream> {
        self.reader
    }
}

/// Ensures an editable HTTP/1.1 WebSocket Upgrade head has required Upgrade/Connection/Key/Version
/// headers (preserving all user-provided headers, casing, and order) and returns `(wire, key)`.
pub fn prepare_ws_upgrade_head(raw_head_text: &str, target: &TargetEndpoint) -> (Vec<u8>, String) {
    let normalized = normalize_head_crlf(raw_head_text);
    let mut lines: Vec<String> = Vec::new();
    for raw_line in normalized.split("\r\n") {
        if raw_line.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        lines.push(raw_line.to_owned());
    }

    if lines.is_empty() {
        lines.push("GET / HTTP/1.1".to_owned());
    }

    let mut has_host = false;
    let mut has_upgrade = false;
    let mut has_connection = false;
    let mut has_version = false;
    let mut existing_key: Option<String> = None;
    let mut empty_key_indices: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim();
            if k.eq_ignore_ascii_case("host") {
                has_host = true;
            } else if k.eq_ignore_ascii_case("upgrade") {
                has_upgrade = true;
            } else if k.eq_ignore_ascii_case("connection") {
                has_connection = true;
            } else if k.eq_ignore_ascii_case("sec-websocket-version") {
                has_version = true;
            } else if k.eq_ignore_ascii_case("sec-websocket-key") {
                let v = val.trim();
                if v.is_empty() {
                    empty_key_indices.push(idx);
                } else if existing_key.is_none() {
                    existing_key = Some(v.to_owned());
                }
            }
        }
    }

    if !has_host {
        let default_port = if target.scheme.eq_ignore_ascii_case("wss")
            || target.scheme.eq_ignore_ascii_case("https")
        {
            443
        } else {
            80
        };
        let host_fmt = if target.host.contains(':') && !target.host.starts_with('[') {
            format!("[{}]", target.host)
        } else {
            target.host.clone()
        };
        if target.port == default_port {
            lines.push(format!("Host: {host_fmt}"));
        } else {
            lines.push(format!("Host: {host_fmt}:{}", target.port));
        }
    }
    if !has_upgrade {
        lines.push("Upgrade: websocket".to_owned());
    }
    if !has_connection {
        lines.push("Connection: Upgrade".to_owned());
    }
    if !has_version {
        lines.push("Sec-WebSocket-Version: 13".to_owned());
    }
    let key = match existing_key {
        Some(k) => {
            for &idx in empty_key_indices.iter().rev() {
                lines.remove(idx);
            }
            k
        }
        None => {
            let fresh = generate_ws_key();
            if let Some(&first_empty) = empty_key_indices.first() {
                lines[first_empty] = format!("Sec-WebSocket-Key: {fresh}");
                for &idx in empty_key_indices.iter().skip(1).rev() {
                    lines.remove(idx);
                }
            } else {
                lines.push(format!("Sec-WebSocket-Key: {fresh}"));
            }
            fresh
        }
    };

    let mut wire = lines.join("\r\n");
    wire.push_str("\r\n\r\n");
    (wire.into_bytes(), key)
}

/// Dials a `ws://` or `wss://` endpoint with caller-supplied raw HTTP/1.1 Upgrade headers,
/// validates `101 Switching Protocols`, and returns the live stream plus raw handshake response.
pub async fn connect_ws_raw(
    target: &TargetEndpoint,
    raw_upgrade_head: &str,
    opts: SendOptions,
) -> Result<(WsClientStream, RawHttpResponse), WsWireError> {
    let use_tls = if target.scheme.eq_ignore_ascii_case("ws")
        || target.scheme.eq_ignore_ascii_case("http")
    {
        false
    } else if target.scheme.eq_ignore_ascii_case("wss")
        || target.scheme.eq_ignore_ascii_case("https")
    {
        true
    } else {
        return Err(WsWireError::UnsupportedScheme(target.scheme.clone()));
    };

    let host = target
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&target.host);
    let port = target.port;
    let server_name = if use_tls {
        Some(ServerName::try_from(host.to_string()).map_err(|source| {
            WsWireError::InvalidServerName {
                host: target.host.clone(),
                source,
            }
        })?)
    } else {
        None
    };

    let (wire_req, _key) = prepare_ws_upgrade_head(raw_upgrade_head, target);
    let timeout = opts.timeout;

    let handshake_fut = async {
        let tcp = if let Some(rules) = opts.upstream_rules.as_ref() {
            crate::upstream::connect_raw_tcp(host, port, rules).await?
        } else {
            TcpStream::connect((host, port)).await?
        };
        let _ = tcp.set_nodelay(true);

        let mut stream = if let Some(name) = server_name {
            let connector = TlsConnector::from(build_tls_client_config(opts.strict_tls));
            let tls = connector
                .connect(name, tcp)
                .await
                .map_err(WsWireError::Tls)?;
            MaybeTlsStream::Tls(Box::new(tls))
        } else {
            MaybeTlsStream::Plain(tcp)
        };

        stream.write_all(&wire_req).await?;
        stream.flush().await?;

        let mut reader = BufReader::with_capacity(32 * 1024, stream);
        let raw_head = read_head_bytes(&mut reader)
            .await
            .map_err(|e| WsWireError::Handshake(e.to_string()))?
            .ok_or_else(|| {
                WsWireError::Handshake("EOF while waiting for 101 Switching Protocols".to_owned())
            })?;

        Ok::<_, WsWireError>((reader, raw_head))
    };

    let (reader, raw_head) = tokio::time::timeout(timeout, handshake_fut)
        .await
        .map_err(|_| WsWireError::Timeout(timeout))??;

    let parsed = parse_response_head(&raw_head, "GET")
        .map_err(|e| WsWireError::Handshake(e.to_string()))?;
    let resp = RawHttpResponse {
        raw_head: raw_head.clone(),
        body: Vec::new(),
        status_code: parsed.status_code,
        reason: parsed.reason.clone(),
        content_type: parsed.framing.content_type.clone(),
        content_encoding: parsed.framing.content_encoding.clone(),
        is_chunked: parsed.framing.is_chunked,
        keep_alive: parsed.keep_alive,
        is_upgrade_101: parsed.is_upgrade_101,
        truncated: false,
    };

    if parsed.status_code != 101 {
        let first_line = String::from_utf8_lossy(&raw_head)
            .lines()
            .next()
            .unwrap_or("")
            .to_owned();
        return Err(WsWireError::Handshake(format!(
            "服务端未升级到 WebSocket（收到 {}）",
            if first_line.is_empty() {
                format!("HTTP {}", parsed.status_code)
            } else {
                first_line
            }
        )));
    }

    Ok((WsClientStream { reader }, resp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 Section 1.3 official test vector
        assert_eq!(
            compute_ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn strips_ws_extensions_preserving_other_headers() {
        let raw = b"GET /ws HTTP/1.1\r\nHost: demo.test\r\nSec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\nUpgrade: websocket";
        let cleaned = strip_ws_extensions_header(raw);
        let s = String::from_utf8(cleaned).unwrap();
        assert!(!s.to_ascii_lowercase().contains("sec-websocket-extensions"));
        assert!(s.contains("Host: demo.test"));
        assert!(s.contains("Upgrade: websocket"));
    }

    #[tokio::test]
    async fn roundtrips_masked_and_unmasked_ws_frames_including_extended_lengths() {
        let (mut a, mut b) = tokio::io::duplex(256 * 1024);

        let large_text = "x".repeat(70_000);
        write_ws_frame(&mut a, WsOpcode::Text, b"hello", true, true, false)
            .await
            .unwrap();
        write_ws_frame(&mut a, WsOpcode::Binary, large_text.as_bytes(), false, true, false)
            .await
            .unwrap();

        let f1 = read_ws_frame(&mut b, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert!(f1.fin && f1.masked);
        assert_eq!(f1.opcode, WsOpcode::Text);
        assert_eq!(f1.payload, b"hello");

        let f2 = read_ws_frame(&mut b, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert!(f2.fin && !f2.masked);
        assert_eq!(f2.opcode, WsOpcode::Binary);
        assert_eq!(f2.payload.len(), 70_000);
    }

    #[tokio::test]
    async fn connect_ws_raw_completes_handshake_and_exchanges_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let head = read_head_bytes(&mut reader).await.unwrap().unwrap();
            let head_str = String::from_utf8_lossy(&head);
            let key = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_owned())
                })
                .unwrap();
            let accept = compute_ws_accept_key(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            reader.get_mut().flush().await.unwrap();

            let msg = read_ws_frame(&mut reader, MAX_WS_CAPTURE_BYTES)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(msg.opcode, WsOpcode::Text);
            assert_eq!(msg.payload, b"ping-from-client");
            write_ws_frame(
                reader.get_mut(),
                WsOpcode::Text,
                b"pong-from-server",
                false,
                true,
                false,
            )
            .await
            .unwrap();
        });

        let target = TargetEndpoint {
            scheme: "ws".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: addr.port(),
        };
        let (mut ws, handshake) = connect_ws_raw(
            &target,
            &format!("GET /ws/demo HTTP/1.1\nHost: 127.0.0.1:{}\nX-Custom-Case: Yes", addr.port()),
            SendOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(handshake.status_code, 101);

        write_ws_frame(
            ws.reader.get_mut(),
            WsOpcode::Text,
            b"ping-from-client",
            true,
            true,
            false,
        )
        .await
        .unwrap();
        let reply = read_ws_frame(&mut ws.reader, MAX_WS_CAPTURE_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.opcode, WsOpcode::Text);
        assert_eq!(reply.payload, b"pong-from-server");
        server.await.unwrap();
    }

    #[test]
    fn swar_ws_mask_matches_byte_reference_across_all_alignments() {
        let mask = [0x37, 0xFA, 0x21, 0x3D];
        for len in [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 1025, 4099] {
            let orig: Vec<u8> = (0..len).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect();
            let mut expected = orig.clone();
            for (i, b) in expected.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
            let mut actual = orig.clone();
            apply_ws_mask_in_place(&mut actual, mask);
            assert_eq!(actual, expected, "mask mismatch at len {len}");
            // Applying twice restores original bytes.
            apply_ws_mask_in_place(&mut actual, mask);
            assert_eq!(actual, orig, "unmask mismatch at len {len}");
        }
    }

    #[tokio::test]
    async fn read_ws_frame_rejects_invalid_control_frames_and_64bit_msb() {
        // 1) Fragmented Ping control frame (!fin) must be rejected per RFC 6455 §5.5.
        let mut fragmented_ping: &[u8] = &[0x09, 0x02, b'h', b'i'];
        assert!(matches!(
            read_ws_frame(&mut fragmented_ping, MAX_WS_CAPTURE_BYTES).await,
            Err(WsWireError::Handshake(_))
        ));

        // 2) Control frame with payload length > 125 (len_code == 126) must be rejected.
        let mut huge_pong: &[u8] = &[0x8A, 126, 0x01, 0x00];
        assert!(matches!(
            read_ws_frame(&mut huge_pong, MAX_WS_CAPTURE_BYTES).await,
            Err(WsWireError::Handshake(_))
        ));

        // 3) 64-bit payload length with MSB set (0x80...) must be rejected per RFC 6455 §5.2.
        let mut msb_set: &[u8] = &[0x82, 127, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05];
        assert!(matches!(
            read_ws_frame(&mut msb_set, MAX_WS_CAPTURE_BYTES).await,
            Err(WsWireError::Handshake(_))
        ));
    }

    #[test]
    fn upgrade_head_detection_strip_and_prepare_handle_edge_cases() {
        // Comma-separated Upgrade list
        let comma_head = b"GET /ws HTTP/1.1\r\nHost: a.test\r\nUpgrade: h2c, websocket\r\n\r\n";
        assert!(is_websocket_upgrade_head(comma_head));

        // Header-like line in body after blank line must NOT trigger upgrade detection
        let body_spoof = b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\nUpgrade: websocket\r\n";
        assert!(!is_websocket_upgrade_head(body_spoof));

        // strip_ws_extensions_header must preserve non-UTF-8 bytes verbatim (no U+FFFD)
        let raw_non_utf8 = b"GET /ws HTTP/1.1\r\nX-Raw: \xFF\xFE\r\nSec-WebSocket-Extensions: permessage-deflate\r\nUpgrade: websocket";
        let stripped = strip_ws_extensions_header(raw_non_utf8);
        assert!(stripped.windows(2).any(|w| w == [0xFF, 0xFE]));
        assert!(!stripped.windows(3).any(|w| w == [0xEF, 0xBF, 0xBD]));
        assert!(!String::from_utf8_lossy(&stripped)
            .to_ascii_lowercase()
            .contains("sec-websocket-extensions"));

        // prepare_ws_upgrade_head stops at blank line and replaces empty Sec-WebSocket-Key in place
        let target = TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "demo.test".to_owned(),
            port: 443,
        };
        let (wire, key) = prepare_ws_upgrade_head(
            "GET /chat HTTP/1.1\nHost: demo.test\nSec-WebSocket-Key:   \n\nBody-Not-A-Header: 1",
            &target,
        );
        let wire_str = String::from_utf8(wire).unwrap();
        assert!(!wire_str.contains("Body-Not-A-Header"));
        let key_headers: Vec<&str> = wire_str
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("sec-websocket-key:"))
            .collect();
        assert_eq!(key_headers.len(), 1, "must not emit duplicate key headers: {wire_str}");
        assert_eq!(key_headers[0], format!("Sec-WebSocket-Key: {key}"));
    }

    #[test]
    fn inflate_permessage_deflate_decompresses_zero_copy() {
        use flate2::Compression;
        use flate2::write::DeflateEncoder;
        use std::io::Write as _;

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"hello permessage-deflate world!").unwrap();
        let mut compressed = enc.finish().unwrap();
        if compressed.ends_with(&[0x00, 0x00, 0xff, 0xff]) {
            compressed.truncate(compressed.len() - 4);
        }
        let inflated = inflate_permessage_deflate(&compressed, 1024).unwrap();
        assert_eq!(inflated, b"hello permessage-deflate world!");
    }

    #[tokio::test]
    async fn connect_ws_raw_enforces_single_overall_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Server accepts TCP and stalls forever without sending 101.
        let _stall = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let target = TargetEndpoint {
            scheme: "ws".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: addr.port(),
        };
        let started = std::time::Instant::now();
        let res = connect_ws_raw(
            &target,
            "GET /slow HTTP/1.1\nHost: 127.0.0.1",
            SendOptions {
                timeout: Duration::from_millis(120),
                ..Default::default()
            },
        )
        .await;
        assert!(matches!(res, Err(WsWireError::Timeout(_))));
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "overall timeout took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn prepare_ws_upgrade_head_brackets_bare_ipv6_host_header() {
        let default_port_target = TargetEndpoint {
            scheme: "wss".to_owned(),
            host: "::1".to_owned(),
            port: 443,
        };
        let (wire1, _) = prepare_ws_upgrade_head("GET /ws HTTP/1.1", &default_port_target);
        let s1 = String::from_utf8(wire1).unwrap();
        assert!(
            s1.contains("Host: [::1]\r\n"),
            "bare IPv6 on default port must be bracketed: {s1}"
        );

        let custom_port_target = TargetEndpoint {
            scheme: "ws".to_owned(),
            host: "::1".to_owned(),
            port: 9001,
        };
        let (wire2, _) = prepare_ws_upgrade_head("GET /ws HTTP/1.1", &custom_port_target);
        let s2 = String::from_utf8(wire2).unwrap();
        assert!(
            s2.contains("Host: [::1]:9001\r\n"),
            "bare IPv6 on custom port must be bracketed: {s2}"
        );
    }
}
