//! Async HTTP/HTTPS MITM proxy server with streaming oversized bypass and tunnel fallbacks.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use floatsuite_core::ca::CaAuthority;
use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, RequestBody, TargetEndpoint, WireError, apply_auto_content_length,
    read_raw_response,
};
use floatsuite_core::repeater::build_tls_client_config;
use floatsuite_core::storage::{HistoryStore, HistorySummary, NewHistoryEntry};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::intercept::{InterceptController, InterceptDecision};

const MAX_HEADER_BYTES: usize = 128 * 1024;
const MAX_CHUNK_SIZE_LINE_BYTES: usize = 8 * 1024;
const INITIAL_HEADERS: usize = 64;
const MAX_HEADERS: usize = 1024;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Events emitted by the running proxy server to the UI/backend bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyEvent {
    Started(SocketAddr),
    Stopped,
    Error(String),
    HistoryAdded(HistorySummary),
    InterceptQueued(crate::intercept::InterceptedRequest),
    InterceptResolved(u64),
}

/// Configuration passed to [`start_proxy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub listen_addr: String,
    pub strict_upstream_tls: bool,
}

/// Errors returned while starting the proxy listener.
#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("failed to bind proxy listener on {addr:?}: {source}")]
    Bind {
        addr: String,
        #[source]
        source: io::Error,
    },
    #[error("failed to read local listener address: {0}")]
    LocalAddr(#[source] io::Error),
}

/// Handle to a running proxy server instance.
pub struct ProxyHandle {
    pub listen_addr: SocketAddr,
    pub intercept: InterceptController,
    shutdown_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
}

impl ProxyHandle {
    /// Stops accepting new connections, aborts active connection tasks, and waits for shutdown.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.accept_task.await;
    }
}

struct ProxyContext {
    ca: Arc<CaAuthority>,
    store: Arc<HistoryStore>,
    upstream_tls: Arc<ClientConfig>,
    intercept: InterceptController,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ProxyContext {
    fn emit(&self, event: ProxyEvent) {
        let _ = self.events.send(event);
        (self.wake)();
    }

    fn emit_error(&self, message: String) {
        self.emit(ProxyEvent::Error(message));
    }

    async fn record_history(&self, entry: NewHistoryEntry) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.insert(entry)).await {
            Ok(Ok(summary)) => self.emit(ProxyEvent::HistoryAdded(summary)),
            Ok(Err(err)) => self.emit_error(format!("history insert failed: {err}")),
            Err(err) => self.emit_error(format!("history insert task failed: {err}")),
        }
    }
}

enum ProxyStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for ProxyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

struct UpstreamConn {
    target: TargetEndpoint,
    reader: BufReader<ProxyStream>,
}

struct RequestHead {
    raw_head: Vec<u8>,
    method: String,
    target: String,
    host_header: Option<String>,
    content_length: Option<usize>,
    is_chunked: bool,
    keep_alive: bool,
}

enum ClientBody {
    Buffered {
        body: Vec<u8>,
        was_chunked: bool,
        raw_trailers: Vec<u8>,
    },
    OversizedStreamed {
        captured_prefix: Vec<u8>,
        upstream: UpstreamConn,
        started: Instant,
    },
}

#[derive(Debug, Error)]
enum ConnError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP wire error: {0}")]
    Wire(#[from] WireError),
    #[error("CA signing error: {0}")]
    Ca(String),
    #[error("invalid request: {0}")]
    BadRequest(String),
    #[error("upstream connect/TLS error: {0}")]
    Upstream(String),
}

impl ConnError {
    fn is_benign_disconnect(&self) -> bool {
        match self {
            Self::Io(e) => matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
            ),
            Self::Wire(WireError::UnexpectedEof) => true,
            Self::Wire(WireError::Io(e)) => matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
            ),
            _ => false,
        }
    }
}

/// Starts the async HTTP/HTTPS MITM proxy on `cfg.listen_addr`.
pub async fn start_proxy(
    cfg: ProxyConfig,
    ca: Arc<CaAuthority>,
    store: Arc<HistoryStore>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<ProxyHandle, ProxyError> {
    let listener = TcpListener::bind(&cfg.listen_addr)
        .await
        .map_err(|source| ProxyError::Bind {
            addr: cfg.listen_addr.clone(),
            source,
        })?;
    let listen_addr = listener.local_addr().map_err(ProxyError::LocalAddr)?;
    let upstream_tls = build_tls_client_config(cfg.strict_upstream_tls);
    let intercept = InterceptController::new(events.clone(), Arc::clone(&wake));

    let ctx = Arc::new(ProxyContext {
        ca,
        store,
        upstream_tls,
        intercept: intercept.clone(),
        events,
        wake,
    });
    ctx.emit(ProxyEvent::Started(listen_addr));

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task_ctx = Arc::clone(&ctx);
    let accept_task = tokio::spawn(async move {
        let mut tasks = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                () = wait_shutdown(&mut shutdown_rx) => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _peer)) => {
                        while tasks.try_join_next().is_some() {}
                        let conn_ctx = Arc::clone(&task_ctx);
                        let mut conn_shutdown = shutdown_rx.clone();
                        tasks.spawn(async move {
                            tokio::select! {
                                biased;
                                () = wait_shutdown(&mut conn_shutdown) => {}
                                res = handle_connection(stream, conn_ctx.clone()) => {
                                    if let Err(err) = res && !err.is_benign_disconnect() {
                                        conn_ctx.emit_error(err.to_string());
                                    }
                                }
                            }
                        });
                    }
                    Err(err) => {
                        task_ctx.emit_error(format!("proxy accept failed: {err}"));
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }

        tasks.shutdown().await;
        task_ctx.emit(ProxyEvent::Stopped);
    });

    Ok(ProxyHandle {
        listen_addr,
        intercept,
        shutdown_tx,
        accept_task,
    })
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn handle_connection(stream: TcpStream, ctx: Arc<ProxyContext>) -> Result<(), ConnError> {
    let _ = stream.set_nodelay(true);
    let mut client = BufReader::new(stream);

    let first_head = match read_request_head(&mut client).await {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(()),
        Err(err) => {
            let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
            return Err(err.into());
        }
    };

    if first_head.method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = match parse_connect_authority(&first_head.target) {
            Ok(parsed) => parsed,
            Err(msg) => {
                let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                return Err(ConnError::BadRequest(msg));
            }
        };

        client
            .get_mut()
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        client.get_mut().flush().await?;

        let peeked = client.fill_buf().await?;
        if peeked.is_empty() {
            return Ok(());
        }

        if peeked[0] != 0x16 {
            let mut upstream = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| ConnError::Upstream(format!("{host}:{port}: {e}")))?;
            let _ = upstream.set_nodelay(true);
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            return Ok(());
        }

        let server_cfg = ctx
            .ca
            .server_config_for_host(&host)
            .map_err(|e| ConnError::Ca(e.to_string()))?;
        let tls_stream = TlsAcceptor::from(server_cfg)
            .accept(client)
            .await
            .map_err(|e| ConnError::Ca(format!("client TLS accept failed for {host}: {e}")))?;
        let mut tls_client = BufReader::new(tls_stream);
        let tunnel_target = TargetEndpoint {
            scheme: "https".to_string(),
            host,
            port,
        };
        handle_http_loop(&mut tls_client, None, Some(tunnel_target), true, ctx).await
    } else {
        handle_http_loop(&mut client, Some(first_head), None, false, ctx).await
    }
}

async fn handle_http_loop<S>(
    client: &mut BufReader<S>,
    mut prefetched: Option<RequestHead>,
    tunnel_target: Option<TargetEndpoint>,
    is_tls: bool,
    ctx: Arc<ProxyContext>,
) -> Result<(), ConnError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut upstream_slot: Option<UpstreamConn> = None;

    loop {
        let req_head = match prefetched.take() {
            Some(head) => head,
            None => match read_request_head(client).await {
                Ok(Some(head)) => head,
                Ok(None) => return Ok(()),
                Err(err) => {
                    let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                    return Err(err.into());
                }
            },
        };

        let (target, origin_target) =
            match resolve_target(&req_head, tunnel_target.as_ref(), is_tls) {
                Ok(resolved) => resolved,
                Err(msg) => {
                    let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                    return Err(ConnError::BadRequest(msg));
                }
            };

        let forward_head = rewrite_request_head(
            &req_head.raw_head,
            if !is_tls && is_absolute_http_target(&req_head.target) {
                Some(origin_target.as_str())
            } else {
                None
            },
        );

        let body_outcome = read_and_maybe_stream_request_body(
            client,
            &req_head,
            &forward_head,
            &target,
            &mut upstream_slot,
            &ctx,
        )
        .await;

        let client_body = match body_outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                if matches!(err, ConnError::Upstream(_)) {
                    let _ = write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                } else if matches!(err, ConnError::Wire(_)) {
                    let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                }
                return Err(err);
            }
        };

        let (mut upstream, effective_method, effective_target, effective_keep_alive, req_raw_history, req_edited, req_truncated, started) =
            match client_body {
                ClientBody::OversizedStreamed {
                    captured_prefix,
                    upstream,
                    started,
                } => {
                    let head_overhead = forward_head.len() + 4;
                    let keep_body = MAX_CAPTURE_BODY_BYTES.saturating_sub(head_overhead);
                    let kept = &captured_prefix[..captured_prefix.len().min(keep_body)];
                    let mut req_raw = Vec::with_capacity(head_overhead + kept.len());
                    req_raw.extend_from_slice(&forward_head);
                    req_raw.extend_from_slice(b"\r\n\r\n");
                    req_raw.extend_from_slice(kept);
                    (
                        upstream,
                        req_head.method.clone(),
                        origin_target.clone(),
                        req_head.keep_alive,
                        req_raw,
                        false,
                        true,
                        started,
                    )
                }
                ClientBody::Buffered {
                    body,
                    was_chunked,
                    raw_trailers,
                } => {
                    let decision = if ctx.intercept.is_enabled() {
                        let head_text = String::from_utf8_lossy(&forward_head).into_owned();
                        let original_wire = build_request_wire(
                            &forward_head,
                            &body,
                            was_chunked,
                            &raw_trailers,
                        );
                        let req_body = match String::from_utf8(body.clone()) {
                            Ok(text) => RequestBody::Utf8(text),
                            Err(e) => RequestBody::RawBytes(e.into_bytes()),
                        };
                        match ctx.intercept.enqueue(
                            target.clone(),
                            head_text,
                            req_body,
                            original_wire,
                            was_chunked,
                        ) {
                            Some(pending) => Some(pending.wait().await),
                            None => None,
                        }
                    } else {
                        None
                    };

                    let (wire_to_send, separate_history_raw, method, eff_target, keep_alive, edited) =
                        match decision {
                            Some(InterceptDecision::Drop) => {
                                let _ = client.get_mut().shutdown().await;
                                return Ok(());
                            }
                            Some(InterceptDecision::ForwardModified {
                                head_text,
                                body: mod_body,
                                auto_content_length,
                            }) => {
                                let body_bytes = match &mod_body {
                                    RequestBody::Utf8(s) => s.as_bytes(),
                                    RequestBody::RawBytes(b) => b.as_slice(),
                                };
                                let final_head_str = if auto_content_length {
                                    apply_auto_content_length(&head_text, body_bytes, true)
                                } else {
                                    head_text.trim_end_matches(['\r', '\n']).to_string()
                                };
                                let final_head = final_head_str.into_bytes();
                                let mut wire =
                                    Vec::with_capacity(final_head.len() + 4 + body_bytes.len());
                                wire.extend_from_slice(&final_head);
                                wire.extend_from_slice(b"\r\n\r\n");
                                wire.extend_from_slice(body_bytes);

                                let (method, eff_target, keep_alive) =
                                    parse_modified_head_metadata(&final_head)
                                        .unwrap_or_else(|| {
                                            (req_head.method.clone(), origin_target.clone(), false)
                                        });
                                (wire, None, method, eff_target, keep_alive, true)
                            }
                            Some(InterceptDecision::ForwardOriginal) | None => {
                                let wire = build_request_wire(
                                    &forward_head,
                                    &body,
                                    was_chunked,
                                    &raw_trailers,
                                );
                                let history_raw = if was_chunked {
                                    let mut raw =
                                        Vec::with_capacity(forward_head.len() + 4 + body.len());
                                    raw.extend_from_slice(&forward_head);
                                    raw.extend_from_slice(b"\r\n\r\n");
                                    raw.extend_from_slice(&body);
                                    Some(raw)
                                } else {
                                    None
                                };
                                (
                                    wire,
                                    history_raw,
                                    req_head.method.clone(),
                                    origin_target.clone(),
                                    req_head.keep_alive,
                                    false,
                                )
                            }
                        };

                    let mut upstream = match take_or_connect_upstream(
                        &mut upstream_slot,
                        &target,
                        &ctx.upstream_tls,
                    )
                    .await
                    {
                        Ok(conn) => conn,
                        Err(err) => {
                            let _ =
                                write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                            return Err(err);
                        }
                    };

                    let started = Instant::now();
                    upstream.reader.get_mut().write_all(&wire_to_send).await?;
                    upstream.reader.get_mut().flush().await?;
                    let req_raw_history = separate_history_raw.unwrap_or(wire_to_send);
                    (
                        upstream,
                        method,
                        eff_target,
                        keep_alive,
                        req_raw_history,
                        edited,
                        false,
                        started,
                    )
                }
            };

        let resp = match read_raw_response(
            &mut upstream.reader,
            &effective_method,
            MAX_CAPTURE_BODY_BYTES,
        )
        .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let _ = write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                return Err(err.into());
            }
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut resp_raw = Vec::with_capacity(resp.raw_head.len() + 4 + resp.body.len());
        resp_raw.extend_from_slice(&resp.raw_head);
        resp_raw.extend_from_slice(b"\r\n\r\n");
        resp_raw.extend_from_slice(&resp.body);

        let (path, query) = split_path_and_query(&effective_target);
        let mime_type = resp
            .content_type
            .as_deref()
            .and_then(|ct| ct.split(';').next())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        let entry = NewHistoryEntry {
            timestamp_ms: now_unix_ms(),
            scheme: target.scheme.clone(),
            host: target.host.clone(),
            port: target.port,
            method: effective_method.clone(),
            path,
            query,
            status_code: resp.status_code,
            mime_type,
            duration_ms,
            tls: is_tls || target.scheme.eq_ignore_ascii_case("https"),
            edited: req_edited,
            truncated: req_truncated || resp.truncated,
            request_raw: req_raw_history,
            response_raw: resp_raw,
            response_content_encoding: resp.content_encoding.clone(),
        };

        client.get_mut().write_all(&resp.raw_head).await?;
        client.get_mut().write_all(b"\r\n\r\n").await?;

        if resp.is_upgrade_101 {
            client.get_mut().flush().await?;
            ctx.record_history(entry).await;
            let _ = tokio::io::copy_bidirectional(client, &mut upstream.reader).await;
            return Ok(());
        }

        let no_body = effective_method.eq_ignore_ascii_case("HEAD")
            || resp.status_code == 204
            || resp.status_code == 304;
        if !no_body {
            if resp.is_chunked {
                write_chunked_body(client.get_mut(), &resp.body, &[]).await?;
            } else if !resp.body.is_empty() {
                client.get_mut().write_all(&resp.body).await?;
            }
        }
        client.get_mut().flush().await?;

        ctx.record_history(entry).await;

        if !effective_keep_alive || !resp.keep_alive {
            return Ok(());
        }

        upstream_slot = Some(upstream);
    }
}

async fn read_and_maybe_stream_request_body<S>(
    client: &mut BufReader<S>,
    req_head: &RequestHead,
    forward_head: &[u8],
    target: &TargetEndpoint,
    upstream_slot: &mut Option<UpstreamConn>,
    ctx: &ProxyContext,
) -> Result<ClientBody, ConnError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if req_head.is_chunked {
        return read_chunked_or_stream(
            client,
            forward_head,
            target,
            upstream_slot,
            &ctx.upstream_tls,
        )
        .await;
    }

    let Some(content_length) = req_head.content_length else {
        return Ok(ClientBody::Buffered {
            body: Vec::new(),
            was_chunked: false,
            raw_trailers: Vec::new(),
        });
    };

    if content_length > MAX_CAPTURE_BODY_BYTES {
        let mut upstream =
            take_or_connect_upstream(upstream_slot, target, &ctx.upstream_tls).await?;
        let started = Instant::now();
        upstream.reader.get_mut().write_all(forward_head).await?;
        upstream.reader.get_mut().write_all(b"\r\n\r\n").await?;
        let mut captured_prefix = Vec::with_capacity(MAX_CAPTURE_BODY_BYTES);
        stream_exact_bytes(
            client,
            upstream.reader.get_mut(),
            content_length,
            &mut captured_prefix,
        )
        .await?;
        upstream.reader.get_mut().flush().await?;
        return Ok(ClientBody::OversizedStreamed {
            captured_prefix,
            upstream,
            started,
        });
    }

    let mut body = Vec::with_capacity(content_length);
    read_exact_into(client, content_length, &mut body).await?;
    Ok(ClientBody::Buffered {
        body,
        was_chunked: false,
        raw_trailers: Vec::new(),
    })
}

async fn read_chunked_or_stream<S>(
    client: &mut BufReader<S>,
    forward_head: &[u8],
    target: &TargetEndpoint,
    upstream_slot: &mut Option<UpstreamConn>,
    upstream_tls: &Arc<ClientConfig>,
) -> Result<ClientBody, ConnError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut body = Vec::new();
    let mut raw_trailers = Vec::new();

    loop {
        let size_line =
            read_line_crlf_capped(client, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                .await?;
        let chunk_size = parse_chunk_size(&size_line)?;
        if chunk_size == 0 {
            read_trailers_buffered(client, &mut raw_trailers).await?;
            return Ok(ClientBody::Buffered {
                body,
                was_chunked: true,
                raw_trailers,
            });
        }

        let exceeds = body
            .len()
            .checked_add(chunk_size)
            .is_none_or(|total| total > MAX_CAPTURE_BODY_BYTES);
        if exceeds {
            let mut upstream =
                take_or_connect_upstream(upstream_slot, target, upstream_tls).await?;
            let started = Instant::now();
            upstream.reader.get_mut().write_all(forward_head).await?;
            upstream.reader.get_mut().write_all(b"\r\n\r\n").await?;

            if !body.is_empty() {
                let prefix_header = format!("{:x}\r\n", body.len());
                upstream
                    .reader
                    .get_mut()
                    .write_all(prefix_header.as_bytes())
                    .await?;
                upstream.reader.get_mut().write_all(&body).await?;
                upstream.reader.get_mut().write_all(b"\r\n").await?;
            }

            // Stream the chunk that pushed us over MAX_CAPTURE_BODY_BYTES.
            upstream.reader.get_mut().write_all(&size_line).await?;
            upstream.reader.get_mut().write_all(b"\r\n").await?;
            stream_exact_bytes(client, upstream.reader.get_mut(), chunk_size, &mut body).await?;
            consume_chunk_terminator(client).await?;
            upstream.reader.get_mut().write_all(b"\r\n").await?;

            // Stream remaining chunks and trailers verbatim.
            loop {
                let next_line = read_line_crlf_capped(
                    client,
                    MAX_CHUNK_SIZE_LINE_BYTES,
                    chunk_size_line_too_large,
                )
                .await?;
                let next_size = parse_chunk_size(&next_line)?;
                upstream.reader.get_mut().write_all(&next_line).await?;
                upstream.reader.get_mut().write_all(b"\r\n").await?;

                if next_size == 0 {
                    stream_trailers(client, upstream.reader.get_mut()).await?;
                    break;
                }

                stream_exact_bytes(client, upstream.reader.get_mut(), next_size, &mut body).await?;
                consume_chunk_terminator(client).await?;
                upstream.reader.get_mut().write_all(b"\r\n").await?;
            }

            upstream.reader.get_mut().flush().await?;
            return Ok(ClientBody::OversizedStreamed {
                captured_prefix: body,
                upstream,
                started,
            });
        }

        read_exact_into(client, chunk_size, &mut body).await?;
        consume_chunk_terminator(client).await?;
    }
}

async fn stream_exact_bytes<R, W>(
    reader: &mut R,
    writer: &mut W,
    mut remaining: usize,
    captured: &mut Vec<u8>,
) -> Result<(), ConnError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut scratch = vec![0u8; STREAM_BUF_BYTES];
    while remaining > 0 {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(WireError::UnexpectedEof.into());
        }
        let take = chunk.len().min(remaining).min(scratch.len());
        scratch[..take].copy_from_slice(&chunk[..take]);
        reader.consume(take);

        let room = MAX_CAPTURE_BODY_BYTES.saturating_sub(captured.len());
        if room > 0 {
            let keep = take.min(room);
            captured.extend_from_slice(&scratch[..keep]);
        }

        writer.write_all(&scratch[..take]).await?;
        remaining -= take;
    }
    Ok(())
}

async fn read_exact_into<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    mut remaining: usize,
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    while remaining > 0 {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(WireError::UnexpectedEof);
        }
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        remaining -= take;
    }
    Ok(())
}

async fn read_trailers_buffered<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    let mut trailer_bytes = 0usize;
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
        let trailer = read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge)
            .await
            .map_err(|e| match e {
                WireError::HeaderTooLarge(_) => WireError::HeaderTooLarge(MAX_HEADER_BYTES),
                other => other,
            })?;
        if trailer.is_empty() {
            break;
        }
        trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
        if trailer_bytes > MAX_HEADER_BYTES {
            return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES));
        }
        out.extend_from_slice(&trailer);
        out.extend_from_slice(b"\r\n");
    }
    Ok(())
}

async fn stream_trailers<R, W>(reader: &mut R, writer: &mut W) -> Result<(), ConnError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut trailer_bytes = 0usize;
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
        let trailer = read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge)
            .await
            .map_err(|e| match e {
                WireError::HeaderTooLarge(_) => WireError::HeaderTooLarge(MAX_HEADER_BYTES),
                other => other,
            })?;
        writer.write_all(&trailer).await?;
        writer.write_all(b"\r\n").await?;
        if trailer.is_empty() {
            break;
        }
        trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
        if trailer_bytes > MAX_HEADER_BYTES {
            return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES).into());
        }
    }
    Ok(())
}

async fn write_chunked_body<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
    raw_trailers: &[u8],
) -> io::Result<()> {
    if !body.is_empty() {
        let size_hdr = format!("{:x}\r\n", body.len());
        writer.write_all(size_hdr.as_bytes()).await?;
        writer.write_all(body).await?;
        writer.write_all(b"\r\n").await?;
    }
    writer.write_all(b"0\r\n").await?;
    if !raw_trailers.is_empty() {
        writer.write_all(raw_trailers).await?;
    }
    writer.write_all(b"\r\n").await
}

fn build_request_wire(
    forward_head: &[u8],
    body: &[u8],
    was_chunked: bool,
    raw_trailers: &[u8],
) -> Vec<u8> {
    let mut wire = Vec::with_capacity(forward_head.len() + body.len() + raw_trailers.len() + 32);
    wire.extend_from_slice(forward_head);
    wire.extend_from_slice(b"\r\n\r\n");
    if was_chunked {
        if !body.is_empty() {
            wire.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
            wire.extend_from_slice(body);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n");
        wire.extend_from_slice(raw_trailers);
        wire.extend_from_slice(b"\r\n");
    } else {
        wire.extend_from_slice(body);
    }
    wire
}

async fn take_or_connect_upstream(
    slot: &mut Option<UpstreamConn>,
    target: &TargetEndpoint,
    upstream_tls: &Arc<ClientConfig>,
) -> Result<UpstreamConn, ConnError> {
    if let Some(conn) = slot.take()
        && conn.target == *target
    {
        return Ok(conn);
    }

    let host = strip_ipv6_brackets(&target.host);
    let tcp = TcpStream::connect((host, target.port))
        .await
        .map_err(|e| ConnError::Upstream(format!("{}:{}: {e}", target.host, target.port)))?;
    let _ = tcp.set_nodelay(true);

    let stream = if target.scheme.eq_ignore_ascii_case("https") {
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|e| ConnError::Upstream(format!("invalid TLS server name {host:?}: {e}")))?;
        let tls = TlsConnector::from(Arc::clone(upstream_tls))
            .connect(server_name, tcp)
            .await
            .map_err(|e| ConnError::Upstream(format!("TLS handshake to {host}: {e}")))?;
        ProxyStream::Tls(Box::new(tls))
    } else {
        ProxyStream::Plain(tcp)
    };

    Ok(UpstreamConn {
        target: target.clone(),
        reader: BufReader::new(stream),
    })
}

async fn write_simple_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: &str,
) -> io::Result<()> {
    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    writer.write_all(resp.as_bytes()).await?;
    writer.flush().await
}

async fn read_request_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<RequestHead>, WireError> {
    let Some(raw_head) = read_head_bytes(reader).await? else {
        return Ok(None);
    };
    let head = parse_request_head(&raw_head)?;
    Ok(Some(head))
}

fn parse_request_head(raw_head: &[u8]) -> Result<RequestHead, WireError> {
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
                let framing = parse_framing_headers(req.headers)?;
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
    let keep_alive = !has_te_and_cl && compute_keep_alive(&framing, minor_version);
    Ok(RequestHead {
        raw_head: raw_head.to_vec(),
        method,
        target,
        host_header: framing.host_header,
        content_length: framing.content_length,
        is_chunked: framing.is_chunked,
        keep_alive,
    })
}

fn parse_modified_head_metadata(raw_head: &[u8]) -> Option<(String, String, bool)> {
    let head = parse_request_head(raw_head).ok()?;
    Some((head.method, head.target, head.keep_alive))
}

struct FramingHeaders {
    host_header: Option<String>,
    content_length: Option<usize>,
    has_transfer_encoding: bool,
    is_chunked: bool,
    has_conn_close: bool,
    has_conn_keep_alive: bool,
}

fn parse_framing_headers(headers: &[httparse::Header<'_>]) -> Result<FramingHeaders, WireError> {
    let mut host_header = None;
    let mut content_length: Option<usize> = None;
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
        } else if h.name.eq_ignore_ascii_case("connection")
            && let Some(v) = val_str
        {
            if has_token_ci(v, "close") {
                has_conn_close = true;
            }
            if has_token_ci(v, "keep-alive") {
                has_conn_keep_alive = true;
            }
        }
    }

    let is_chunked = last_transfer_coding.as_deref() == Some("chunked");
    Ok(FramingHeaders {
        host_header,
        content_length,
        has_transfer_encoding,
        is_chunked,
        has_conn_close,
        has_conn_keep_alive,
    })
}

fn compute_keep_alive(framing: &FramingHeaders, minor_version: u8) -> bool {
    if minor_version >= 1 {
        !framing.has_conn_close
    } else {
        framing.has_conn_keep_alive && !framing.has_conn_close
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

async fn read_head_bytes<R: AsyncBufRead + Unpin>(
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

fn normalize_head_for_parse(raw_head: &[u8]) -> Vec<u8> {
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

async fn read_line_crlf_capped<R: AsyncBufRead + Unpin>(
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

fn parse_chunk_size(line: &[u8]) -> Result<usize, WireError> {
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

fn chunk_size_line_too_large(max_len: usize) -> WireError {
    WireError::InvalidChunkedEncoding(format!("chunk size line exceeds {max_len} bytes"))
}

fn chunk_terminator_invalid(_max_len: usize) -> WireError {
    WireError::InvalidChunkedEncoding("expected CRLF after chunk payload".into())
}

async fn consume_chunk_terminator<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<(), WireError> {
    let line = read_line_crlf_capped(reader, 0, chunk_terminator_invalid).await?;
    if !line.is_empty() {
        return Err(WireError::InvalidChunkedEncoding(
            "expected CRLF after chunk payload".into(),
        ));
    }
    Ok(())
}

fn parse_connect_authority(target: &str) -> Result<(String, u16), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("empty CONNECT target".into());
    }
    parse_host_port(trimmed, 443)
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, rest)) = after_bracket.split_once(']') else {
            return Err(format!("unclosed IPv6 bracket in {authority:?}"));
        };
        if host.is_empty() {
            return Err(format!("empty IPv6 host in {authority:?}"));
        }
        let port = if rest.is_empty() {
            default_port
        } else if let Some(port_str) = rest.strip_prefix(':') {
            parse_port(port_str, authority)?
        } else {
            return Err(format!("invalid IPv6 authority {authority:?}"));
        };
        return Ok((host.to_string(), port));
    }

    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("empty host in {authority:?}"));
        }
        let port = parse_port(port_str, authority)?;
        Ok((host.to_string(), port))
    } else {
        Ok((authority.to_string(), default_port))
    }
}

fn parse_port(port_str: &str, authority: &str) -> Result<u16, String> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid port in {authority:?}"))?;
    if port == 0 {
        return Err(format!("port 0 not allowed in {authority:?}"));
    }
    Ok(port)
}

fn is_absolute_http_target(target: &str) -> bool {
    target.len() >= 7 && target[..7].eq_ignore_ascii_case("http://")
        || target.len() >= 8 && target[..8].eq_ignore_ascii_case("https://")
}

fn parse_absolute_http_target(target: &str) -> Result<(TargetEndpoint, String), String> {
    let (scheme, rest) = if target.len() >= 7 && target[..7].eq_ignore_ascii_case("http://") {
        ("http", &target[7..])
    } else if target.len() >= 8 && target[..8].eq_ignore_ascii_case("https://") {
        ("https", &target[8..])
    } else {
        return Err(format!("unsupported absolute URI {target:?}"));
    };

    let split_idx = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority_raw = &rest[..split_idx];
    let authority = authority_raw
        .rsplit_once('@')
        .map_or(authority_raw, |(_, host_part)| host_part);
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = parse_host_port(authority, default_port)?;

    let tail = &rest[split_idx..];
    let origin_target = match tail.split('#').next().unwrap_or("") {
        "" => "/".to_string(),
        s if s.starts_with('?') => format!("/{s}"),
        s => s.to_string(),
    };

    Ok((
        TargetEndpoint {
            scheme: scheme.to_string(),
            host,
            port,
        },
        origin_target,
    ))
}

fn resolve_target(
    req_head: &RequestHead,
    tunnel_target: Option<&TargetEndpoint>,
    is_tls: bool,
) -> Result<(TargetEndpoint, String), String> {
    if is_tls && let Some(tunnel) = tunnel_target {
        let origin_target = if is_absolute_http_target(&req_head.target) {
            parse_absolute_http_target(&req_head.target)?.1
        } else {
            req_head.target.clone()
        };
        return Ok((tunnel.clone(), origin_target));
    }

    if is_absolute_http_target(&req_head.target) {
        return parse_absolute_http_target(&req_head.target);
    }

    let host_header = req_head
        .host_header
        .as_deref()
        .ok_or_else(|| "missing Host header on origin-form HTTP request".to_string())?;
    let (host, port) = parse_host_port(host_header, 80)?;
    Ok((
        TargetEndpoint {
            scheme: "http".to_string(),
            host,
            port,
        },
        req_head.target.clone(),
    ))
}

/// Rewrites only the request-line target (when `new_target` is `Some`) and strips hop-by-hop
/// `Proxy-Connection` headers while preserving all remaining header bytes verbatim.
fn rewrite_request_head(raw_head: &[u8], new_target: Option<&str>) -> Vec<u8> {
    let mut kept_lines: Vec<Vec<u8>> = Vec::new();
    let mut pos = 0usize;
    let mut line_index = 0usize;

    while pos <= raw_head.len() {
        let rel_nl = raw_head[pos..].iter().position(|&b| b == b'\n');
        let (line_end, next_pos) = match rel_nl {
            Some(off) => (pos + off, pos + off + 1),
            None => (raw_head.len(), raw_head.len() + 1),
        };
        let has_cr = line_end > pos && raw_head[line_end - 1] == b'\r';
        let content_end = if has_cr { line_end - 1 } else { line_end };
        let line = &raw_head[pos..content_end];

        if line_index == 0 {
            if let Some(origin_target) = new_target {
                let rewritten = rewrite_request_line(line, origin_target);
                kept_lines.push(rewritten);
            } else {
                kept_lines.push(line.to_vec());
            }
        } else if !is_proxy_connection_header(line) {
            kept_lines.push(line.to_vec());
        }

        line_index += 1;
        pos = next_pos;
    }

    let mut out = Vec::with_capacity(raw_head.len());
    for (idx, line) in kept_lines.iter().enumerate() {
        if idx > 0 {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(line);
    }
    out
}

fn rewrite_request_line(line: &[u8], new_target: &str) -> Vec<u8> {
    let Some(sp1) = line.iter().position(|&b| b == b' ') else {
        return line.to_vec();
    };
    let rest = &line[sp1 + 1..];
    let Some(sp2) = rest.iter().rposition(|&b| b == b' ') else {
        return line.to_vec();
    };
    let method = &line[..sp1];
    let version = &rest[sp2 + 1..];

    let mut out = Vec::with_capacity(method.len() + 1 + new_target.len() + 1 + version.len());
    out.extend_from_slice(method);
    out.push(b' ');
    out.extend_from_slice(new_target.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version);
    out
}

fn is_proxy_connection_header(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return false;
    };
    let name = &line[..colon];
    name.trim_ascii().eq_ignore_ascii_case(b"proxy-connection")
}

fn split_path_and_query(origin_target: &str) -> (String, String) {
    match origin_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (origin_target.to_string(), String::new()),
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    let trimmed = host.trim();
    trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
}

fn now_unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}
