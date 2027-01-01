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

/// Returns `true` when raw HTTP/1.1 headers contain `Upgrade: websocket` (case-insensitive).
pub fn is_websocket_upgrade_head(raw_head: &[u8]) -> bool {
    let head_str = String::from_utf8_lossy(raw_head);
    for line in head_str.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("upgrade")
            && val.trim().eq_ignore_ascii_case("websocket")
        {
            return true;
        }
    }
    false
}

/// Strips `Sec-WebSocket-Extensions` headers from an HTTP/1.1 upgrade request head so
/// MITM proxy interception negotiates uncompressed plaintext RFC 6455 frames cleanly.
pub fn strip_ws_extensions_header(raw_head: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw_head);
    let mut out = String::with_capacity(raw_head.len());
    let mut first = true;
    for line in text.split('\n') {
        let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
        if !first
            && let Some((name, _)) = trimmed_cr.split_once(':')
            && name.trim().eq_ignore_ascii_case("sec-websocket-extensions")
        {
            continue;
        }
        if !first {
            out.push_str("\r\n");
        }
        first = false;
        out.push_str(trimmed_cr);
    }
    out.into_bytes()
}

/// Attempts RFC 7692 `permessage-deflate` raw-DEFLATE decompression on a single message payload.
pub fn inflate_permessage_deflate(payload: &[u8], max_out: usize) -> Option<Vec<u8>> {
    let mut input = Vec::with_capacity(payload.len() + 4);
    input.extend_from_slice(payload);
    input.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
    let mut decoder = DeflateDecoder::new(input.as_slice());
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
    match reader.read_exact(&mut hdr[..1]).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(WsWireError::Io(e)),
    }
    reader.read_exact(&mut hdr[1..2]).await?;

    let fin = (hdr[0] & 0x80) != 0;
    let rsv1 = (hdr[0] & 0x40) != 0;
    let rsv2 = (hdr[0] & 0x20) != 0;
    let rsv3 = (hdr[0] & 0x10) != 0;
    let opcode = WsOpcode::from_u8(hdr[0] & 0x0F);
    let masked = (hdr[1] & 0x80) != 0;
    let len_code = hdr[1] & 0x7F;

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
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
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

/// Encodes an RFC 6455 frame to bytes (`mask = true` for Client→Server, `false` for Server→Client).
pub fn encode_ws_frame(
    opcode: WsOpcode,
    payload: &[u8],
    mask: bool,
    fin: bool,
    rsv1: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    let b0 = (if fin { 0x80 } else { 0x00 }) | (if rsv1 { 0x40 } else { 0x00 }) | opcode.to_u8();
    out.push(b0);

    let mask_bit = if mask { 0x80 } else { 0x00 };
    let len = payload.len();
    if len < 126 {
        out.push(mask_bit | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }

    if mask {
        let mut mask_key = [0u8; 4];
        rand::rng().fill_bytes(&mut mask_key);
        out.extend_from_slice(&mask_key);
        for (i, &b) in payload.iter().enumerate() {
            out.push(b ^ mask_key[i & 3]);
        }
    } else {
        out.extend_from_slice(payload);
    }

    out
}

/// Writes and flushes a single RFC 6455 frame onto `writer`.
pub async fn write_ws_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: WsOpcode,
    payload: &[u8],
    mask: bool,
    fin: bool,
    rsv1: bool,
) -> Result<(), WsWireError> {
    let encoded = encode_ws_frame(opcode, payload, mask, fin, rsv1);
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
    let mut lines: Vec<String> = normalized
        .split("\r\n")
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    if lines.is_empty() {
        lines.push("GET / HTTP/1.1".to_owned());
    }

    let mut has_host = false;
    let mut has_upgrade = false;
    let mut has_connection = false;
    let mut has_version = false;
    let mut existing_key: Option<String> = None;

    for line in lines.iter().skip(1) {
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
                if !v.is_empty() {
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
        if target.port == default_port {
            lines.push(format!("Host: {}", target.host));
        } else {
            lines.push(format!("Host: {}:{}", target.host, target.port));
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
        Some(k) => k,
        None => {
            let fresh = generate_ws_key();
            lines.push(format!("Sec-WebSocket-Key: {fresh}"));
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

    let connect_fut = async {
        if let Some(rules) = opts.upstream_rules.as_ref() {
            crate::upstream::connect_raw_tcp(host, port, rules).await
        } else {
            TcpStream::connect((host, port)).await
        }
    };
    let tcp = tokio::time::timeout(opts.timeout, connect_fut)
        .await
        .map_err(|_| WsWireError::Timeout(opts.timeout))??;
    let _ = tcp.set_nodelay(true);

    let mut stream = if use_tls {
        let server_name = ServerName::try_from(host.to_string()).map_err(|source| {
            WsWireError::InvalidServerName {
                host: target.host.clone(),
                source,
            }
        })?;
        let connector = TlsConnector::from(build_tls_client_config(opts.strict_tls));
        let tls = tokio::time::timeout(opts.timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| WsWireError::Timeout(opts.timeout))?
            .map_err(WsWireError::Tls)?;
        MaybeTlsStream::Tls(Box::new(tls))
    } else {
        MaybeTlsStream::Plain(tcp)
    };

    let (wire_req, _key) = prepare_ws_upgrade_head(raw_upgrade_head, target);
    tokio::time::timeout(opts.timeout, async {
        stream.write_all(&wire_req).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| WsWireError::Timeout(opts.timeout))??;

    let mut reader = BufReader::new(stream);
    let raw_head = tokio::time::timeout(opts.timeout, read_head_bytes(&mut reader))
        .await
        .map_err(|_| WsWireError::Timeout(opts.timeout))?
        .map_err(|e| WsWireError::Handshake(e.to_string()))?
        .ok_or_else(|| {
            WsWireError::Handshake("EOF while waiting for 101 Switching Protocols".to_owned())
        })?;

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
}
