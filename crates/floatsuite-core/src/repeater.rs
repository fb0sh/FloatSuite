//! Raw wire HTTP/1.1 & HTTPS client for Repeater requests.
//!
//! Writes caller-supplied request bytes verbatim (preserving header casing,
//! ordering, spacing, and arbitrary body bytes) over TCP or TLS and parses the
//! response with [`crate::http_wire::read_raw_response`].

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

use crate::ca::{ensure_crypto_provider, shared_ring_provider};
use crate::http_wire::{
    MAX_CAPTURE_BODY_BYTES, MAX_CHUNK_SIZE_LINE_BYTES, MAX_HEADER_BYTES, MAX_INTERIM_RESPONSES,
    RawHttpResponse, TargetEndpoint, WireError, chunk_size_line_too_large,
    consume_chunk_terminator, parse_chunk_size, parse_response_head, read_head_bytes,
    read_line_crlf_capped, read_raw_response,
};
use crate::proxy_rules::ProxyRuntimeRules;

/// Options controlling a single Repeater / outbound HTTP request send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendOptions {
    pub timeout: Duration,
    pub strict_tls: bool,
    /// Optional FloatSuite-wide upstream proxy & hostname resolution rules from `proxy.toml`.
    pub upstream_rules: Option<ProxyRuntimeRules>,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            strict_tls: false,
            upstream_rules: None,
        }
    }
}

/// Completed Repeater response and total elapsed wall-clock latency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeaterOutcome {
    pub response: RawHttpResponse,
    pub duration_ms: u64,
}

/// Errors produced when building or executing a raw Repeater request.
#[derive(Debug, Error)]
pub enum RepeaterError {
    #[error("unsupported target scheme: {0}")]
    UnsupportedScheme(String),
    #[error("invalid TLS server name {host:?}: {source}")]
    InvalidServerName {
        host: String,
        #[source]
        source: rustls::pki_types::InvalidDnsNameError,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS handshake or transport error: {0}")]
    Tls(#[source] std::io::Error),
    #[error("HTTP wire error: {0}")]
    Wire(#[from] WireError),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("request cancelled")]
    Cancelled,
}

#[derive(Debug)]
struct AcceptAnyServerCertVerifier {
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for AcceptAnyServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

fn create_tls_client_config(strict_tls: bool) -> Arc<ClientConfig> {
    ensure_crypto_provider();
    let provider = shared_ring_provider();
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("ring provider supports safe default TLS versions");

    let mut config = if strict_tls {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        let verifier = Arc::new(AcceptAnyServerCertVerifier {
            supported: provider.signature_verification_algorithms,
        });
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    };

    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// Returns a cached `rustls::ClientConfig` using the workspace `ring` provider and `http/1.1` ALPN.
///
/// When `strict_tls` is `true`, validates server certificates against `webpki_roots`.
/// When `strict_tls` is `false`, accepts self-signed, expired, or hostname-mismatched
/// certificates for local/debugging targets while still verifying TLS handshake signatures.
pub fn build_tls_client_config(strict_tls: bool) -> Arc<ClientConfig> {
    static STRICT_TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    static RELAXED_TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

    let cell = if strict_tls {
        &STRICT_TLS_CONFIG
    } else {
        &RELAXED_TLS_CONFIG
    };
    Arc::clone(cell.get_or_init(|| create_tls_client_config(strict_tls)))
}

fn strip_ipv6_brackets(host: &str) -> &str {
    let trimmed = host.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        && inner.parse::<IpAddr>().is_ok()
    {
        return inner;
    }
    trimmed
}

async fn exchange_raw<S>(
    mut stream: S,
    raw_wire_bytes: &[u8],
    method: &str,
    max_response_bytes: usize,
) -> Result<RawHttpResponse, RepeaterError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(raw_wire_bytes).await?;
    stream.flush().await?;
    let mut reader = BufReader::with_capacity(32 * 1024, stream);
    Ok(read_raw_response(&mut reader, method, max_response_bytes).await?)
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow_and_update() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Sends `raw_wire_bytes` verbatim to `target` over HTTP/1.1 or HTTPS and reads the response.
///
/// Races connection setup, optional TLS handshake, write, and response read against both
/// `opts.timeout` and `cancel`. Returns [`RepeaterError::Cancelled`] immediately if `cancel`
/// is already `true`.
pub async fn send_raw_request(
    target: &TargetEndpoint,
    raw_wire_bytes: &[u8],
    method: &str,
    opts: SendOptions,
    cancel: watch::Receiver<bool>,
) -> Result<RepeaterOutcome, RepeaterError> {
    send_raw_request_with_overrides(
        target,
        raw_wire_bytes,
        method,
        opts,
        None,
        None,
        MAX_CAPTURE_BODY_BYTES,
        cancel,
    )
    .await
}

/// Sends `raw_wire_bytes` verbatim to `target` with optional TCP connect-host override,
/// TLS SNI override, and custom response capture cap.
#[allow(clippy::too_many_arguments)]
pub async fn send_raw_request_with_overrides(
    target: &TargetEndpoint,
    raw_wire_bytes: &[u8],
    method: &str,
    opts: SendOptions,
    connect_host: Option<&str>,
    sni_override: Option<&str>,
    max_response_bytes: usize,
    mut cancel: watch::Receiver<bool>,
) -> Result<RepeaterOutcome, RepeaterError> {
    if *cancel.borrow() {
        return Err(RepeaterError::Cancelled);
    }

    let use_tls = if target.scheme.eq_ignore_ascii_case("http") {
        false
    } else if target.scheme.eq_ignore_ascii_case("https") {
        true
    } else {
        return Err(RepeaterError::UnsupportedScheme(target.scheme.clone()));
    };

    let tcp_host = strip_ipv6_brackets(connect_host.unwrap_or(&target.host)).to_string();
    let sni_host = strip_ipv6_brackets(sni_override.unwrap_or(&target.host));
    let server_name = if use_tls {
        Some(
            ServerName::try_from(sni_host.to_string()).map_err(|source| {
                RepeaterError::InvalidServerName {
                    host: sni_host.to_string(),
                    source,
                }
            })?,
        )
    } else {
        None
    };

    let started = Instant::now();
    let port = target.port;
    let has_explicit_connect_host = connect_host.is_some();
    let upstream_rules = opts.upstream_rules.clone();

    let send_fut = async move {
        if !use_tls
            && !has_explicit_connect_host
            && let Some(rule) = upstream_rules
                .as_ref()
                .and_then(|r| r.resolve_upstream(&tcp_host))
            && rule.kind == crate::proxy_rules::UpstreamProxyKind::Http
        {
            let proxy_host = strip_ipv6_brackets(&rule.proxy_host);
            let tcp = TcpStream::connect((proxy_host, rule.proxy_port))
                .await
                .map_err(|e| {
                    std::io::Error::new(
                        e.kind(),
                        format!(
                            "HTTP proxy {proxy_host}:{} unreachable: {e}",
                            rule.proxy_port
                        ),
                    )
                })?;
            let _ = tcp.set_nodelay(true);
            let proxy_auth = crate::upstream::format_proxy_authorization_basic(
                &rule.username,
                &rule.password,
            );
            let proxied_wire =
                rewrite_raw_http_for_proxy(raw_wire_bytes, target, proxy_auth.as_deref());
            return exchange_raw(tcp, &proxied_wire, method, max_response_bytes).await;
        }

        let tcp = if !has_explicit_connect_host
            && let Some(rules) = upstream_rules.as_ref()
        {
            crate::upstream::connect_raw_tcp(&tcp_host, port, rules).await?
        } else {
            TcpStream::connect((tcp_host.as_str(), port)).await?
        };
        let _ = tcp.set_nodelay(true);

        if let Some(name) = server_name {
            let connector = TlsConnector::from(build_tls_client_config(opts.strict_tls));
            let tls_stream = connector
                .connect(name, tcp)
                .await
                .map_err(RepeaterError::Tls)?;
            exchange_raw(tls_stream, raw_wire_bytes, method, max_response_bytes).await
        } else {
            exchange_raw(tcp, raw_wire_bytes, method, max_response_bytes).await
        }
    };

    let response = tokio::select! {
        biased;
        () = wait_for_cancel(&mut cancel) => return Err(RepeaterError::Cancelled),
        timed = tokio::time::timeout(opts.timeout, send_fut) => match timed {
            Ok(res) => res?,
            Err(_) => return Err(RepeaterError::Timeout(opts.timeout)),
        },
    };

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(RepeaterOutcome {
        response,
        duration_ms,
    })
}

/// Parsed HTTP/1.1 response header returned by [`send_raw_request_streaming`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingResponseHeader {
    pub status_code: u16,
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    pub is_chunked: bool,
    pub content_length: Option<u64>,
    /// Raw HTTP response status line + headers (without the trailing `\r\n\r\n`).
    pub raw_head: Vec<u8>,
    /// True when the response carries `Content-Type: text/event-stream`.
    pub is_sse: bool,
    /// True when the response is `101 Switching Protocols`.
    pub is_upgrade_101: bool,
}

fn extract_request_method(raw_wire_bytes: &[u8]) -> &str {
    let first_line = raw_wire_bytes
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(raw_wire_bytes);
    let first_line = first_line.strip_suffix(b"\r").unwrap_or(first_line);
    let method_bytes = first_line
        .split(|&b| b == b' ' || b == b'\t')
        .find(|tok| !tok.is_empty())
        .unwrap_or(b"GET");
    std::str::from_utf8(method_bytes).unwrap_or("GET")
}

async fn stream_body_raw<S, H, F>(
    mut stream: S,
    raw_wire_bytes: &[u8],
    idle_timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
    on_head: &mut H,
    on_chunk: &mut F,
) -> Result<StreamingResponseHeader, RepeaterError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    H: FnMut(&StreamingResponseHeader),
    F: FnMut(&StreamingResponseHeader, &[u8]),
{
    tokio::select! {
        biased;
        () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
        res = tokio::time::timeout(idle_timeout, async {
            stream.write_all(raw_wire_bytes).await?;
            stream.flush().await
        }) => match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(RepeaterError::Io(e)),
            Err(_) => return Err(RepeaterError::Timeout(idle_timeout)),
        },
    }

    let request_method = extract_request_method(raw_wire_bytes);
    let mut reader = BufReader::with_capacity(32 * 1024, stream);
    let mut interim_count = 0usize;
    let (raw_head, parsed) = loop {
        let raw_head = tokio::select! {
            biased;
            () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
            res = tokio::time::timeout(idle_timeout, read_head_bytes(&mut reader)) => match res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Ok(None)) => return Err(RepeaterError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF while reading HTTP response headers",
                ))),
                Ok(Err(e)) => return Err(RepeaterError::Wire(e)),
                Err(_) => return Err(RepeaterError::Timeout(idle_timeout)),
            },
        };
        let parsed = parse_response_head(&raw_head, request_method)?;
        if (100..200).contains(&parsed.status_code) && parsed.status_code != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(RepeaterError::Wire(WireError::InvalidResponse(format!(
                    "too many 1xx interim responses (exceeded {MAX_INTERIM_RESPONSES})"
                ))));
            }
            continue;
        }
        break (raw_head, parsed);
    };

    let is_sse = crate::sse::is_sse_content_type(parsed.framing.content_type.as_deref());
    let header = StreamingResponseHeader {
        status_code: parsed.status_code,
        content_type: parsed.framing.content_type.clone(),
        content_encoding: parsed.framing.content_encoding.clone(),
        is_chunked: parsed.framing.is_chunked,
        content_length: parsed.framing.content_length.map(|n| n as u64),
        raw_head,
        is_sse,
        is_upgrade_101: parsed.is_upgrade_101,
    };
    on_head(&header);

    if parsed.no_body {
        return Ok(header);
    }

    // For SSE streams, allow a generous per-chunk idle timeout (at least 180s) so quiet
    // real-time streams with heartbeats don't spuriously time out at the default 30s mark.
    let body_idle_timeout = if is_sse {
        idle_timeout.max(Duration::from_secs(180))
    } else {
        idle_timeout
    };

    if parsed.framing.is_chunked {
        loop {
            let size_line = tokio::select! {
                biased;
                () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                res = tokio::time::timeout(
                    body_idle_timeout,
                    read_line_crlf_capped(&mut reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large),
                ) => match res {
                    Ok(Ok(line)) => line,
                    Ok(Err(e)) => return Err(RepeaterError::Wire(e)),
                    Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                },
            };
            let mut remaining = parse_chunk_size(&size_line)?;
            if remaining == 0 {
                // Drain capped trailer lines up to the final empty CRLF/LF line.
                let mut trailer_bytes = 0usize;
                loop {
                    let remaining_trailer_cap = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                    let trailer_line = tokio::select! {
                        biased;
                        () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                        res = tokio::time::timeout(
                            body_idle_timeout,
                            read_line_crlf_capped(&mut reader, remaining_trailer_cap, |_| WireError::HeaderTooLarge(MAX_HEADER_BYTES)),
                        ) => match res {
                            Ok(Ok(line)) => line,
                            Ok(Err(e)) => return Err(RepeaterError::Wire(e)),
                            Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                        },
                    };
                    if trailer_line.is_empty() {
                        break;
                    }
                    trailer_bytes = trailer_bytes.saturating_add(trailer_line.len() + 2);
                    if trailer_bytes > MAX_HEADER_BYTES {
                        return Err(RepeaterError::Wire(WireError::HeaderTooLarge(
                            MAX_HEADER_BYTES,
                        )));
                    }
                }
                break;
            }
            while remaining > 0 {
                let take = {
                    let avail = tokio::select! {
                        biased;
                        () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                        res = tokio::time::timeout(body_idle_timeout, reader.fill_buf()) => match res {
                            Ok(Ok(buf)) => buf,
                            Ok(Err(e)) => return Err(RepeaterError::Io(e)),
                            Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                        },
                    };
                    if avail.is_empty() {
                        return Err(RepeaterError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "unexpected EOF inside HTTP chunk",
                        )));
                    }
                    let take = remaining.min(avail.len());
                    on_chunk(&header, &avail[..take]);
                    take
                };
                reader.consume(take);
                remaining -= take;
            }
            // Strictly consume chunk trailing CRLF/LF.
            tokio::select! {
                biased;
                () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                res = tokio::time::timeout(body_idle_timeout, consume_chunk_terminator(&mut reader)) => match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(RepeaterError::Wire(e)),
                    Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                },
            };
        }
    } else if !parsed.framing.has_transfer_encoding
        && let Some(mut remaining) = header.content_length
    {
        while remaining > 0 {
            let take = {
                let avail = tokio::select! {
                    biased;
                    () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                    res = tokio::time::timeout(body_idle_timeout, reader.fill_buf()) => match res {
                        Ok(Ok(buf)) => buf,
                        Ok(Err(e)) => return Err(RepeaterError::Io(e)),
                        Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                    },
                };
                if avail.is_empty() {
                    return Err(RepeaterError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF before Content-Length bytes received",
                    )));
                }
                let take =
                    usize::try_from(remaining.min(avail.len() as u64)).unwrap_or(avail.len());
                on_chunk(&header, &avail[..take]);
                take
            };
            reader.consume(take);
            remaining -= take as u64;
        }
    } else {
        loop {
            let take = {
                let avail = tokio::select! {
                    biased;
                    () = wait_for_cancel(cancel) => return Err(RepeaterError::Cancelled),
                    res = tokio::time::timeout(body_idle_timeout, reader.fill_buf()) => match res {
                        Ok(Ok(buf)) => buf,
                        Ok(Err(e)) => return Err(RepeaterError::Io(e)),
                        Err(_) => return Err(RepeaterError::Timeout(body_idle_timeout)),
                    },
                };
                if avail.is_empty() {
                    break;
                }
                on_chunk(&header, avail);
                avail.len()
            };
            reader.consume(take);
        }
    }

    Ok(header)
}

/// Sends `raw_wire_bytes` to `target` over HTTP/1.1 or HTTPS and streams decoded body bytes
/// incrementally via `on_chunk` (handling both `Transfer-Encoding: chunked` and plain bodies).
///
/// Each network operation races against `cancel` and an idle `opts.timeout`.
pub async fn send_raw_request_streaming<F>(
    target: &TargetEndpoint,
    raw_wire_bytes: &[u8],
    opts: SendOptions,
    cancel: watch::Receiver<bool>,
    on_chunk: F,
) -> Result<StreamingResponseHeader, RepeaterError>
where
    F: FnMut(&StreamingResponseHeader, &[u8]),
{
    send_raw_request_streaming_with_head(target, raw_wire_bytes, opts, cancel, |_| {}, on_chunk)
        .await
}

/// Variant of [`send_raw_request_streaming`] that also notifies `on_head` as soon as the final
/// HTTP response status line & headers arrive (before any body bytes are read).
pub async fn send_raw_request_streaming_with_head<H, F>(
    target: &TargetEndpoint,
    raw_wire_bytes: &[u8],
    opts: SendOptions,
    mut cancel: watch::Receiver<bool>,
    mut on_head: H,
    mut on_chunk: F,
) -> Result<StreamingResponseHeader, RepeaterError>
where
    H: FnMut(&StreamingResponseHeader),
    F: FnMut(&StreamingResponseHeader, &[u8]),
{
    if *cancel.borrow() {
        return Err(RepeaterError::Cancelled);
    }

    let use_tls = if target.scheme.eq_ignore_ascii_case("http") {
        false
    } else if target.scheme.eq_ignore_ascii_case("https") {
        true
    } else {
        return Err(RepeaterError::UnsupportedScheme(target.scheme.clone()));
    };

    let host = strip_ipv6_brackets(&target.host);
    let server_name = if use_tls {
        Some(
            ServerName::try_from(host.to_string()).map_err(|source| {
                RepeaterError::InvalidServerName {
                    host: target.host.clone(),
                    source,
                }
            })?,
        )
    } else {
        None
    };

    let port = target.port;
    let upstream_rules = opts.upstream_rules.clone();

    if !use_tls
        && let Some(rule) = upstream_rules
            .as_ref()
            .and_then(|r| r.resolve_upstream(host))
        && rule.kind == crate::proxy_rules::UpstreamProxyKind::Http
    {
        let proxy_host = strip_ipv6_brackets(&rule.proxy_host);
        let tcp = tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel) => return Err(RepeaterError::Cancelled),
            res = tokio::time::timeout(opts.timeout, TcpStream::connect((proxy_host, rule.proxy_port))) => match res {
                Ok(Ok(tcp)) => tcp,
                Ok(Err(e)) => return Err(RepeaterError::Io(std::io::Error::new(
                    e.kind(),
                    format!("HTTP proxy {proxy_host}:{} unreachable: {e}", rule.proxy_port),
                ))),
                Err(_) => return Err(RepeaterError::Timeout(opts.timeout)),
            },
        };
        let _ = tcp.set_nodelay(true);
        let proxy_auth =
            crate::upstream::format_proxy_authorization_basic(&rule.username, &rule.password);
        let proxied_wire =
            rewrite_raw_http_for_proxy(raw_wire_bytes, target, proxy_auth.as_deref());
        return stream_body_raw(
            tcp,
            &proxied_wire,
            opts.timeout,
            &mut cancel,
            &mut on_head,
            &mut on_chunk,
        )
        .await;
    }

    let connect_fut = async {
        if let Some(rules) = upstream_rules.as_ref() {
            crate::upstream::connect_raw_tcp(host, port, rules).await
        } else {
            TcpStream::connect((host, port)).await
        }
    };
    let tcp = tokio::select! {
        biased;
        () = wait_for_cancel(&mut cancel) => return Err(RepeaterError::Cancelled),
        res = tokio::time::timeout(opts.timeout, connect_fut) => match res {
            Ok(Ok(tcp)) => tcp,
            Ok(Err(e)) => return Err(RepeaterError::Io(e)),
            Err(_) => return Err(RepeaterError::Timeout(opts.timeout)),
        },
    };
    let _ = tcp.set_nodelay(true);

    if let Some(name) = server_name {
        let connector = TlsConnector::from(build_tls_client_config(opts.strict_tls));
        let tls_stream = tokio::select! {
            biased;
            () = wait_for_cancel(&mut cancel) => return Err(RepeaterError::Cancelled),
            res = tokio::time::timeout(opts.timeout, connector.connect(name, tcp)) => match res {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => return Err(RepeaterError::Tls(e)),
                Err(_) => return Err(RepeaterError::Timeout(opts.timeout)),
            },
        };
        stream_body_raw(
            tls_stream,
            raw_wire_bytes,
            opts.timeout,
            &mut cancel,
            &mut on_head,
            &mut on_chunk,
        )
        .await
    } else {
        stream_body_raw(
            tcp,
            raw_wire_bytes,
            opts.timeout,
            &mut cancel,
            &mut on_head,
            &mut on_chunk,
        )
        .await
    }
}

/// Rewrites a plain HTTP/1.x wire request for forwarding to an HTTP proxy (RFC 9110 §9.3):
/// converts an origin-form request-target (`/path`) into absolute-form (`http://host[:port]/path`)
/// and injects `Proxy-Authorization` when configured, preserving all headers and raw body bytes.
fn rewrite_raw_http_for_proxy(
    raw_wire: &[u8],
    target: &TargetEndpoint,
    proxy_auth: Option<&str>,
) -> Vec<u8> {
    let line_end = raw_wire
        .windows(2)
        .position(|w| w == b"\r\n")
        .or_else(|| raw_wire.iter().position(|&b| b == b'\n'))
        .unwrap_or(raw_wire.len());
    let rest_start = if raw_wire.get(line_end..line_end + 2) == Some(b"\r\n") {
        line_end + 2
    } else if raw_wire.get(line_end) == Some(&b'\n') {
        line_end + 1
    } else {
        line_end
    };

    let first_line = String::from_utf8_lossy(&raw_wire[..line_end]);
    let mut parts = first_line.splitn(3, ' ');
    let method = parts.next().unwrap_or("GET");
    let req_target = parts.next().unwrap_or("/");
    let version = parts.next().unwrap_or("HTTP/1.1");

    let abs_target = if req_target.starts_with("http://")
        || req_target.starts_with("https://")
        || req_target.starts_with("HTTP://")
        || req_target.starts_with("HTTPS://")
        || method.eq_ignore_ascii_case("CONNECT")
    {
        req_target.to_owned()
    } else {
        let clean_host = strip_ipv6_brackets(&target.host);
        let host_fmt = if clean_host.contains(':') {
            format!("[{clean_host}]")
        } else {
            clean_host.to_owned()
        };
        let authority = if target.port == 80 {
            host_fmt
        } else {
            format!("{host_fmt}:{}", target.port)
        };
        if req_target.starts_with('/') {
            format!("http://{authority}{req_target}")
        } else {
            format!("http://{authority}/{req_target}")
        }
    };

    let rest = &raw_wire[rest_start..];
    let head_section = crate::http_wire::split_head_and_body(raw_wire)
        .map(|(head, _)| head)
        .unwrap_or(raw_wire);
    let has_proxy_auth = head_section
        .split(|&b| b == b'\n')
        .skip(1)
        .any(|raw_line| {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            line.iter().position(|&b| b == b':').is_some_and(|colon| {
                line[..colon]
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"proxy-authorization")
            })
        });

    let mut out = Vec::with_capacity(raw_wire.len() + 64);
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(abs_target.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\r\n");
    if let Some(auth) = proxy_auth
        && !has_proxy_auth
    {
        out.extend_from_slice(b"Proxy-Authorization: ");
        out.extend_from_slice(auth.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Instant;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_rustls::TlsAcceptor;

    use crate::ca::CaAuthority;
    use crate::http_wire::decompress_body;

    fn gzip_bytes(input: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).expect("gzip write");
        encoder.finish().expect("gzip finish")
    }

    fn chunked_encode(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("{:x}\r\n", payload.len()).into_bytes();
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\r\n0\r\n\r\n");
        out
    }

    async fn read_until_head_end<R: AsyncRead + Unpin>(stream: &mut R) -> Vec<u8> {
        let mut received = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).await.expect("read request chunk");
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            if received.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        received
    }

    #[tokio::test]
    async fn sends_exact_raw_bytes_preserving_header_casing_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let port = listener.local_addr().expect("local addr").port();

        let expected_json = br#"{"ok":true,"raw":"wire"}"#;
        let compressed = gzip_bytes(expected_json);
        let chunked = chunked_encode(&compressed);

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept http");
            let received = read_until_head_end(&mut socket).await;

            let mut resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: application/json\r\n",
                "Content-Encoding: gzip\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n",
                "\r\n",
            )
            .as_bytes()
            .to_vec();
            resp.extend_from_slice(&chunked);
            socket.write_all(&resp).await.expect("write response");
            socket.flush().await.expect("flush response");
            received
        });

        let raw_req = format!(
            "GET /echo HTTP/1.1\r\nX-CaSe-Test: 1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        let target = TargetEndpoint {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        };
        let (_tx, rx) = watch::channel(false);

        let outcome = send_raw_request(
            &target,
            raw_req.as_bytes(),
            "GET",
            SendOptions::default(),
            rx,
        )
        .await
        .expect("send http request");

        let received = server.await.expect("server join");
        let received_str = std::str::from_utf8(&received).expect("utf8 request");
        assert_eq!(received_str, raw_req);
        let case_pos = received_str.find("X-CaSe-Test: 1").expect("X-CaSe-Test present");
        let host_pos = received_str.find("Host:").expect("Host present");
        assert!(case_pos < host_pos, "X-CaSe-Test must arrive before Host:");

        assert_eq!(outcome.response.status_code, 200);
        assert!(outcome.response.is_chunked);
        assert_eq!(
            outcome.response.content_encoding.as_deref(),
            Some("gzip")
        );
        let decoded = decompress_body(
            &outcome.response.body,
            outcome.response.content_encoding.as_deref(),
        )
        .expect("decompress gzip body");
        assert_eq!(decoded, expected_json);
    }

    #[tokio::test]
    async fn connects_to_self_signed_tls_server_when_strict_tls_false_and_rejects_when_true() {
        let ca_dir = tempfile::tempdir().expect("ca tempdir");
        let ca = CaAuthority::load_or_generate(ca_dir.path()).expect("load ca");
        let server_cfg = ca
            .server_config_for_host("localhost")
            .expect("localhost leaf cert");
        let acceptor = TlsAcceptor::from(server_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls");
        let port = listener.local_addr().expect("local addr").port();

        let server = tokio::spawn(async move {
            // First connection: strict_tls = false (expected to succeed).
            let (tcp1, _) = listener.accept().await.expect("accept tls 1");
            let mut tls1 = acceptor.accept(tcp1).await.expect("tls handshake 1");
            let received = read_until_head_end(&mut tls1).await;
            let req_text = String::from_utf8_lossy(&received).into_owned();
            assert!(req_text.contains("X-Tls-Check: ok"));
            tls1.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ntls-ok!",
            )
            .await
            .expect("write tls response");
            tls1.flush().await.expect("flush tls response");

            // Second connection: strict_tls = true (client rejects self-signed cert).
            let (tcp2, _) = listener.accept().await.expect("accept tls 2");
            let _ = acceptor.accept(tcp2).await;
        });

        let raw_req = format!(
            "GET /secure HTTP/1.1\r\nHost: localhost:{port}\r\nX-Tls-Check: ok\r\nConnection: close\r\n\r\n"
        );
        let target = TargetEndpoint {
            scheme: "https".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        };
        let (_tx1, rx1) = watch::channel(false);
        let outcome = send_raw_request(
            &target,
            raw_req.as_bytes(),
            "GET",
            SendOptions {
                timeout: Duration::from_secs(5),
                strict_tls: false,
                ..Default::default()
            },
            rx1,
        )
        .await
        .expect("relaxed TLS should accept self-signed cert");
        assert_eq!(outcome.response.status_code, 200);
        assert_eq!(outcome.response.body, b"tls-ok!");

        let (_tx2, rx2) = watch::channel(false);
        let err = send_raw_request(
            &target,
            raw_req.as_bytes(),
            "GET",
            SendOptions {
                timeout: Duration::from_secs(5),
                strict_tls: true,
                ..Default::default()
            },
            rx2,
        )
        .await
        .expect_err("strict TLS must reject self-signed cert");
        assert!(
            matches!(err, RepeaterError::Tls(_)),
            "expected TLS error, got {err:?}"
        );

        server.await.expect("tls server join");
    }

    #[tokio::test]
    async fn cancels_in_flight_request_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hang");
        let port = listener.local_addr().expect("local addr").port();

        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.expect("accept hang");
            let _ = accepted_tx.send(());
            let _ = release_rx.await;
        });

        let target = TargetEndpoint {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let raw_req = format!("GET /hang HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        let mut send_task = tokio::spawn(async move {
            send_raw_request(
                &target,
                raw_req.as_bytes(),
                "GET",
                SendOptions {
                    timeout: Duration::from_secs(10),
                    strict_tls: false,
                    ..Default::default()
                },
                cancel_rx,
            )
            .await
        });

        let early_result = tokio::select! {
            res = accepted_rx => {
                res.expect("server accepted connection");
                None
            }
            join = &mut send_task => {
                Some(join.expect("send task should not panic before accept"))
            }
        };
        assert!(
            early_result.is_none(),
            "send_raw_request finished before server accepted: {early_result:?}"
        );

        let cancel_started = Instant::now();
        cancel_tx.send(true).expect("send cancel");

        let result = tokio::time::timeout(Duration::from_secs(2), send_task)
            .await
            .expect("cancel test timed out")
            .expect("send task join");
        let elapsed = cancel_started.elapsed();
        assert!(
            matches!(result, Err(RepeaterError::Cancelled)),
            "expected Cancelled, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "cancellation took too long: {elapsed:?}"
        );

        let _ = release_tx.send(());
        server.await.expect("hang server join");
    }

    #[tokio::test]
    async fn returns_cancelled_immediately_when_watch_already_true() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let target = TargetEndpoint {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        };
        let (_tx, rx) = watch::channel(true);

        let err = send_raw_request(
            &target,
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET",
            SendOptions::default(),
            rx,
        )
        .await
        .expect_err("pre-cancelled request must fail immediately");
        assert!(matches!(err, RepeaterError::Cancelled));
    }

    #[tokio::test]
    async fn times_out_when_server_stalls_and_rejects_unsupported_scheme() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.expect("accept");
            let _ = release_rx.await;
        });

        let target = TargetEndpoint {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port,
        };
        let (_tx, rx) = watch::channel(false);
        let err = send_raw_request(
            &target,
            b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET",
            SendOptions {
                timeout: Duration::from_millis(50),
                strict_tls: false,
                ..Default::default()
            },
            rx,
        )
        .await
        .expect_err("stalled server should time out");
        assert!(matches!(err, RepeaterError::Timeout(_)));
        let _ = release_tx.send(());
        server.await.expect("server join");

        let bad_target = TargetEndpoint {
            scheme: "ftp".to_string(),
            host: "127.0.0.1".to_string(),
            port: 21,
        };
        let (_tx2, rx2) = watch::channel(false);
        let err = send_raw_request(
            &bad_target,
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET",
            SendOptions::default(),
            rx2,
        )
        .await
        .expect_err("unsupported scheme must fail");
        assert!(matches!(err, RepeaterError::UnsupportedScheme(_)));
    }

    #[test]
    fn tls_client_config_sets_http11_alpn_and_default_send_options() {
        let defaults = SendOptions::default();
        assert_eq!(defaults.timeout, Duration::from_secs(30));
        assert!(!defaults.strict_tls);

        let relaxed = build_tls_client_config(false);
        let strict = build_tls_client_config(true);
        assert_eq!(relaxed.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert_eq!(strict.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert!(Arc::ptr_eq(&relaxed, &build_tls_client_config(false)));
        assert!(Arc::ptr_eq(&strict, &build_tls_client_config(true)));
        assert!(!Arc::ptr_eq(&relaxed, &strict));
    }

    #[test]
    fn repeater_error_tls_exposes_underlying_source() {
        use std::error::Error as _;

        let io_err = std::io::Error::new(std::io::ErrorKind::InvalidData, "bad cert");
        let err = RepeaterError::Tls(io_err);
        let source = err.source().expect("RepeaterError::Tls must expose #[source]");
        assert_eq!(source.to_string(), "bad cert");
    }

    #[tokio::test]
    async fn send_raw_request_with_overrides_respects_connect_host() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 512];
            let n = sock.read(&mut buf).await.expect("read");
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.contains("Host: vhost.internal"));
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                .await
                .expect("write");
        });

        let target = TargetEndpoint {
            scheme: "http".to_string(),
            host: "vhost.internal".to_string(),
            port,
        };
        let (_tx, rx) = watch::channel(false);
        let outcome = send_raw_request_with_overrides(
            &target,
            b"GET /check HTTP/1.1\r\nHost: vhost.internal\r\nConnection: close\r\n\r\n",
            "GET",
            SendOptions::default(),
            Some("127.0.0.1"),
            None,
            MAX_CAPTURE_BODY_BYTES,
            rx,
        )
        .await
        .expect("override send");
        assert_eq!(outcome.response.status_code, 200);
        assert_eq!(outcome.response.body, b"OK");
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn send_raw_request_and_streaming_honor_upstream_socks5_and_host_override() {
        use crate::proxy_rules::{HostOverrideRule, UpstreamProxyKind, UpstreamProxyRule};

        let target_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
        let target_port = target_listener.local_addr().expect("addr").port();
        let target_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = target_listener.accept().await.expect("accept target");
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await.expect("read");
                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nVIA-UP")
                    .await
                    .expect("write");
                sock.flush().await.expect("flush");
            }
        });

        // Mock unauthenticated SOCKS5 upstream server for `socks.repeater.test`.
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks");
        let socks_port = socks_listener.local_addr().expect("socks addr").port();
        let socks_task = tokio::spawn(async move {
            let (mut sock, _) = socks_listener.accept().await.expect("accept socks");
            let mut g = [0u8; 3];
            sock.read_exact(&mut g).await.expect("greeting");
            sock.write_all(&[0x05, 0x00]).await.expect("no auth");
            let mut req_hdr = [0u8; 4];
            sock.read_exact(&mut req_hdr).await.expect("req hdr");
            assert_eq!(req_hdr[3], 0x03);
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.expect("dlen");
            let mut domain = vec![0u8; usize::from(dlen[0])];
            sock.read_exact(&mut domain).await.expect("domain");
            assert_eq!(domain, b"socks.repeater.test");
            let mut pbuf = [0u8; 2];
            sock.read_exact(&mut pbuf).await.expect("port");
            assert_eq!(u16::from_be_bytes(pbuf), target_port);
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .expect("reply");
            let mut dst = TcpStream::connect(("127.0.0.1", target_port))
                .await
                .expect("dial target");
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut dst).await;
        });

        let rules = ProxyRuntimeRules {
            upstream_proxies: vec![UpstreamProxyRule {
                enabled: true,
                destination_host: "socks.repeater.test".to_owned(),
                kind: UpstreamProxyKind::Socks5,
                proxy_host: "127.0.0.1".to_owned(),
                proxy_port: socks_port,
                username: String::new(),
                password: String::new(),
            }],
            host_overrides: vec![HostOverrideRule {
                enabled: true,
                host: "hosts.stream.test".to_owned(),
                ip: "127.0.0.1".to_owned(),
            }],
            ..Default::default()
        };

        // 1) `send_raw_request` routes through SOCKS5 upstream proxy.
        let (_tx1, rx1) = watch::channel(false);
        let outcome = send_raw_request(
            &TargetEndpoint {
                scheme: "http".to_owned(),
                host: "socks.repeater.test".to_owned(),
                port: target_port,
            },
            b"GET /rep HTTP/1.1\r\nHost: socks.repeater.test\r\nConnection: close\r\n\r\n",
            "GET",
            SendOptions {
                timeout: Duration::from_secs(5),
                strict_tls: false,
                upstream_rules: Some(rules.clone()),
            },
            rx1,
        )
        .await
        .expect("send via socks5");
        assert_eq!(outcome.response.body, b"VIA-UP");

        // 2) `send_raw_request_streaming` (used by AI chat) honors Hostname Resolution override.
        let (_tx2, rx2) = watch::channel(false);
        let mut streamed = Vec::new();
        let hdr = send_raw_request_streaming(
            &TargetEndpoint {
                scheme: "http".to_owned(),
                host: "hosts.stream.test".to_owned(),
                port: target_port,
            },
            b"GET /ai HTTP/1.1\r\nHost: hosts.stream.test\r\nConnection: close\r\n\r\n",
            SendOptions {
                timeout: Duration::from_secs(5),
                strict_tls: false,
                upstream_rules: Some(rules),
            },
            rx2,
            |_hdr, chunk| streamed.extend_from_slice(chunk),
        )
        .await
        .expect("stream via host override");
        assert_eq!(hdr.status_code, 200);
        assert_eq!(streamed, b"VIA-UP");

        socks_task.await.expect("socks task");
        target_task.await.expect("target task");
    }

    #[tokio::test]
    async fn streaming_skips_1xx_handles_204_head_and_rejects_truncated_and_malformed_chunks() {
        // 1) Skips `100 Continue` interim response and streams final `200 OK` chunked body.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                sock.write_all(
                    b"HTTP/1.1 100 Continue\r\n\r\n\
                      HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n\
                      5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
                sock.flush().await.unwrap();
            });
            let (_tx, rx) = watch::channel(false);
            let mut body = Vec::new();
            let hdr = send_raw_request_streaming(
                &TargetEndpoint {
                    scheme: "http".into(),
                    host: "127.0.0.1".into(),
                    port,
                },
                b"POST /stream HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
                SendOptions {
                    timeout: Duration::from_secs(3),
                    ..Default::default()
                },
                rx,
                |_h, chunk| body.extend_from_slice(chunk),
            )
            .await
            .expect("must skip 100 Continue");
            assert_eq!(hdr.status_code, 200);
            assert_eq!(body, b"hello world");
            srv.await.unwrap();
        }

        // 2) `204 No Content` on keep-alive returns immediately without waiting for timeout/EOF.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                sock.write_all(b"HTTP/1.1 204 No Content\r\nConnection: keep-alive\r\n\r\n")
                    .await
                    .unwrap();
                sock.flush().await.unwrap();
                let _ = hold_rx.await;
            });
            let (_tx, rx) = watch::channel(false);
            let t0 = Instant::now();
            let mut body = Vec::new();
            let hdr = send_raw_request_streaming(
                &TargetEndpoint {
                    scheme: "http".into(),
                    host: "127.0.0.1".into(),
                    port,
                },
                b"DELETE /item HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                SendOptions {
                    timeout: Duration::from_secs(5),
                    ..Default::default()
                },
                rx,
                |_h, chunk| body.extend_from_slice(chunk),
            )
            .await
            .expect("204 must finish immediately");
            assert_eq!(hdr.status_code, 204);
            assert!(body.is_empty());
            assert!(t0.elapsed() < Duration::from_secs(1));
            let _ = hold_tx.send(());
            srv.await.unwrap();
        }

        // 3) Premature EOF on Content-Length returns Err instead of silently succeeding.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort")
                    .await
                    .unwrap();
                sock.shutdown().await.unwrap();
            });
            let (_tx, rx) = watch::channel(false);
            let err = send_raw_request_streaming(
                &TargetEndpoint {
                    scheme: "http".into(),
                    host: "127.0.0.1".into(),
                    port,
                },
                b"GET /trunc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                SendOptions {
                    timeout: Duration::from_secs(3),
                    ..Default::default()
                },
                rx,
                |_h, _c| {},
            )
            .await
            .expect_err("truncated Content-Length must error");
            assert!(matches!(err, RepeaterError::Io(_)));
            srv.await.unwrap();
        }

        // 4) Premature EOF on chunked stream (missing 0\r\n\r\n) and leading `+` chunk size rejected.
        for payload in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n".as_slice(),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let payload_vec = payload.to_vec();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                sock.write_all(&payload_vec).await.unwrap();
                sock.shutdown().await.unwrap();
            });
            let (_tx, rx) = watch::channel(false);
            let res = send_raw_request_streaming(
                &TargetEndpoint {
                    scheme: "http".into(),
                    host: "127.0.0.1".into(),
                    port,
                },
                b"GET /badchunk HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                SendOptions {
                    timeout: Duration::from_secs(3),
                    ..Default::default()
                },
                rx,
                |_h, _c| {},
            )
            .await;
            assert!(res.is_err(), "expected error for malformed/truncated chunked payload");
            srv.await.unwrap();
        }
    }

    #[test]
    fn rewrite_raw_http_for_proxy_ignores_proxy_auth_string_inside_body() {
        let target = TargetEndpoint {
            scheme: "http".into(),
            host: "api.test".into(),
            port: 80,
        };
        let raw = b"POST /submit HTTP/1.1\r\nHost: api.test\r\nContent-Length: 32\r\n\r\nProxy-Authorization: fake-in-body";
        let rewritten = rewrite_raw_http_for_proxy(raw, &target, Some("Basic dXNlcjpwYXNz"));
        let (head, body) = crate::http_wire::split_head_and_body(&rewritten).unwrap();
        let head_str = String::from_utf8_lossy(head);
        assert!(head_str.starts_with("POST http://api.test/submit HTTP/1.1\r\n"));
        assert!(
            head_str.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"),
            "must inject Proxy-Authorization when only body mentions it: {head_str}"
        );
        assert_eq!(body, b"Proxy-Authorization: fake-in-body");

        // When header already contains Proxy-Authorization, do NOT duplicate it.
        let with_hdr = b"GET / HTTP/1.1\r\nHost: api.test\r\nProxy-Authorization: Basic existing\r\n\r\n";
        let rewritten2 = rewrite_raw_http_for_proxy(with_hdr, &target, Some("Basic new"));
        let s2 = String::from_utf8_lossy(&rewritten2);
        assert_eq!(s2.matches("Proxy-Authorization:").count(), 1);
        assert!(s2.contains("Basic existing"));
    }

    #[tokio::test]
    async fn streaming_chunked_enforces_cumulative_trailer_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n".to_vec();
            let big_line = format!("X-Pad: {}\r\n", "a".repeat(2048));
            for _ in 0..80 {
                resp.extend_from_slice(big_line.as_bytes());
            }
            resp.extend_from_slice(b"\r\n");
            let _ = sock.write_all(&resp).await;
            let _ = sock.shutdown().await;
        });

        let (_tx, rx) = watch::channel(false);
        let err = send_raw_request_streaming(
            &TargetEndpoint {
                scheme: "http".into(),
                host: "127.0.0.1".into(),
                port,
            },
            b"GET /trailers HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            SendOptions {
                timeout: Duration::from_secs(3),
                ..Default::default()
            },
            rx,
            |_h, _c| {},
        )
        .await
        .expect_err("oversized trailers must fail");
        assert!(matches!(err, RepeaterError::Wire(WireError::HeaderTooLarge(_))));
        srv.await.unwrap();
    }
}
