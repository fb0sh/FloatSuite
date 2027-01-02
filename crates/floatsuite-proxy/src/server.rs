//! Async HTTP/HTTPS MITM proxy server with streaming oversized bypass and tunnel fallbacks.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::{self, IoSlice};
use std::net::{Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use floatsuite_core::ca::CaAuthority;
use floatsuite_core::http_wire::{
    MAX_CAPTURE_BODY_BYTES, MAX_CHUNK_SIZE_LINE_BYTES, MAX_HEADER_BYTES, MAX_INTERIM_RESPONSES,
    ParsedRequestHead, ParsedResponseHead, RequestBody, TargetEndpoint, WireError,
    apply_auto_content_length, chunk_size_line_too_large, consume_chunk_terminator,
    decompress_body_prefix, normalize_head_crlf, parse_chunk_size, parse_request_head,
    parse_response_head, read_head_bytes, read_line_crlf_capped, strip_content_encoding_header,
};
use floatsuite_core::proxy_rules::{MatchReplaceScope, ProxyRuntimeRules};
use floatsuite_core::repeater::build_tls_client_config;
use floatsuite_core::sse::is_sse_content_type;
use floatsuite_core::storage::{
    HistoryStore, HistorySummary, NewHistoryEntry, NewWsConnection, NewWsMessage, WsMessageSummary,
};
use floatsuite_core::ws_wire::{
    MAX_WS_CAPTURE_BYTES, WsDirection, WsOpcode, inflate_permessage_deflate,
    is_websocket_upgrade_head, read_ws_frame, strip_ws_extensions_header, write_ws_frame,
};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use thiserror::Error;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::browser_relay::{
    BROWSER_RELAY_HEADER, BrowserRelayMode, BrowserRelayRequest, BrowserRelayResponse,
    BrowserRelayTransport, ProxyBrowserRelay,
};
use crate::intercept::{InterceptController, InterceptDecision};
use crate::plugin_hook::{
    ProxyPluginHook, ProxyRequestDecision, ProxyRequestHookInput, ProxyRequestMeta,
    ProxyResponseHookInput, ProxyResponseMeta, extract_raw_headers, rebuild_request_head,
    rebuild_response_head,
};

const IO_BUF_BYTES: usize = 32 * 1024;
const INITIAL_BODY_CAP_BYTES: usize = 64 * 1024;
const HISTORY_WRITER_QUEUE_CAP: usize = 4096;
const HISTORY_WRITER_MAX_BATCH: usize = 128;
const WS_WRITER_QUEUE_CAP: usize = 4096;
const WS_WRITER_MAX_BATCH: usize = 128;
const WS_CLOSE_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_CONNECTIONS: usize = 512;
const CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(60);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_RESPONSE_HEAD_TIMEOUT: Duration = Duration::from_secs(60);
const UPSTREAM_POOL_MAX_PER_TARGET: usize = 8;
const UPSTREAM_POOL_MAX_TOTAL: usize = 128;
const UPSTREAM_POOL_IDLE_TTL: Duration = Duration::from_secs(45);
const RESPONSE_MR_OFFLOAD_THRESHOLD: usize = 16 * 1024;

fn generate_plugin_internal_token() -> String {
    let mut bytes = [0u8; 16];
    cached_upstream_tls_config(false)
        .crypto_provider()
        .secure_random
        .fill(&mut bytes)
        .expect("CSPRNG failed to generate plugin internal token");
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
    }
    out
}

static STRICT_TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
static RELAXED_TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

fn cached_upstream_tls_config(strict: bool) -> Arc<ClientConfig> {
    let slot = if strict {
        &STRICT_TLS_CONFIG
    } else {
        &RELAXED_TLS_CONFIG
    };
    Arc::clone(slot.get_or_init(|| build_tls_client_config(strict)))
}

/// Events emitted by the running proxy server to the UI/backend bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyEvent {
    Started(SocketAddr),
    Stopped,
    Error(String),
    HistoryAdded(HistorySummary),
    WsMessageAdded(WsMessageSummary),
    InterceptQueued(crate::intercept::InterceptedRequest),
    InterceptResolved(u64),
}

/// Internal header attached by FloatSuite plugins when sending active probes via the local
/// proxy (`proxy: true`). Stripped before forwarding upstream; bypasses manual Intercept and
/// plugin `onRequest`/`onResponse` hooks to prevent deadlocks and infinite recursion while still
/// recording traffic in History.
pub const PLUGIN_INTERNAL_HEADER: &str = "X-FloatSuite-Plugin-Internal";

/// Configuration passed to [`start_proxy`].
#[derive(Clone)]
pub struct ProxyConfig {
    pub listen_addr: String,
    pub strict_upstream_tls: bool,
    pub plugin_hook: Option<Arc<dyn ProxyPluginHook>>,
    pub rules: ProxyRuntimeRules,
    pub browser_relay: Option<Arc<dyn ProxyBrowserRelay>>,
    pub browser_relay_mode: BrowserRelayMode,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8080".to_owned(),
            strict_upstream_tls: false,
            plugin_hook: None,
            rules: ProxyRuntimeRules::default(),
            browser_relay: None,
            browser_relay_mode: BrowserRelayMode::HeaderTriggered,
        }
    }
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("listen_addr", &self.listen_addr)
            .field("strict_upstream_tls", &self.strict_upstream_tls)
            .field("has_plugin_hook", &self.plugin_hook.is_some())
            .field("rules", &self.rules)
            .field("has_browser_relay", &self.browser_relay.is_some())
            .field("browser_relay_mode", &self.browser_relay_mode)
            .finish()
    }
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
    rules: Arc<RwLock<(Arc<ProxyRuntimeRules>, u64)>>,
    upstream_pool: Arc<UpstreamPool>,
    plugin_internal_token: String,
    enforce_plugin_internal_token: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
}

impl ProxyHandle {
    /// Returns the per-session random 128-bit secret token required in
    /// [`PLUGIN_INTERNAL_HEADER`] to bypass manual Intercept, Match & Replace, and plugin hooks.
    ///
    /// Calling this method enables strict exact-token matching on this proxy instance.
    pub fn plugin_internal_token(&self) -> &str {
        self.enforce_plugin_internal_token
            .store(true, Ordering::Release);
        &self.plugin_internal_token
    }

    /// Updates live Burp-style proxy rules (Intercept filters, Upstream Proxy, TLS Pass-Through,
    /// Hostname Resolution, Match & Replace) without restarting the proxy listener.
    pub fn update_rules(&self, rules: ProxyRuntimeRules) {
        if let Ok(mut guard) = self.rules.write() {
            let next_version = guard.1.wrapping_add(1);
            *guard = (Arc::new(rules), next_version);
        }
        self.upstream_pool.clear();
    }

    /// Stops accepting new connections, aborts active connection tasks, and waits for shutdown.
    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.accept_task.await;
    }
}

struct ProxyContext {
    ca: Arc<CaAuthority>,
    upstream_tls: Arc<ClientConfig>,
    upstream_pool: Arc<UpstreamPool>,
    intercept: InterceptController,
    rules: Arc<RwLock<(Arc<ProxyRuntimeRules>, u64)>>,
    plugin_internal_token: String,
    enforce_plugin_internal_token: Arc<AtomicBool>,
    plugin_hook: Option<Arc<dyn ProxyPluginHook>>,
    browser_relay: Option<Arc<dyn ProxyBrowserRelay>>,
    browser_relay_mode: BrowserRelayMode,
    history_tx: RwLock<Option<mpsc::Sender<NewHistoryEntry>>>,
    ws_msg_tx: RwLock<Option<mpsc::Sender<NewWsMessage>>>,
    history_store: Option<Arc<HistoryStore>>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ProxyContext {
    fn rules_snapshot(&self) -> (Arc<ProxyRuntimeRules>, u64) {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        (Arc::clone(&guard.0), guard.1)
    }

    fn emit(&self, event: ProxyEvent) {
        let _ = self.events.send(event);
        (self.wake)();
    }

    fn emit_error(&self, message: String) {
        self.emit(ProxyEvent::Error(message));
    }

    fn close_history_writer(&self) {
        if let Ok(mut slot) = self.history_tx.write() {
            slot.take();
        }
    }

    fn close_ws_writer(&self) {
        if let Ok(mut slot) = self.ws_msg_tx.write() {
            slot.take();
        }
    }

    async fn record_history(&self, entry: NewHistoryEntry) {
        // Fast path: non-blocking `try_send` under shared read lock (zero `Sender` clone, zero
        // mutex contention across concurrent connections when the 4096-entry channel has room).
        let pending = {
            let guard = self.history_tx.read().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = guard.as_ref() else {
                return;
            };
            match tx.try_send(entry) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(e)) => Some((tx.clone(), e)),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    drop(guard);
                    self.emit_error("history writer channel closed".to_owned());
                    return;
                }
            }
        };
        if let Some((tx, entry)) = pending
            && tx.send(entry).await.is_err()
        {
            self.emit_error("history writer channel closed".to_owned());
        }
    }

    async fn record_ws_connection(&self, entry: NewWsConnection) -> i64 {
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return 0;
        };
        match tokio::task::spawn_blocking(move || store.insert_ws_connection(entry)).await {
            Ok(Ok(id)) => id,
            Ok(Err(err)) => {
                self.emit_error(format!("ws connection insert failed: {err}"));
                0
            }
            Err(_) => 0,
        }
    }

    async fn mark_ws_connection_closed(&self, connection_id: i64) {
        if connection_id <= 0 {
            return;
        }
        let Some(store) = self.history_store.as_ref().map(Arc::clone) else {
            return;
        };
        let closed_at = now_unix_ms();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = store.mark_ws_connection_closed(connection_id, closed_at);
        })
        .await;
    }

    fn record_ws_message(&self, entry: NewWsMessage) {
        if entry.connection_id <= 0 {
            return;
        }
        let guard = self.ws_msg_tx.read().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(entry);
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

enum BodyBuf {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl BodyBuf {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Shared(a) => a.as_ref(),
        }
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }

    fn clear(&mut self) {
        match self {
            Self::Owned(v) => v.clear(),
            Self::Shared(_) => *self = Self::Owned(Vec::new()),
        }
    }

    /// Converts an owned `Vec<u8>` into a shared `Arc<[u8]>` in-place once, then returns O(1)
    /// `Arc::clone` handles on subsequent calls to avoid repeated multi-MB body copies.
    fn share_arc(&mut self) -> Arc<[u8]> {
        match self {
            Self::Shared(a) => Arc::clone(a),
            Self::Owned(v) => {
                let moved = std::mem::take(v);
                let shared: Arc<[u8]> = Arc::from(moved);
                *self = Self::Shared(Arc::clone(&shared));
                shared
            }
        }
    }
}

struct UpstreamConn {
    target: TargetEndpoint,
    rules_version: u64,
    reader: BufReader<ProxyStream>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UpstreamPoolKey {
    scheme: String,
    host: String,
    port: u16,
    rules_version: u64,
}

trait UpstreamPoolKeyLookup {
    fn key_parts(&self) -> (&str, &str, u16, u64);
}

impl UpstreamPoolKeyLookup for UpstreamPoolKey {
    fn key_parts(&self) -> (&str, &str, u16, u64) {
        (
            self.scheme.as_str(),
            self.host.as_str(),
            self.port,
            self.rules_version,
        )
    }
}

struct UpstreamPoolKeyRef<'a> {
    scheme: &'a str,
    host: &'a str,
    port: u16,
    rules_version: u64,
}

impl UpstreamPoolKeyLookup for UpstreamPoolKeyRef<'_> {
    fn key_parts(&self) -> (&str, &str, u16, u64) {
        (self.scheme, self.host, self.port, self.rules_version)
    }
}

impl<'a> std::borrow::Borrow<dyn UpstreamPoolKeyLookup + 'a> for UpstreamPoolKey {
    fn borrow(&self) -> &(dyn UpstreamPoolKeyLookup + 'a) {
        self
    }
}

impl PartialEq for dyn UpstreamPoolKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn UpstreamPoolKeyLookup + '_ {}

impl std::hash::Hash for dyn UpstreamPoolKeyLookup + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (scheme, host, port, rules_version) = self.key_parts();
        scheme.hash(state);
        host.hash(state);
        port.hash(state);
        rules_version.hash(state);
    }
}

impl UpstreamPoolKey {
    fn from_target(target: &TargetEndpoint, rules_version: u64) -> Self {
        Self {
            scheme: target.scheme.clone(),
            host: target.host.clone(),
            port: target.port,
            rules_version,
        }
    }
}

struct PooledUpstream {
    conn: UpstreamConn,
    idle_since: Instant,
}

struct UpstreamPoolInner {
    buckets: HashMap<UpstreamPoolKey, VecDeque<PooledUpstream>>,
    total: usize,
}

/// Bounded cross-connection keep-alive pool keyed by `(TargetEndpoint, rules_version)`.
struct UpstreamPool {
    inner: Mutex<UpstreamPoolInner>,
}

impl UpstreamPool {
    fn new() -> Self {
        Self {
            inner: Mutex::new(UpstreamPoolInner {
                buckets: HashMap::new(),
                total: 0,
            }),
        }
    }

    fn take(&self, target: &TargetEndpoint, rules_version: u64) -> Option<UpstreamConn> {
        let key_ref = UpstreamPoolKeyRef {
            scheme: target.scheme.as_str(),
            host: target.host.as_str(),
            port: target.port,
            rules_version,
        };
        let lookup: &dyn UpstreamPoolKeyLookup = &key_ref;
        let now = Instant::now();
        let mut expired: Vec<UpstreamConn> = Vec::new();
        loop {
            let candidate = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let UpstreamPoolInner { buckets, total } = &mut *inner;
                if *total == 0 {
                    break;
                }
                let mut popped = None;
                let mut remove_bucket = false;
                if let Some(bucket) = buckets.get_mut(lookup) {
                    while let Some(entry) = bucket.pop_back() {
                        *total = total.saturating_sub(1);
                        if now.saturating_duration_since(entry.idle_since) <= UPSTREAM_POOL_IDLE_TTL
                        {
                            popped = Some(entry.conn);
                            break;
                        }
                        expired.push(entry.conn);
                    }
                    remove_bucket = bucket.is_empty();
                }
                if remove_bucket {
                    buckets.remove(lookup);
                }
                popped
            };
            let Some(conn) = candidate else {
                break;
            };
            // Probe socket liveness outside the pool mutex so `poll_peek` never blocks peers.
            if !is_upstream_idle_dead(&conn) {
                drop(expired);
                return Some(conn);
            }
            expired.push(conn);
        }
        drop(expired);
        None
    }

    fn put(&self, conn: UpstreamConn) {
        if is_upstream_idle_dead(&conn) {
            return;
        }
        let now = Instant::now();
        let mut evicted_conns: Vec<UpstreamConn> = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let UpstreamPoolInner { buckets, total } = &mut *inner;
            if *total >= UPSTREAM_POOL_MAX_TOTAL {
                let mut evicted = 0usize;
                buckets.retain(|_, bucket| {
                    let mut i = 0usize;
                    while i < bucket.len() {
                        if now.saturating_duration_since(bucket[i].idle_since)
                            > UPSTREAM_POOL_IDLE_TTL
                        {
                            if let Some(stale) = bucket.remove(i) {
                                evicted_conns.push(stale.conn);
                                evicted += 1;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    !bucket.is_empty()
                });
                *total = total.saturating_sub(evicted);

                while *total >= UPSTREAM_POOL_MAX_TOTAL {
                    let oldest_key = buckets
                        .iter()
                        .filter_map(|(k, q)| q.front().map(|e| (k.clone(), e.idle_since)))
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k);
                    let Some(key) = oldest_key else {
                        break;
                    };
                    let mut remove_bucket = false;
                    if let Some(bucket) = buckets.get_mut(&key) {
                        if let Some(stale) = bucket.pop_front() {
                            evicted_conns.push(stale.conn);
                            *total = total.saturating_sub(1);
                        }
                        remove_bucket = bucket.is_empty();
                    }
                    if remove_bucket {
                        buckets.remove(&key);
                    }
                }
            }

            let key_ref = UpstreamPoolKeyRef {
                scheme: conn.target.scheme.as_str(),
                host: conn.target.host.as_str(),
                port: conn.target.port,
                rules_version: conn.rules_version,
            };
            let lookup: &dyn UpstreamPoolKeyLookup = &key_ref;
            let mut popped = 0usize;
            if let Some(bucket) = buckets.get_mut(lookup) {
                while bucket.len() >= UPSTREAM_POOL_MAX_PER_TARGET {
                    if let Some(stale) = bucket.pop_front() {
                        evicted_conns.push(stale.conn);
                        popped += 1;
                    }
                }
                bucket.push_back(PooledUpstream {
                    conn,
                    idle_since: now,
                });
            } else {
                let key = UpstreamPoolKey::from_target(&conn.target, conn.rules_version);
                let mut q = VecDeque::with_capacity(2);
                q.push_back(PooledUpstream {
                    conn,
                    idle_since: now,
                });
                buckets.insert(key, q);
            }
            *total = total.saturating_sub(popped) + 1;
        }
        // Close evicted sockets outside the pool mutex.
        drop(evicted_conns);
    }

    fn clear(&self) {
        let drained = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.total = 0;
            std::mem::take(&mut inner.buckets)
        };
        drop(drained);
    }
}

struct RequestHead {
    raw_head: Vec<u8>,
    parsed: ParsedRequestHead,
}

struct StreamedResponse {
    parsed: ParsedResponseHead,
    raw_message: Vec<u8>,
    truncated: bool,
    edited: bool,
    dropped: bool,
    plugin_tags: Vec<String>,
    plugin_note: String,
}

struct ResponseHookCtx<'a> {
    hook: Option<&'a Arc<dyn ProxyPluginHook>>,
    rules: &'a Arc<ProxyRuntimeRules>,
    intercept: &'a InterceptController,
    force_intercept_response: bool,
    target: &'a TargetEndpoint,
    method: &'a str,
    eff_target: &'a str,
    req_head: &'a [u8],
    req_content_type: Option<&'a str>,
    req_body: Option<&'a Arc<[u8]>>,
}

enum ResponseFailure {
    /// Upstream closed or errored before delivering a single response byte.
    BeforeAnyBytes(ConnError),
    /// Upstream sent at least one byte (or malformed HTTP) or client write failed.
    AfterUpstreamBytes {
        err: ConnError,
        client_head_sent: bool,
    },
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
    #[error("client TLS handshake error: {0}")]
    ClientTls(String),
    #[error("invalid request: {0}")]
    BadRequest(String),
    #[error("target/upstream connect/TLS error: {0}")]
    Upstream(String),
}

impl ConnError {
    /// Returns `true` only for genuine local proxy server malfunctions (such as local CA signing
    /// failures) that should surface as a `ProxyEvent::Error` banner.
    ///
    /// Per-request/per-connection network errors (target server refused/timed out, client TLS
    /// certificate rejection, malformed client requests, or remote drops) are handled directly on
    /// the connection (e.g. `502 Bad Gateway` / `400 Bad Request`) and must NOT alarm the user
    /// with a "代理运行异常" toast.
    fn is_proxy_runtime_error(&self) -> bool {
        matches!(self, Self::Ca(_))
    }
}

/// Starts the async HTTP/HTTPS MITM proxy on `cfg.listen_addr`.
///
/// # Channel Requirements
///
/// `events` **must** be an unbounded [`crossbeam_channel::Sender`] (for example from
/// `crossbeam_channel::unbounded()`). [`InterceptController`] emits
/// [`ProxyEvent::InterceptQueued`] and [`ProxyEvent::InterceptResolved`] while holding its
/// internal lock to guarantee strict event ordering; passing a bounded channel could block
/// proxy worker tasks or deadlock if the consumer thread also invokes controller methods.
pub async fn start_proxy(
    cfg: ProxyConfig,
    ca: Arc<CaAuthority>,
    store: Arc<HistoryStore>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<ProxyHandle, ProxyError> {
    start_proxy_inner(cfg, ca, Some(store), events, wake).await
}

/// Starts a dedicated HTTP/HTTPS MITM Browser Tunnel listener on `listen_addr` that routes every
/// incoming request directly into [`ProxyBrowserRelay`] without writing duplicate History entries
/// or ever opening direct upstream TCP connections.
pub async fn start_browser_tunnel_proxy(
    listen_addr: String,
    ca: Arc<CaAuthority>,
    relay: Arc<dyn ProxyBrowserRelay>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<ProxyHandle, ProxyError> {
    let cfg = ProxyConfig {
        listen_addr,
        strict_upstream_tls: false,
        plugin_hook: None,
        rules: ProxyRuntimeRules::default(),
        browser_relay: Some(relay),
        browser_relay_mode: BrowserRelayMode::Always,
    };
    start_proxy_inner(cfg, ca, None, events, wake).await
}

async fn start_proxy_inner(
    cfg: ProxyConfig,
    ca: Arc<CaAuthority>,
    store: Option<Arc<HistoryStore>>,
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
    let upstream_tls = cached_upstream_tls_config(cfg.strict_upstream_tls);
    let intercept = InterceptController::new(events.clone(), Arc::clone(&wake));
    let rules = Arc::new(RwLock::new((Arc::new(cfg.rules), 1u64)));
    let plugin_internal_token = generate_plugin_internal_token();
    let enforce_plugin_internal_token = Arc::new(AtomicBool::new(false));

    let history_store_for_ctx = store.clone();
    let (history_tx, writer_task, ws_msg_tx, ws_writer_task) = if let Some(writer_store) = store {
        let ws_store = Arc::clone(&writer_store);
        let (history_tx, mut history_rx) =
            mpsc::channel::<NewHistoryEntry>(HISTORY_WRITER_QUEUE_CAP);
        let writer_events = events.clone();
        let writer_wake = Arc::clone(&wake);
        let task = tokio::task::spawn_blocking(move || {
            let mut batch = Vec::with_capacity(HISTORY_WRITER_MAX_BATCH);
            while let Some(first) = history_rx.blocking_recv() {
                batch.clear();
                batch.push(first);
                while batch.len() < HISTORY_WRITER_MAX_BATCH {
                    match history_rx.try_recv() {
                        Ok(item) => batch.push(item),
                        Err(_) => break,
                    }
                }
                let entries =
                    std::mem::replace(&mut batch, Vec::with_capacity(HISTORY_WRITER_MAX_BATCH));
                match writer_store.insert_batch(entries) {
                    Ok(summaries) => {
                        for summary in summaries {
                            let _ = writer_events.send(ProxyEvent::HistoryAdded(summary));
                        }
                        (writer_wake)();
                    }
                    Err(err) => {
                        let _ = writer_events.send(ProxyEvent::Error(format!(
                            "history batch insert failed: {err}"
                        )));
                        (writer_wake)();
                    }
                }
            }
        });

        let (ws_tx, mut ws_rx) = mpsc::channel::<NewWsMessage>(WS_WRITER_QUEUE_CAP);
        let ws_events = events.clone();
        let ws_wake = Arc::clone(&wake);
        let ws_task = tokio::task::spawn_blocking(move || {
            let mut batch = Vec::with_capacity(WS_WRITER_MAX_BATCH);
            while let Some(first) = ws_rx.blocking_recv() {
                batch.clear();
                batch.push(first);
                while batch.len() < WS_WRITER_MAX_BATCH {
                    match ws_rx.try_recv() {
                        Ok(item) => batch.push(item),
                        Err(_) => break,
                    }
                }
                let entries =
                    std::mem::replace(&mut batch, Vec::with_capacity(WS_WRITER_MAX_BATCH));
                match ws_store.insert_ws_message_batch(entries) {
                    Ok(summaries) => {
                        for summary in summaries {
                            let _ = ws_events.send(ProxyEvent::WsMessageAdded(summary));
                        }
                        (ws_wake)();
                    }
                    Err(err) => {
                        let _ = ws_events.send(ProxyEvent::Error(format!(
                            "ws message batch insert failed: {err}"
                        )));
                        (ws_wake)();
                    }
                }
            }
        });

        (Some(history_tx), Some(task), Some(ws_tx), Some(ws_task))
    } else {
        (None, None, None, None)
    };

    let upstream_pool = Arc::new(UpstreamPool::new());
    let ctx = Arc::new(ProxyContext {
        ca,
        upstream_tls,
        upstream_pool: Arc::clone(&upstream_pool),
        intercept: intercept.clone(),
        rules: Arc::clone(&rules),
        plugin_internal_token: plugin_internal_token.clone(),
        enforce_plugin_internal_token: Arc::clone(&enforce_plugin_internal_token),
        plugin_hook: cfg.plugin_hook,
        browser_relay: cfg.browser_relay,
        browser_relay_mode: cfg.browser_relay_mode,
        history_tx: RwLock::new(history_tx),
        ws_msg_tx: RwLock::new(ws_msg_tx),
        history_store: history_store_for_ctx,
        events,
        wake,
    });
    ctx.emit(ProxyEvent::Started(listen_addr));

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let task_ctx = Arc::clone(&ctx);
    let accept_task = tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));

        loop {
            tokio::select! {
                biased;
                () = wait_shutdown(&mut shutdown_rx) => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _peer)) => {
                        while tasks.try_join_next().is_some() {}
                        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let conn_ctx = Arc::clone(&task_ctx);
                        let mut conn_shutdown = shutdown_rx.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            tokio::select! {
                                biased;
                                () = wait_shutdown(&mut conn_shutdown) => {}
                                res = handle_connection(stream, conn_ctx.clone()) => {
                                    if let Err(err) = res && err.is_proxy_runtime_error() {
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
        task_ctx.close_history_writer();
        task_ctx.close_ws_writer();
        if let Some(task) = writer_task {
            let _ = task.await;
        }
        if let Some(task) = ws_writer_task {
            let _ = task.await;
        }
        task_ctx.emit(ProxyEvent::Stopped);
    });

    Ok(ProxyHandle {
        listen_addr,
        intercept,
        rules,
        upstream_pool,
        plugin_internal_token,
        enforce_plugin_internal_token,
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
    let mut client = BufReader::with_capacity(IO_BUF_BYTES, stream);

    let first_head = match tokio::time::timeout(CLIENT_HEADER_TIMEOUT, read_request_head(&mut client)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(err)) => {
            let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
            return Err(err.into());
        }
        Err(_) => {
            let _ = write_simple_response(client.get_mut(), "408 Request Timeout").await;
            return Ok(());
        }
    };

    if first_head.parsed.method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = match parse_connect_authority(&first_head.parsed.target) {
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

        let peeked = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, client.fill_buf()).await {
            Ok(Ok(buf)) => buf,
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => return Ok(()),
        };
        if peeked.is_empty() {
            return Ok(());
        }

        let (rules_snap, _) = ctx.rules_snapshot();
        if ctx.browser_relay_mode == BrowserRelayMode::Always {
            if peeked[0] != 0x16 {
                let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                return Ok(());
            }
        } else if peeked[0] != 0x16 || rules_snap.matches_tls_passthrough(&host, port) {
            let mut upstream = tokio::time::timeout(
                UPSTREAM_CONNECT_TIMEOUT,
                crate::upstream::connect_raw_tcp(&host, port, &rules_snap),
            )
            .await
            .map_err(|_| ConnError::Upstream(format!("TCP connect timed out for {host}:{port}")))?
            .map_err(ConnError::Upstream)?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            return Ok(());
        }

        let server_cfg = if let Some(cached) = ctx.ca.cached_server_config_for_host(&host) {
            cached
        } else {
            let ca = Arc::clone(&ctx.ca);
            let host_for_sign = host.clone();
            tokio::task::spawn_blocking(move || ca.server_config_for_host(&host_for_sign))
                .await
                .map_err(|e| ConnError::Ca(format!("CA signing task failed: {e}")))?
                .map_err(|e| ConnError::Ca(e.to_string()))?
        };
        let tls_stream = tokio::time::timeout(
            TLS_HANDSHAKE_TIMEOUT,
            TlsAcceptor::from(server_cfg).accept(client),
        )
        .await
        .map_err(|_| ConnError::ClientTls(format!("client TLS accept timed out for {host}")))?
        .map_err(|e| ConnError::ClientTls(format!("client TLS accept failed for {host}: {e}")))?;
        let mut tls_client = BufReader::with_capacity(IO_BUF_BYTES, tls_stream);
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
            None => match tokio::time::timeout(
                CLIENT_IDLE_KEEPALIVE_TIMEOUT,
                read_request_head(client),
            )
            .await
            {
                Ok(Ok(Some(head))) => head,
                Ok(Ok(None)) => {
                    if let Some(conn) = upstream_slot.take() {
                        ctx.upstream_pool.put(conn);
                    }
                    return Ok(());
                }
                Err(_) => return Ok(()),
                Ok(Err(err)) => {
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

        let has_req_body = req_head.parsed.framing.is_chunked
            || req_head
                .parsed
                .framing
                .content_length
                .is_some_and(|len| len > 0);
        let head_flags = scan_request_head_flags(
            &req_head.raw_head,
            &ctx.plugin_internal_token,
            ctx.enforce_plugin_internal_token.load(Ordering::Acquire),
            req_head.parsed.minor_version >= 1 && has_req_body,
            ctx.browser_relay.is_some(),
        );
        let is_plugin_internal = head_flags.is_plugin_internal;
        let active_browser_relay = ctx.browser_relay.as_ref().and_then(|relay| {
            match ctx.browser_relay_mode {
                BrowserRelayMode::Always => {
                    let transport_override = head_flags.browser_relay.flatten();
                    Some((Arc::clone(relay), transport_override, true))
                }
                BrowserRelayMode::HeaderTriggered => {
                    if !is_plugin_internal
                        && let Some(transport_override) = head_flags.browser_relay
                        && relay.should_relay_on_header()
                    {
                        Some((Arc::clone(relay), transport_override, false))
                    } else {
                        None
                    }
                }
            }
        });
        let (rules_snap, rules_ver) = ctx.rules_snapshot();
        let sent_100_continue = head_flags.has_expect_100_continue;
        if sent_100_continue {
            client
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await?;
            client.get_mut().flush().await?;
        }
        let forward_head = rewrite_request_head_with_flag(
            req_head.raw_head,
            if !is_tls && is_absolute_http_target(&req_head.parsed.target) {
                Some(origin_target.as_str())
            } else {
                None
            },
            head_flags.needs_rewrite,
        );

        if let Some((relay, transport_override, via_dedicated_tunnel)) = active_browser_relay {
            let body = match read_buffered_request_body_for_relay(client, &req_head.parsed).await {
                Ok(b) => b,
                Err(RelayBodyError::TooLarge) => {
                    let _ = write_simple_response(client.get_mut(), "413 Payload Too Large").await;
                    return Ok(());
                }
                Err(RelayBodyError::Conn(err)) => {
                    if matches!(err, ConnError::Wire(_)) {
                        let _ = write_simple_response(client.get_mut(), "400 Bad Request").await;
                    }
                    return Err(err);
                }
            };
            let started = Instant::now();
            let (relay_raw_head, relay_body, hist_req) = if via_dedicated_tunnel {
                (forward_head, body, None)
            } else {
                let raw_head_copy = forward_head.clone();
                let body_copy = body.clone();
                (raw_head_copy, body_copy, Some((forward_head, body)))
            };
            let relay_req = BrowserRelayRequest {
                target: target.clone(),
                method: req_head.parsed.method.clone(),
                origin_target: origin_target.clone(),
                raw_head: relay_raw_head,
                body: relay_body,
                transport_override,
                via_dedicated_tunnel,
            };
            match relay.relay(relay_req).await {
                Ok(relay_resp) => {
                    let (resp_head, omit_body) = build_browser_relay_response_head(
                        &req_head.parsed.method,
                        &relay_resp,
                        req_head.parsed.keep_alive,
                    );
                    let body_slice: &[u8] = if omit_body { &[] } else { &relay_resp.body };
                    write_two_slices_all(client.get_mut(), &resp_head, body_slice).await?;
                    client.get_mut().flush().await?;

                    if let Some((hist_head, hist_body)) = hist_req {
                        let duration_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let (path, query) = split_path_and_query(&origin_target);
                        let mime_type = relay_resp
                            .headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                            .and_then(|(_, ct)| ct.split(';').next())
                            .map(|s| s.trim().to_ascii_lowercase())
                            .unwrap_or_default();
                        let req_raw = build_capped_raw_message(&hist_head, &hist_body);
                        let full_resp_len = resp_head.len().saturating_add(body_slice.len());
                        let resp_truncated = full_resp_len > MAX_CAPTURE_BODY_BYTES;
                        let mut resp_hist = resp_head;
                        if resp_hist.len() > MAX_CAPTURE_BODY_BYTES {
                            resp_hist.truncate(MAX_CAPTURE_BODY_BYTES);
                        } else if !body_slice.is_empty() {
                            let keep = body_slice
                                .len()
                                .min(MAX_CAPTURE_BODY_BYTES.saturating_sub(resp_hist.len()));
                            resp_hist.reserve(keep);
                            resp_hist.extend_from_slice(&body_slice[..keep]);
                        }
                        ctx.record_history(NewHistoryEntry {
                            timestamp_ms: now_unix_ms(),
                            scheme: target.scheme.clone(),
                            host: target.host.clone(),
                            port: target.port,
                            method: req_head.parsed.method.clone(),
                            path,
                            query,
                            status_code: relay_resp.status,
                            mime_type,
                            duration_ms,
                            tls: is_tls || target.scheme.eq_ignore_ascii_case("https"),
                            edited: false,
                            truncated: resp_truncated,
                            tags: vec!["browser-tunnel".to_owned()],
                            note: format!(
                                "Relayed via Browser Console ({})",
                                relay_resp.transport_label
                            ),
                            request_raw: req_raw,
                            response_raw: resp_hist,
                            response_content_encoding: None,
                        })
                        .await;
                    }

                    if !req_head.parsed.keep_alive {
                        return Ok(());
                    }
                    continue;
                }
                Err(msg) => {
                    let _ = write_browser_relay_error_response(client.get_mut(), &msg).await;
                    return Ok(());
                }
            }
        }

        let body_outcome = read_and_maybe_stream_request_body(
            client,
            &req_head.parsed,
            &forward_head,
            &target,
            &mut upstream_slot,
            &ctx,
            &rules_snap,
            rules_ver,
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

        let (
            mut upstream,
            effective_target_endpoint,
            effective_method,
            effective_target,
            effective_keep_alive,
            req_raw_history,
            req_edited,
            req_truncated,
            started,
            resp,
        ) = match client_body {
            ClientBody::OversizedStreamed {
                captured_prefix,
                mut upstream,
                started,
            } => {
                let req_raw = build_capped_raw_message(&forward_head, &captured_prefix);
                let need_req_body_arc = !is_plugin_internal
                    && (ctx.intercept.is_enabled()
                        || ctx
                            .plugin_hook
                            .as_ref()
                            .is_some_and(|h| h.has_response_hooks()));
                let req_prefix_arc: Option<Arc<[u8]>> =
                    need_req_body_arc.then(|| Arc::from(captured_prefix));
                let resp = match forward_and_capture_response(
                    &mut upstream.reader,
                    client.get_mut(),
                    &req_head.parsed.method,
                    sent_100_continue,
                    if is_plugin_internal {
                        None
                    } else {
                        Some(ResponseHookCtx {
                            hook: ctx.plugin_hook.as_ref(),
                            rules: &rules_snap,
                            intercept: &ctx.intercept,
                            force_intercept_response: false,
                            target: &target,
                            method: &req_head.parsed.method,
                            eff_target: &origin_target,
                            req_head: &forward_head,
                            req_content_type: req_head.parsed.framing.content_type.as_deref(),
                            req_body: req_prefix_arc.as_ref(),
                        })
                    },
                )
                .await
                {
                    Ok(resp) => resp,
                    Err(failure) => {
                        let (err, head_sent) = match failure {
                            ResponseFailure::BeforeAnyBytes(err) => (err, false),
                            ResponseFailure::AfterUpstreamBytes {
                                err,
                                client_head_sent,
                            } => (err, client_head_sent),
                        };
                        if !head_sent {
                            let _ =
                                write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                        }
                        return Err(err);
                    }
                };
                if resp.dropped {
                    let _ = client.get_mut().shutdown().await;
                    return Ok(());
                }
                let edited = resp.edited;
                (
                    upstream,
                    target.clone(),
                    req_head.parsed.method.clone(),
                    origin_target.clone(),
                    req_head.parsed.keep_alive,
                    req_raw,
                    edited,
                    true,
                    started,
                    resp,
                )
            }
            ClientBody::Buffered {
                body,
                was_chunked,
                raw_trailers,
            } => {
                let decision = if !is_plugin_internal
                    && ctx.intercept.is_enabled()
                    && rules_snap
                        .intercept
                        .should_intercept_request(&target.host, &origin_target)
                {
                    let head_text = String::from_utf8_lossy(&forward_head).into_owned();
                    let original_wire =
                        build_request_wire(&forward_head, &body, was_chunked, &raw_trailers);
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

                let (
                    mut final_head,
                    mut final_body,
                    mut final_chunked,
                    mut final_trailers,
                    mut method,
                    mut eff_target,
                    mut keep_alive,
                    mut edited,
                    minor_version,
                    effective_upstream_target,
                    force_intercept_response,
                    mut req_content_type,
                ) = match decision {
                    Some(InterceptDecision::Drop) => {
                        let _ = client.get_mut().shutdown().await;
                        return Ok(());
                    }
                    Some(InterceptDecision::ForwardOriginalAndInterceptResponse) => (
                        forward_head,
                        body,
                        was_chunked,
                        raw_trailers,
                        req_head.parsed.method,
                        origin_target,
                        req_head.parsed.keep_alive,
                        false,
                        req_head.parsed.minor_version,
                        target.clone(),
                        true,
                        req_head.parsed.framing.content_type,
                    ),
                    Some(InterceptDecision::ForwardModified {
                        head_text,
                        body: mod_body,
                        auto_content_length,
                        target_override,
                        intercept_response,
                    }) => {
                        let body_bytes = match mod_body {
                            RequestBody::Utf8(s) => s.into_bytes(),
                            RequestBody::RawBytes(b) => b,
                        };
                        let final_head_str = if auto_content_length {
                            apply_auto_content_length(&head_text, &body_bytes, true)
                        } else {
                            normalize_head_crlf(&head_text)
                        };
                        let final_head = final_head_str.into_bytes();
                        let parsed_final = parse_request_head(&final_head);
                        let wire_is_chunked =
                            !auto_content_length
                                && parsed_final.as_ref().is_ok_and(|h| h.framing.is_chunked);
                        let trailers = if wire_is_chunked && was_chunked && body_bytes == body {
                            raw_trailers
                        } else {
                            Vec::new()
                        };
                        let (method, eff_target, keep_alive, minor_ver, ct) = parsed_final
                            .map(|h| {
                                (
                                    h.method,
                                    h.target,
                                    h.keep_alive,
                                    h.minor_version,
                                    h.framing.content_type,
                                )
                            })
                            .unwrap_or_else(|_| {
                                (
                                    req_head.parsed.method.clone(),
                                    origin_target.clone(),
                                    false,
                                    req_head.parsed.minor_version,
                                    None,
                                )
                            });
                        let eff_upstream = target_override.unwrap_or_else(|| target.clone());
                        (
                            final_head,
                            body_bytes,
                            wire_is_chunked,
                            trailers,
                            method,
                            eff_target,
                            keep_alive,
                            true,
                            minor_ver,
                            eff_upstream,
                            intercept_response,
                            ct,
                        )
                    }
                    Some(InterceptDecision::ForwardOriginal) | None => (
                        forward_head,
                        body,
                        was_chunked,
                        raw_trailers,
                        req_head.parsed.method,
                        origin_target,
                        req_head.parsed.keep_alive,
                        false,
                        req_head.parsed.minor_version,
                        target.clone(),
                        false,
                        req_head.parsed.framing.content_type,
                    ),
                };

                // Re-read rules after Intercept pause so live changes (e.g. Match & Replace /
                // Upstream Proxy / Don't Intercept) take effect immediately.
                let (post_rules, post_rules_ver) = ctx.rules_snapshot();

                // Strip `Sec-WebSocket-Extensions` (e.g. `permessage-deflate`) on WebSocket
                // upgrades when configured so intercepted/captured frames are clean plaintext.
                if post_rules.intercept.strip_ws_permessage_deflate
                    && is_websocket_upgrade_head(&final_head)
                {
                    final_head = strip_ws_extensions_header(&final_head);
                }

                // Burp Match & Replace on request (after Intercept, before plugin hooks).
                if !is_plugin_internal
                    && let Some((mr_head, mr_body)) =
                        post_rules.apply_request_match_replace(&final_head, &final_body)
                {
                    final_head = mr_head;
                    final_body = mr_body;
                    final_trailers.clear();
                    if let Ok(parsed_mr) = parse_request_head(&final_head) {
                        method = parsed_mr.method;
                        eff_target = parsed_mr.target;
                        keep_alive = parsed_mr.keep_alive;
                        final_chunked = parsed_mr.framing.is_chunked;
                        req_content_type = parsed_mr.framing.content_type;
                    }
                    edited = true;
                }

                let mut final_body = BodyBuf::Owned(final_body);

                // L0+L1 fast-path plugin `onRequest` hook (runs after Intercept, before upstream send).
                if !is_plugin_internal
                    && let Some(hook) = ctx.plugin_hook.as_ref()
                    && hook.has_request_hooks()
                {
                    let (req_path, req_query) = split_path_and_query(&eff_target);
                    let meta = ProxyRequestMeta {
                        scheme: effective_upstream_target.scheme.clone(),
                        host: effective_upstream_target.host.clone(),
                        port: effective_upstream_target.port,
                        method: method.clone(),
                        path: req_path,
                        query: req_query,
                        content_type: req_content_type.clone(),
                        body_len: final_body.len(),
                    };
                    if hook.matches_request(&meta) {
                        let hook_clone = Arc::clone(hook);
                        let headers = extract_raw_headers(&final_head);
                        let body_arc = final_body.share_arc();
                        let hook_input = ProxyRequestHookInput {
                            meta,
                            headers,
                            body: body_arc,
                        };
                        let hook_res =
                            tokio::task::spawn_blocking(move || hook_clone.on_request(hook_input))
                                .await;
                        match hook_res {
                            Ok(ProxyRequestDecision::Drop) => {
                                let _ = client.get_mut().shutdown().await;
                                return Ok(());
                            }
                            Ok(ProxyRequestDecision::Modify(m)) => {
                                final_head = rebuild_request_head(
                                    &m.method,
                                    &m.path,
                                    &m.query,
                                    minor_version,
                                    &m.headers,
                                    m.body.len(),
                                    m.auto_content_length,
                                );
                                final_body = BodyBuf::Owned(m.body);
                                final_trailers.clear();
                                method = m.method;
                                eff_target = if m.query.is_empty() {
                                    m.path
                                } else {
                                    format!("{}?{}", m.path, m.query)
                                };
                                let parsed_mod = parse_request_head(&final_head);
                                final_chunked = !m.auto_content_length
                                    && parsed_mod.as_ref().is_ok_and(|h| h.framing.is_chunked);
                                if let Ok(h) = parsed_mod {
                                    keep_alive = h.keep_alive;
                                    req_content_type = h.framing.content_type;
                                }
                                edited = true;
                            }
                            Ok(ProxyRequestDecision::Pass) | Err(_) => {}
                        }
                    }
                }

                let (wire_to_send, separate_history_raw) = if final_chunked {
                    let wire = build_request_wire(
                        &final_head,
                        final_body.as_slice(),
                        true,
                        &final_trailers,
                    );
                    let history = build_capped_raw_message(&final_head, final_body.as_slice());
                    (wire, Some(history))
                } else {
                    let mut wire = Vec::with_capacity(final_head.len() + 4 + final_body.len());
                    wire.extend_from_slice(&final_head);
                    wire.extend_from_slice(b"\r\n\r\n");
                    wire.extend_from_slice(final_body.as_slice());
                    (wire, None)
                };

                let need_req_body_arc = !is_plugin_internal
                    && (force_intercept_response
                        || ctx.intercept.is_enabled()
                        || ctx
                            .plugin_hook
                            .as_ref()
                            .is_some_and(|h| h.has_response_hooks()));
                let req_body_arc = need_req_body_arc.then(|| final_body.share_arc());

                let (mut upstream, mut reused) = match take_or_connect_upstream(
                    &mut upstream_slot,
                    &ctx.upstream_pool,
                    &effective_upstream_target,
                    &ctx.upstream_tls,
                    &post_rules,
                    post_rules_ver,
                )
                .await
                {
                    Ok(conn) => conn,
                    Err(err) => {
                        let _ = write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                        return Err(err);
                    }
                };

                let idempotent_retry = is_idempotent_retry_method(&method);
                let mut started = Instant::now();
                let resp = loop {
                    let write_res =
                        write_all_and_flush(upstream.reader.get_mut(), &wire_to_send).await;
                    let (err, head_sent, can_retry) = match write_res {
                        Ok(()) => match forward_and_capture_response(
                            &mut upstream.reader,
                            client.get_mut(),
                            &method,
                            sent_100_continue,
                            if is_plugin_internal {
                                None
                            } else {
                                Some(ResponseHookCtx {
                                    hook: ctx.plugin_hook.as_ref(),
                                    rules: &post_rules,
                                    intercept: &ctx.intercept,
                                    force_intercept_response,
                                    target: &effective_upstream_target,
                                    method: &method,
                                    eff_target: &eff_target,
                                    req_head: &final_head,
                                    req_content_type: req_content_type.as_deref(),
                                    req_body: req_body_arc.as_ref(),
                                })
                            },
                        )
                        .await
                        {
                            Ok(resp) => break resp,
                            Err(ResponseFailure::BeforeAnyBytes(err)) => {
                                let retry =
                                    reused && idempotent_retry && is_retryable_conn_error(&err);
                                (err, false, retry)
                            }
                            Err(ResponseFailure::AfterUpstreamBytes {
                                err,
                                client_head_sent,
                            }) => (err, client_head_sent, false),
                        },
                        Err((io_err, wrote_any)) => {
                            let retry = reused
                                && is_retryable_io_error(&io_err)
                                && (!wrote_any || idempotent_retry);
                            (ConnError::Io(io_err), false, retry)
                        }
                    };

                    if can_retry {
                        drop(upstream);
                        reused = false;
                        upstream = match connect_upstream(
                            &effective_upstream_target,
                            &ctx.upstream_tls,
                            &post_rules,
                            post_rules_ver,
                        )
                        .await
                        {
                            Ok(conn) => conn,
                            Err(connect_err) => {
                                let _ = write_simple_response(client.get_mut(), "502 Bad Gateway")
                                    .await;
                                return Err(connect_err);
                            }
                        };
                        started = Instant::now();
                        continue;
                    }

                    if !head_sent {
                        let _ = write_simple_response(client.get_mut(), "502 Bad Gateway").await;
                    }
                    return Err(err);
                };
                if resp.dropped {
                    let _ = client.get_mut().shutdown().await;
                    return Ok(());
                }
                let mut req_raw_history = separate_history_raw.unwrap_or(wire_to_send);
                let req_truncated = if req_raw_history.len() > MAX_CAPTURE_BODY_BYTES {
                    req_raw_history.truncate(MAX_CAPTURE_BODY_BYTES);
                    true
                } else {
                    false
                };
                (
                    upstream,
                    effective_upstream_target,
                    method,
                    eff_target,
                    keep_alive,
                    req_raw_history,
                    edited || resp.edited,
                    req_truncated,
                    started,
                    resp,
                )
            }
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let (path, query) = split_path_and_query(&effective_target);
        let mime_type = resp
            .parsed
            .framing
            .content_type
            .as_deref()
            .and_then(|ct| ct.split(';').next())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        let ws_upgrade_req_head = if resp.parsed.is_upgrade_101 {
            floatsuite_core::http_wire::split_head_and_body(&req_raw_history)
                .map(|(h, _)| h.to_vec())
                .unwrap_or_else(|| req_raw_history.clone())
        } else {
            Vec::new()
        };
        let ws_upgrade_resp_head = if resp.parsed.is_upgrade_101 {
            floatsuite_core::http_wire::split_head_and_body(&resp.raw_message)
                .map(|(h, _)| h.to_vec())
                .unwrap_or_else(|| resp.raw_message.clone())
        } else {
            Vec::new()
        };
        let ws_is_websocket = resp.parsed.is_upgrade_101
            && (is_websocket_upgrade_head(&ws_upgrade_resp_head)
                || is_websocket_upgrade_head(&ws_upgrade_req_head));
        let ws_path_copy = path.clone();
        let ws_query_copy = query.clone();
        let ws_tls = is_tls || effective_target_endpoint.scheme.eq_ignore_ascii_case("https");

        let entry = NewHistoryEntry {
            timestamp_ms: now_unix_ms(),
            scheme: effective_target_endpoint.scheme.clone(),
            host: effective_target_endpoint.host.clone(),
            port: effective_target_endpoint.port,
            method: effective_method,
            path,
            query,
            status_code: resp.parsed.status_code,
            mime_type,
            duration_ms,
            tls: ws_tls,
            edited: req_edited,
            truncated: req_truncated || resp.truncated,
            tags: resp.plugin_tags,
            note: resp.plugin_note,
            request_raw: req_raw_history,
            response_raw: resp.raw_message,
            response_content_encoding: resp.parsed.framing.content_encoding,
        };

        ctx.record_history(entry).await;

        if resp.parsed.is_upgrade_101 {
            if ws_is_websocket {
                let ws_scheme = if ws_tls {
                    "wss".to_owned()
                } else {
                    "ws".to_owned()
                };
                let conn_id = ctx
                    .record_ws_connection(NewWsConnection {
                        history_id: None,
                        timestamp_ms: now_unix_ms(),
                        scheme: ws_scheme,
                        host: effective_target_endpoint.host.clone(),
                        port: effective_target_endpoint.port,
                        path: ws_path_copy.clone(),
                        query: ws_query_copy.clone(),
                        tls: ws_tls,
                        request_head: ws_upgrade_req_head,
                        response_head: ws_upgrade_resp_head,
                    })
                    .await;
                relay_websocket_session(
                    client,
                    upstream.reader,
                    conn_id,
                    effective_target_endpoint,
                    ws_path_copy,
                    ws_query_copy,
                    Arc::clone(&ctx),
                )
                .await;
                ctx.mark_ws_connection_closed(conn_id).await;
            } else {
                let _ = tokio::io::copy_bidirectional(client, &mut upstream.reader).await;
            }
            return Ok(());
        }

        if !resp.parsed.keep_alive {
            return Ok(());
        }

        if !effective_keep_alive {
            ctx.upstream_pool.put(upstream);
            return Ok(());
        }

        upstream_slot = Some(upstream);
    }
}

fn is_idempotent_retry_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        || method.eq_ignore_ascii_case("HEAD")
        || method.eq_ignore_ascii_case("OPTIONS")
        || method.eq_ignore_ascii_case("TRACE")
}

fn is_retryable_io_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

fn is_retryable_conn_error(err: &ConnError) -> bool {
    match err {
        ConnError::Io(e) => is_retryable_io_error(e),
        ConnError::Wire(WireError::UnexpectedEof) => true,
        ConnError::Wire(WireError::Io(e)) => is_retryable_io_error(e),
        _ => false,
    }
}

async fn write_all_and_flush<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut buf: &[u8],
) -> Result<(), (io::Error, bool)> {
    let mut wrote_any = false;
    while !buf.is_empty() {
        match writer.write(buf).await {
            Ok(0) => {
                return Err((
                    io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write whole request to upstream",
                    ),
                    wrote_any,
                ));
            }
            Ok(n) => {
                wrote_any = true;
                buf = &buf[n..];
            }
            Err(e) => return Err((e, wrote_any)),
        }
    }
    writer.flush().await.map_err(|e| (e, wrote_any))
}

fn has_response_header_mr(rules: &ProxyRuntimeRules) -> bool {
    rules
        .match_replace
        .iter()
        .any(|r| r.enabled && r.scope == MatchReplaceScope::ResponseHeader)
}

fn has_response_body_mr(rules: &ProxyRuntimeRules) -> bool {
    rules
        .match_replace
        .iter()
        .any(|r| r.enabled && r.scope == MatchReplaceScope::ResponseBody)
}

fn run_response_mr(
    rules: &ProxyRuntimeRules,
    raw_head: &[u8],
    body: &[u8],
    content_encoding: Option<&str>,
    has_body_mr: bool,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let decompressed_mr: Option<(Vec<u8>, Vec<u8>)> = if has_body_mr
        && let Some(enc) = content_encoding
        && let Some(dec_bytes) = decompress_body_prefix(body, Some(enc), MAX_CAPTURE_BODY_BYTES)
        && dec_bytes.len() < MAX_CAPTURE_BODY_BYTES
    {
        Some((
            strip_content_encoding_header(&String::from_utf8_lossy(raw_head)).into_bytes(),
            dec_bytes,
        ))
    } else {
        None
    };
    let decompressed_for_mr = decompressed_mr.is_some();
    let (mr_head_in, mr_body_in): (&[u8], &[u8]) = match decompressed_mr.as_ref() {
        Some((h, b)) => (h.as_slice(), b.as_slice()),
        None => (raw_head, body),
    };
    let (new_h, new_b) = rules.apply_response_match_replace(mr_head_in, mr_body_in)?;
    let final_head = if decompressed_for_mr {
        apply_auto_content_length(&String::from_utf8_lossy(&new_h), &new_b, true).into_bytes()
    } else {
        new_h
    };
    Some((final_head, new_b))
}

async fn forward_and_capture_response<R, W>(
    upstream: &mut BufReader<R>,
    client: &mut W,
    request_method: &str,
    suppress_100_continue: bool,
    hook_ctx: Option<ResponseHookCtx<'_>>,
) -> Result<StreamedResponse, ResponseFailure>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut raw_head, parsed) =
        read_final_response_head(upstream, client, request_method, suppress_100_continue).await?;
    let mut header_edited = false;
    let mut streamed_result_parsed: Option<ParsedResponseHead> = None;

    // Fast-path check: buffer response only when plugin `onResponse`, response-body Match &
    // Replace, framing-changing response-header Match & Replace, or Response Interception applies.
    // Server-Sent Events (`text/event-stream`) are exempt from full-body buffering so live
    // streams flow immediately without stalling until EOF or hitting the 10 MiB capture cap.
    let is_sse = is_sse_content_type(parsed.framing.content_type.as_deref());
    if let Some(hc) = hook_ctx {
        let within_cap = !parsed.is_upgrade_101
            && !is_sse
            && !parsed
                .framing
                .content_length
                .is_some_and(|len| len > MAX_CAPTURE_BODY_BYTES);
        if within_cap {
            let active_hook = hc.hook.and_then(|hook| {
                if !hook.has_response_hooks() || parsed.no_body {
                    return None;
                }
                let (path, query) = split_path_and_query(hc.eff_target);
                let meta = ProxyResponseMeta {
                    scheme: hc.target.scheme.clone(),
                    host: hc.target.host.clone(),
                    port: hc.target.port,
                    method: hc.method.to_string(),
                    path,
                    query,
                    status: parsed.status_code,
                    content_type: parsed.framing.content_type.clone(),
                    content_length: parsed.framing.content_length,
                };
                hook.matches_response(&meta).then_some(hook)
            });
            let need_header_mr = has_response_header_mr(hc.rules);
            let need_body_mr = has_response_body_mr(hc.rules);
            let need_intercept = hc.force_intercept_response
                || (hc.intercept.is_enabled()
                    && hc
                        .rules
                        .intercept
                        .should_intercept_response(&hc.target.host, hc.eff_target));
            let mut must_buffer = active_hook.is_some() || need_body_mr || need_intercept;
            if !must_buffer
                && need_header_mr
                && let Some((new_head, _)) = hc.rules.apply_response_match_replace(&raw_head, &[])
            {
                if let Ok(mut reparsed) = parse_response_head(&new_head, request_method) {
                    if reparsed.framing.is_chunked != parsed.framing.is_chunked
                        || reparsed.no_body != parsed.no_body
                    {
                        must_buffer = true;
                    } else {
                        reparsed.keep_alive = parsed.keep_alive && reparsed.keep_alive;
                        reparsed.is_upgrade_101 = parsed.is_upgrade_101;
                        raw_head = new_head;
                        streamed_result_parsed = Some(reparsed);
                        header_edited = true;
                    }
                } else {
                    raw_head = new_head;
                    header_edited = true;
                }
            }
            if must_buffer {
                return buffer_hook_and_forward_response(
                    upstream,
                    client,
                    raw_head,
                    parsed,
                    active_hook,
                    need_header_mr || need_body_mr,
                    need_intercept,
                    hc,
                )
                .await;
            }
        }
    }

    let mut raw_message = raw_head;
    raw_message.extend_from_slice(b"\r\n\r\n");

    if parsed.is_upgrade_101 || parsed.no_body {
        client.write_all(&raw_message).await.map_err(|e| {
            ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(e),
                client_head_sent: true,
            }
        })?;
        client.flush().await.map_err(|e| {
            ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(e),
                client_head_sent: true,
            }
        })?;
        return Ok(StreamedResponse {
            parsed: streamed_result_parsed.unwrap_or(parsed),
            raw_message,
            truncated: false,
            edited: header_edited,
            dropped: false,
            plugin_tags: Vec::new(),
            plugin_note: String::new(),
        });
    }

    let mut truncated = false;

    if parsed.framing.is_chunked {
        client.write_all(&raw_message).await.map_err(|e| {
            ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(e),
                client_head_sent: true,
            }
        })?;
        if is_sse {
            client.flush().await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
        }
        stream_chunked_body(upstream, client, &mut raw_message, &mut truncated, is_sse)
            .await
            .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                err,
                client_head_sent: true,
            })?;
    } else if !parsed.framing.has_transfer_encoding
        && let Some(len) = parsed.framing.content_length
    {
        raw_message.reserve(len.min(INITIAL_BODY_CAP_BYTES));
        let mut remaining = len;
        let buffered_take = upstream.buffer().len().min(remaining);
        let capture_room = MAX_CAPTURE_BODY_BYTES.saturating_sub(raw_message.len());
        if buffered_take > 0 && buffered_take <= capture_room {
            // Coalesce head + CRLFCRLF + already-buffered body bytes into a single write.
            raw_message.extend_from_slice(&upstream.buffer()[..buffered_take]);
            upstream.consume(buffered_take);
            remaining -= buffered_take;
        }
        client.write_all(&raw_message).await.map_err(|e| {
            ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(e),
                client_head_sent: true,
            }
        })?;
        if remaining > 0 {
            if is_sse {
                client.flush().await.map_err(|e| {
                    ResponseFailure::AfterUpstreamBytes {
                        err: ConnError::Io(e),
                        client_head_sent: true,
                    }
                })?;
            }
            stream_exact_bytes(
                upstream,
                client,
                remaining,
                &mut raw_message,
                &mut truncated,
                is_sse,
            )
            .await
            .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                err,
                client_head_sent: true,
            })?;
        }
    } else {
        // RFC 9112 §6.3: non-chunked final Transfer-Encoding or absent CL/TE is close-delimited.
        let buffered_take = upstream.buffer().len();
        let capture_room = MAX_CAPTURE_BODY_BYTES.saturating_sub(raw_message.len());
        if buffered_take > 0 && buffered_take <= capture_room {
            raw_message.extend_from_slice(&upstream.buffer()[..buffered_take]);
            upstream.consume(buffered_take);
        }
        client.write_all(&raw_message).await.map_err(|e| {
            ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(e),
                client_head_sent: true,
            }
        })?;
        if is_sse {
            client.flush().await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
        }
        stream_until_eof(upstream, client, &mut raw_message, &mut truncated, is_sse)
            .await
            .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                err,
                client_head_sent: true,
            })?;
    }

    client
        .flush()
        .await
        .map_err(|e| ResponseFailure::AfterUpstreamBytes {
            err: ConnError::Io(e),
            client_head_sent: true,
        })?;

    Ok(StreamedResponse {
        parsed: streamed_result_parsed.unwrap_or(parsed),
        raw_message,
        truncated,
        edited: header_edited,
        dropped: false,
        plugin_tags: Vec::new(),
        plugin_note: String::new(),
    })
}

/// Buffers a response up to `MAX_CAPTURE_BODY_BYTES`, applies Burp Match & Replace, plugin
/// `on_response` hooks, and interactive Response Interception (`Do intercept -> Response`), then
/// writes the final response to `client`.
#[allow(clippy::too_many_arguments)]
async fn buffer_hook_and_forward_response<R, W>(
    upstream: &mut BufReader<R>,
    client: &mut W,
    mut raw_head: Vec<u8>,
    mut parsed: ParsedResponseHead,
    hook: Option<&Arc<dyn ProxyPluginHook>>,
    need_mr: bool,
    need_intercept: bool,
    hc: ResponseHookCtx<'_>,
) -> Result<StreamedResponse, ResponseFailure>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut body = Vec::new();
    let mut raw_trailers = Vec::new();
    let mut exceeded = false;

    if parsed.no_body {
        // 204 / 304 / HEAD responses have no body, still eligible for header Match & Replace and Intercept.
    } else if parsed.framing.is_chunked {
        loop {
            let size_line =
                read_line_crlf_capped(upstream, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                    .await
                    .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                        err: err.into(),
                        client_head_sent: false,
                    })?;
            let chunk_size = parse_chunk_size(&size_line).map_err(|err| {
                ResponseFailure::AfterUpstreamBytes {
                    err: err.into(),
                    client_head_sent: false,
                }
            })?;
            if chunk_size == 0 {
                read_trailers_buffered(upstream, &mut raw_trailers)
                    .await
                    .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                        err: err.into(),
                        client_head_sent: false,
                    })?;
                break;
            }
            if body
                .len()
                .checked_add(chunk_size)
                .is_none_or(|t| t > MAX_CAPTURE_BODY_BYTES)
            {
                // Flush head + already-read chunks + current chunk header and stream remaining.
                let mut lead = Vec::with_capacity(raw_head.len() + 32);
                lead.extend_from_slice(&raw_head);
                lead.extend_from_slice(b"\r\n\r\n");
                if !body.is_empty() {
                    let _ = io::Write::write_fmt(&mut lead, format_args!("{:x}\r\n", body.len()));
                    lead.extend_from_slice(&body);
                    lead.extend_from_slice(b"\r\n");
                }
                lead.extend_from_slice(&size_line);
                lead.extend_from_slice(b"\r\n");
                client.write_all(&lead).await.map_err(|e| {
                    ResponseFailure::AfterUpstreamBytes {
                        err: ConnError::Io(e),
                        client_head_sent: true,
                    }
                })?;

                let mut captured = build_capped_raw_message(&raw_head, &body);
                let mut truncated = true;
                stream_exact_bytes(
                    upstream,
                    client,
                    chunk_size,
                    &mut captured,
                    &mut truncated,
                    false,
                )
                .await
                .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                    err,
                    client_head_sent: true,
                })?;
                consume_chunk_terminator(upstream).await.map_err(|err| {
                    ResponseFailure::AfterUpstreamBytes {
                        err: err.into(),
                        client_head_sent: true,
                    }
                })?;
                client.write_all(b"\r\n").await.map_err(|e| {
                    ResponseFailure::AfterUpstreamBytes {
                        err: ConnError::Io(e),
                        client_head_sent: true,
                    }
                })?;
                stream_chunked_body(upstream, client, &mut captured, &mut truncated, false)
                    .await
                    .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                        err,
                        client_head_sent: true,
                    })?;
                client.flush().await.map_err(|e| {
                    ResponseFailure::AfterUpstreamBytes {
                        err: ConnError::Io(e),
                        client_head_sent: true,
                    }
                })?;
                return Ok(StreamedResponse {
                    parsed,
                    raw_message: captured,
                    truncated: true,
                    edited: false,
                    dropped: false,
                    plugin_tags: Vec::new(),
                    plugin_note: String::new(),
                });
            }
            read_exact_into(upstream, chunk_size, &mut body)
                .await
                .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                    err: err.into(),
                    client_head_sent: false,
                })?;
            consume_chunk_terminator(upstream).await.map_err(|err| {
                ResponseFailure::AfterUpstreamBytes {
                    err: err.into(),
                    client_head_sent: false,
                }
            })?;
        }
    } else if !parsed.framing.has_transfer_encoding
        && let Some(len) = parsed.framing.content_length
    {
        body.reserve(len.min(INITIAL_BODY_CAP_BYTES));
        read_exact_into(upstream, len, &mut body)
            .await
            .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                err: err.into(),
                client_head_sent: false,
            })?;
    } else {
        loop {
            let chunk = upstream.fill_buf().await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: false,
                }
            })?;
            if chunk.is_empty() {
                break;
            }
            if body.len().saturating_add(chunk.len()) > MAX_CAPTURE_BODY_BYTES {
                exceeded = true;
                break;
            }
            let take = chunk.len();
            body.extend_from_slice(chunk);
            upstream.consume(take);
        }
        if exceeded {
            let mut lead = Vec::with_capacity(raw_head.len() + 4 + body.len());
            lead.extend_from_slice(&raw_head);
            lead.extend_from_slice(b"\r\n\r\n");
            lead.extend_from_slice(&body);
            client.write_all(&lead).await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
            let mut captured = build_capped_raw_message(&raw_head, &body);
            let mut truncated = true;
            stream_until_eof(upstream, client, &mut captured, &mut truncated, false)
                .await
                .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                    err,
                    client_head_sent: true,
                })?;
            client.flush().await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
            return Ok(StreamedResponse {
                parsed,
                raw_message: captured,
                truncated: true,
                edited: false,
                dropped: false,
                plugin_tags: Vec::new(),
                plugin_note: String::new(),
            });
        }
    }

    let orig_keep_alive = parsed.keep_alive;
    let orig_is_upgrade_101 = parsed.is_upgrade_101;
    let mut wire_modified = false;
    let mut wire_is_chunked = parsed.framing.is_chunked;
    let mut plugin_tags = Vec::new();
    let mut plugin_note = String::new();

    // 1) Burp Match & Replace on response headers/body (offloading >= 16 KiB decompression + M&R
    // to the blocking pool so CPU-bound gzip/br/deflate never stalls Tokio reactor workers).
    if need_mr {
        let has_body_mr = has_response_body_mr(hc.rules);
        let mr_result = if has_body_mr && body.len() >= RESPONSE_MR_OFFLOAD_THRESHOLD {
            let rules_c = Arc::clone(hc.rules);
            let enc_c = parsed.framing.content_encoding.clone();
            let head_in = std::mem::take(&mut raw_head);
            let body_in = std::mem::take(&mut body);
            match tokio::task::spawn_blocking(move || {
                let res = run_response_mr(&rules_c, &head_in, &body_in, enc_c.as_deref(), true);
                (head_in, body_in, res)
            })
            .await
            {
                Ok((orig_head, orig_body, Some((new_h, new_b)))) => {
                    drop((orig_head, orig_body));
                    Some((new_h, new_b))
                }
                Ok((orig_head, orig_body, None)) => {
                    raw_head = orig_head;
                    body = orig_body;
                    None
                }
                Err(_) => None,
            }
        } else {
            run_response_mr(
                hc.rules,
                &raw_head,
                &body,
                parsed.framing.content_encoding.as_deref(),
                has_body_mr,
            )
        };
        if let Some((new_h, new_b)) = mr_result {
            raw_head = new_h;
            body = new_b;
            raw_trailers.clear();
            wire_modified = true;
            wire_is_chunked = false;
            if let Ok(mut reparsed) = parse_response_head(&raw_head, hc.method) {
                wire_is_chunked = reparsed.framing.is_chunked;
                reparsed.keep_alive = orig_keep_alive && reparsed.keep_alive;
                reparsed.is_upgrade_101 = orig_is_upgrade_101;
                parsed = reparsed;
            }
            if parsed.no_body {
                body.clear();
                wire_is_chunked = false;
            }
        }
    }

    let mut resp_body = BodyBuf::Owned(body);

    // 2) Plugin `onResponse` hook.
    if let Some(hook) = hook {
        let (req_path, req_query) = split_path_and_query(hc.eff_target);
        let req_headers = extract_raw_headers(hc.req_head);
        let resp_headers = extract_raw_headers(&raw_head);
        let req_ct = hc.req_content_type.map(str::to_owned);
        let req_body = hc
            .req_body
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::from(&[][..]));
        let hook_input = ProxyResponseHookInput {
            req_meta: ProxyRequestMeta {
                scheme: hc.target.scheme.clone(),
                host: hc.target.host.clone(),
                port: hc.target.port,
                method: hc.method.to_string(),
                path: req_path,
                query: req_query,
                content_type: req_ct,
                body_len: req_body.len(),
            },
            req_headers,
            req_body,
            status: parsed.status_code,
            reason: parsed.reason.clone(),
            resp_headers,
            resp_body: resp_body.share_arc(),
            content_encoding: parsed.framing.content_encoding.clone(),
        };
        let hook_clone = Arc::clone(hook);
        let decision = tokio::task::spawn_blocking(move || hook_clone.on_response(hook_input))
            .await
            .unwrap_or_default();
        let modifies_wire = decision.modifies_wire();
        plugin_tags = decision.tags;
        plugin_note = decision.note.unwrap_or_default();

        if modifies_wire {
            let new_status = decision.status.unwrap_or(parsed.status_code);
            let new_reason = decision
                .reason
                .unwrap_or_else(|| parsed.reason.clone());
            let final_headers = decision
                .headers
                .unwrap_or_else(|| extract_raw_headers(&raw_head));
            let body_modified = decision.body.is_some();
            if let Some(new_body) = decision.body {
                resp_body = BodyBuf::Owned(new_body);
            }
            let new_head = rebuild_response_head(
                parsed.minor_version,
                new_status,
                &new_reason,
                &final_headers,
                resp_body.len(),
                body_modified,
                decision.auto_content_length,
                hc.method,
            );
            wire_is_chunked = if let Ok(mut reparsed) = parse_response_head(&new_head, hc.method) {
                let chunked = !reparsed.no_body
                    && !decision.auto_content_length
                    && !body_modified
                    && reparsed.framing.is_chunked;
                reparsed.keep_alive = orig_keep_alive && reparsed.keep_alive;
                reparsed.is_upgrade_101 = orig_is_upgrade_101;
                parsed = reparsed;
                chunked
            } else {
                false
            };
            raw_head = new_head;
            if parsed.no_body {
                resp_body.clear();
            }
            raw_trailers.clear();
            wire_modified = true;
        }
    }

    // 3) Interactive Response Interception (`Do intercept -> Response` or global Intercept Responses).
    if need_intercept {
        let head_text = String::from_utf8_lossy(&raw_head).into_owned();
        let original_wire = if parsed.no_body {
            let mut w = Vec::with_capacity(raw_head.len() + 4);
            w.extend_from_slice(&raw_head);
            w.extend_from_slice(b"\r\n\r\n");
            w
        } else if wire_is_chunked {
            build_request_wire(&raw_head, resp_body.as_slice(), true, &raw_trailers)
        } else {
            let mut w = Vec::with_capacity(raw_head.len() + 4 + resp_body.len());
            w.extend_from_slice(&raw_head);
            w.extend_from_slice(b"\r\n\r\n");
            w.extend_from_slice(resp_body.as_slice());
            w
        };
        let mut body_decompressed = false;
        let editable_body = if let Some(enc) = parsed.framing.content_encoding.as_deref()
            && let Some(dec_bytes) =
                decompress_body_prefix(resp_body.as_slice(), Some(enc), MAX_CAPTURE_BODY_BYTES)
            && dec_bytes.len() < MAX_CAPTURE_BODY_BYTES
            && let Ok(text) = String::from_utf8(dec_bytes)
        {
            body_decompressed = true;
            RequestBody::Utf8(text)
        } else {
            match String::from_utf8(resp_body.as_slice().to_vec()) {
                Ok(text) => RequestBody::Utf8(text),
                Err(e) => RequestBody::RawBytes(e.into_bytes()),
            }
        };
        let request_summary = format!("{} {}", hc.method, hc.eff_target);
        let associated_request = Some(format_associated_request_preview(
            hc.req_head,
            hc.req_body.map(AsRef::as_ref).unwrap_or(&[]),
        ));
        if let Some(pending) = hc.intercept.enqueue_response(
            hc.target.clone(),
            request_summary,
            associated_request,
            parsed.status_code,
            head_text,
            editable_body,
            original_wire,
            wire_is_chunked,
            body_decompressed,
            hc.force_intercept_response,
        ) {
            match pending.wait().await {
                InterceptDecision::Drop => {
                    return Ok(StreamedResponse {
                        parsed,
                        raw_message: build_capped_raw_message(&raw_head, resp_body.as_slice()),
                        truncated: false,
                        edited: wire_modified,
                        dropped: true,
                        plugin_tags,
                        plugin_note,
                    });
                }
                InterceptDecision::ForwardModified {
                    head_text: edited_head,
                    body: edited_body,
                    auto_content_length,
                    ..
                } => {
                    let body_bytes = match edited_body {
                        RequestBody::Utf8(s) => s.into_bytes(),
                        RequestBody::RawBytes(b) => b,
                    };
                    let cleaned_head = if body_decompressed {
                        strip_content_encoding_header(&edited_head)
                    } else {
                        edited_head
                    };
                    let edited_is_no_body =
                        parse_response_head(cleaned_head.as_bytes(), hc.method)
                            .is_ok_and(|p| p.no_body);
                    // When `body_decompressed` stripped `Content-Encoding`, force Content-Length
                    // recalculation even if `auto_content_length` is false so stale compressed CL
                    // or chunked TE cannot corrupt downstream framing.
                    let force_cl = auto_content_length || body_decompressed;
                    let final_head_str = if force_cl && !edited_is_no_body {
                        apply_auto_content_length(&cleaned_head, &body_bytes, true)
                    } else {
                        normalize_head_crlf(&cleaned_head)
                    };
                    raw_head = final_head_str.into_bytes();
                    resp_body = if edited_is_no_body {
                        BodyBuf::Owned(Vec::new())
                    } else {
                        BodyBuf::Owned(body_bytes)
                    };
                    raw_trailers.clear();
                    wire_modified = true;
                    wire_is_chunked = false;
                    if let Ok(mut reparsed) = parse_response_head(&raw_head, hc.method) {
                        wire_is_chunked =
                            !reparsed.no_body && !force_cl && reparsed.framing.is_chunked;
                        reparsed.keep_alive = orig_keep_alive && reparsed.keep_alive;
                        reparsed.is_upgrade_101 = orig_is_upgrade_101;
                        parsed = reparsed;
                        if parsed.no_body {
                            resp_body.clear();
                            wire_is_chunked = false;
                        }
                    }
                }
                InterceptDecision::ForwardOriginal
                | InterceptDecision::ForwardOriginalAndInterceptResponse => {}
            }
        }
    }

    let wire_to_client = if parsed.no_body {
        let mut w = Vec::with_capacity(raw_head.len() + 4);
        w.extend_from_slice(&raw_head);
        w.extend_from_slice(b"\r\n\r\n");
        w
    } else if wire_is_chunked {
        build_request_wire(&raw_head, resp_body.as_slice(), true, &raw_trailers)
    } else {
        let mut w = Vec::with_capacity(raw_head.len() + 4 + resp_body.len());
        w.extend_from_slice(&raw_head);
        w.extend_from_slice(b"\r\n\r\n");
        w.extend_from_slice(resp_body.as_slice());
        w
    };

    client.write_all(&wire_to_client).await.map_err(|e| {
        ResponseFailure::AfterUpstreamBytes {
            err: ConnError::Io(e),
            client_head_sent: true,
        }
    })?;
    client.flush().await.map_err(|e| {
        ResponseFailure::AfterUpstreamBytes {
            err: ConnError::Io(e),
            client_head_sent: true,
        }
    })?;

    let raw_history = if parsed.no_body {
        if wire_to_client.len() <= MAX_CAPTURE_BODY_BYTES {
            wire_to_client
        } else {
            build_capped_raw_message(&raw_head, &[])
        }
    } else if !wire_is_chunked && wire_to_client.len() <= MAX_CAPTURE_BODY_BYTES {
        // Reuse the already-assembled wire buffer instead of copying multi-MB response bodies twice.
        wire_to_client
    } else {
        build_capped_raw_message(&raw_head, resp_body.as_slice())
    };

    Ok(StreamedResponse {
        parsed,
        raw_message: raw_history,
        truncated: false,
        edited: wire_modified,
        dropped: false,
        plugin_tags,
        plugin_note,
    })
}

fn format_associated_request_preview(req_head: &[u8], req_body: &[u8]) -> String {
    const MAX_PREVIEW_BODY: usize = 256 * 1024;
    let head = String::from_utf8_lossy(req_head).replace("\r\n", "\n");
    if req_body.is_empty() {
        return head;
    }
    let slice = &req_body[..req_body.len().min(MAX_PREVIEW_BODY)];
    let truncated = req_body.len() > MAX_PREVIEW_BODY;
    match std::str::from_utf8(slice) {
        Ok(text) => {
            if truncated {
                format!(
                    "{head}\n\n{text}\n\n… (已截断，原始请求体共 {} 字节)",
                    req_body.len()
                )
            } else {
                format!("{head}\n\n{text}")
            }
        }
        Err(err) if err.valid_up_to() > 0 && truncated => {
            let valid = std::str::from_utf8(&slice[..err.valid_up_to()]).unwrap_or("");
            format!(
                "{head}\n\n{valid}\n\n… (已截断，原始请求体共 {} 字节)",
                req_body.len()
            )
        }
        Err(_) => format!("{head}\n\n<二进制请求体，共 {} 字节>", req_body.len()),
    }
}

async fn read_final_response_head<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    upstream: &mut R,
    client: &mut W,
    request_method: &str,
    suppress_100_continue: bool,
) -> Result<(Vec<u8>, ParsedResponseHead), ResponseFailure> {
    match tokio::time::timeout(UPSTREAM_RESPONSE_HEAD_TIMEOUT, upstream.fill_buf()).await {
        Ok(Ok([])) => {
            return Err(ResponseFailure::BeforeAnyBytes(ConnError::Wire(
                WireError::UnexpectedEof,
            )));
        }
        Ok(Err(e)) => return Err(ResponseFailure::BeforeAnyBytes(ConnError::Io(e))),
        Err(_) => {
            return Err(ResponseFailure::BeforeAnyBytes(ConnError::Io(
                io::Error::new(io::ErrorKind::TimedOut, "upstream response head timed out"),
            )));
        }
        Ok(Ok(_)) => {}
    }

    for _ in 0..=MAX_INTERIM_RESPONSES {
        let raw_head = tokio::time::timeout(UPSTREAM_RESPONSE_HEAD_TIMEOUT, read_head_bytes(upstream))
            .await
            .map_err(|_| ResponseFailure::AfterUpstreamBytes {
                err: ConnError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "upstream response head timed out",
                )),
                client_head_sent: false,
            })?
            .map_err(|err| ResponseFailure::AfterUpstreamBytes {
                err: err.into(),
                client_head_sent: false,
            })?
            .ok_or_else(|| ResponseFailure::AfterUpstreamBytes {
                err: WireError::UnexpectedEof.into(),
                client_head_sent: false,
            })?;
        let parsed = parse_response_head(&raw_head, request_method).map_err(|err| {
            ResponseFailure::AfterUpstreamBytes {
                err: err.into(),
                client_head_sent: false,
            }
        })?;
        if parsed.is_upgrade_101 || !(100..200).contains(&parsed.status_code) {
            return Ok((raw_head, parsed));
        }
        // Relay 1xx interim responses (e.g. 103 Early Hints, 102 Processing, or 100 Continue when
        // we have not already emitted a local 100 Continue) directly to the client.
        if !(suppress_100_continue && parsed.status_code == 100) {
            write_head_block(client, &raw_head).await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
            client.flush().await.map_err(|e| {
                ResponseFailure::AfterUpstreamBytes {
                    err: ConnError::Io(e),
                    client_head_sent: true,
                }
            })?;
        }
    }
    Err(ResponseFailure::AfterUpstreamBytes {
        err: WireError::InvalidResponse("too many interim 1xx responses".into()).into(),
        client_head_sent: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn read_and_maybe_stream_request_body<S>(
    client: &mut BufReader<S>,
    parsed: &ParsedRequestHead,
    forward_head: &[u8],
    target: &TargetEndpoint,
    upstream_slot: &mut Option<UpstreamConn>,
    ctx: &ProxyContext,
    rules: &ProxyRuntimeRules,
    rules_version: u64,
) -> Result<ClientBody, ConnError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if parsed.framing.is_chunked {
        return read_chunked_or_stream(
            client,
            forward_head,
            target,
            upstream_slot,
            &ctx.upstream_pool,
            &ctx.upstream_tls,
            rules,
            rules_version,
        )
        .await;
    }

    let Some(content_length) = parsed.framing.content_length else {
        return Ok(ClientBody::Buffered {
            body: Vec::new(),
            was_chunked: false,
            raw_trailers: Vec::new(),
        });
    };

    if content_length > MAX_CAPTURE_BODY_BYTES {
        let (mut upstream, _) = take_or_connect_upstream(
            upstream_slot,
            &ctx.upstream_pool,
            target,
            &ctx.upstream_tls,
            rules,
            rules_version,
        )
        .await?;
        let started = Instant::now();
        write_head_block(upstream.reader.get_mut(), forward_head).await?;
        let mut captured_prefix = Vec::with_capacity(INITIAL_BODY_CAP_BYTES);
        let mut truncated = false;
        stream_exact_bytes(
            client,
            upstream.reader.get_mut(),
            content_length,
            &mut captured_prefix,
            &mut truncated,
            false,
        )
        .await?;
        upstream.reader.get_mut().flush().await?;
        return Ok(ClientBody::OversizedStreamed {
            captured_prefix,
            upstream,
            started,
        });
    }

    let mut body = Vec::with_capacity(content_length.min(INITIAL_BODY_CAP_BYTES));
    read_exact_into(client, content_length, &mut body).await?;
    Ok(ClientBody::Buffered {
        body,
        was_chunked: false,
        raw_trailers: Vec::new(),
    })
}

async fn write_head_block<W: AsyncWrite + Unpin>(writer: &mut W, head: &[u8]) -> io::Result<()> {
    write_two_slices_all(writer, head, b"\r\n\r\n").await
}

#[allow(clippy::too_many_arguments)]
async fn read_chunked_or_stream<S>(
    client: &mut BufReader<S>,
    forward_head: &[u8],
    target: &TargetEndpoint,
    upstream_slot: &mut Option<UpstreamConn>,
    upstream_pool: &UpstreamPool,
    upstream_tls: &Arc<ClientConfig>,
    rules: &ProxyRuntimeRules,
    rules_version: u64,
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
            let (mut upstream, _) = take_or_connect_upstream(
                upstream_slot,
                upstream_pool,
                target,
                upstream_tls,
                rules,
                rules_version,
            )
            .await?;
            let started = Instant::now();
            let writer = upstream.reader.get_mut();

            if !body.is_empty() {
                let mut lead = Vec::with_capacity(forward_head.len() + 24);
                lead.extend_from_slice(forward_head);
                lead.extend_from_slice(b"\r\n\r\n");
                let _ = io::Write::write_fmt(&mut lead, format_args!("{:x}\r\n", body.len()));
                writer.write_all(&lead).await?;
                writer.write_all(&body).await?;

                let mut next_hdr = Vec::with_capacity(size_line.len() + 4);
                next_hdr.extend_from_slice(b"\r\n");
                next_hdr.extend_from_slice(&size_line);
                next_hdr.extend_from_slice(b"\r\n");
                writer.write_all(&next_hdr).await?;
            } else {
                let mut lead = Vec::with_capacity(forward_head.len() + size_line.len() + 6);
                lead.extend_from_slice(forward_head);
                lead.extend_from_slice(b"\r\n\r\n");
                lead.extend_from_slice(&size_line);
                lead.extend_from_slice(b"\r\n");
                writer.write_all(&lead).await?;
            }

            let mut truncated = true;
            // Stream the chunk that pushed us over MAX_CAPTURE_BODY_BYTES.
            stream_exact_bytes(client, writer, chunk_size, &mut body, &mut truncated, false)
                .await?;
            consume_chunk_terminator(client).await?;
            writer.write_all(b"\r\n").await?;

            // Stream remaining chunks and trailers verbatim.
            stream_chunked_body(client, writer, &mut body, &mut truncated, false).await?;
            writer.flush().await?;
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

async fn stream_chunked_body<R, W>(
    reader: &mut R,
    writer: &mut W,
    captured: &mut Vec<u8>,
    truncated: &mut bool,
    flush_each_chunk: bool,
) -> Result<(), ConnError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let mut size_line =
            read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                .await?;
        let chunk_size = parse_chunk_size(&size_line)?;
        size_line.extend_from_slice(b"\r\n");

        if chunk_size == 0 {
            writer.write_all(&size_line).await?;
            stream_trailers(reader, writer).await?;
            return Ok(());
        }

        // Fast path: when the full chunk + terminator is already buffered in `reader`, coalesce
        // `size_line + payload + "\r\n"` into a single vectored write (3x fewer syscalls / TLS
        // records on small SSE & chunked JSON responses).
        let buf = reader.fill_buf().await?;
        let term_len = if buf.len() >= chunk_size + 2
            && buf[chunk_size] == b'\r'
            && buf[chunk_size + 1] == b'\n'
        {
            Some(2usize)
        } else if buf.len() > chunk_size && buf[chunk_size] == b'\n' {
            Some(1usize)
        } else {
            None
        };
        if let Some(tlen) = term_len {
            let payload = &buf[..chunk_size];
            record_capture_slice(captured, truncated, payload);
            write_three_slices_all(writer, &size_line, payload, b"\r\n").await?;
            reader.consume(chunk_size + tlen);
            if flush_each_chunk {
                writer.flush().await?;
            }
            continue;
        }

        writer.write_all(&size_line).await?;
        stream_exact_bytes(
            reader,
            writer,
            chunk_size,
            captured,
            truncated,
            flush_each_chunk,
        )
        .await?;
        consume_chunk_terminator(reader).await?;
        writer.write_all(b"\r\n").await?;
        if flush_each_chunk {
            writer.flush().await?;
        }
    }
}

fn record_capture_slice(captured: &mut Vec<u8>, truncated: &mut bool, bytes: &[u8]) {
    let room = MAX_CAPTURE_BODY_BYTES.saturating_sub(captured.len());
    if room > 0 {
        let keep = bytes.len().min(room);
        captured.extend_from_slice(&bytes[..keep]);
    }
    if bytes.len() > room {
        *truncated = true;
    }
}

async fn stream_exact_bytes<R, W>(
    reader: &mut R,
    writer: &mut W,
    mut remaining: usize,
    captured: &mut Vec<u8>,
    truncated: &mut bool,
    flush_each_chunk: bool,
) -> Result<(), ConnError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while remaining > 0 {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(WireError::UnexpectedEof.into());
        }
        let take = chunk.len().min(remaining);
        record_capture_slice(captured, truncated, &chunk[..take]);
        writer.write_all(&chunk[..take]).await?;
        if flush_each_chunk {
            writer.flush().await?;
        }
        reader.consume(take);
        remaining -= take;
    }
    Ok(())
}

async fn stream_until_eof<R, W>(
    reader: &mut R,
    writer: &mut W,
    captured: &mut Vec<u8>,
    truncated: &mut bool,
    flush_each_chunk: bool,
) -> Result<(), ConnError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        let take = chunk.len();
        record_capture_slice(captured, truncated, chunk);
        writer.write_all(chunk).await?;
        if flush_each_chunk {
            writer.flush().await?;
        }
        reader.consume(take);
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
        let mut trailer = read_line_crlf_capped(reader, remaining, WireError::HeaderTooLarge)
            .await
            .map_err(|e| match e {
                WireError::HeaderTooLarge(_) => WireError::HeaderTooLarge(MAX_HEADER_BYTES),
                other => other,
            })?;
        let is_end = trailer.is_empty();
        trailer.extend_from_slice(b"\r\n");
        writer.write_all(&trailer).await?;
        if is_end {
            break;
        }
        trailer_bytes = trailer_bytes.saturating_add(trailer.len());
        if trailer_bytes > MAX_HEADER_BYTES {
            return Err(WireError::HeaderTooLarge(MAX_HEADER_BYTES).into());
        }
    }
    Ok(())
}

fn build_capped_raw_message(raw_head: &[u8], body: &[u8]) -> Vec<u8> {
    let head_overhead = raw_head.len() + 4;
    let keep_body = MAX_CAPTURE_BODY_BYTES.saturating_sub(head_overhead);
    let kept = &body[..body.len().min(keep_body)];
    let mut raw = Vec::with_capacity(head_overhead + kept.len());
    raw.extend_from_slice(raw_head);
    raw.extend_from_slice(b"\r\n\r\n");
    raw.extend_from_slice(kept);
    raw
}

fn build_request_wire(
    forward_head: &[u8],
    body: &[u8],
    was_chunked: bool,
    raw_trailers: &[u8],
) -> Vec<u8> {
    if !was_chunked {
        let mut wire = Vec::with_capacity(forward_head.len() + 4 + body.len());
        wire.extend_from_slice(forward_head);
        wire.extend_from_slice(b"\r\n\r\n");
        wire.extend_from_slice(body);
        return wire;
    }

    let mut wire = Vec::with_capacity(forward_head.len() + body.len() + raw_trailers.len() + 32);
    wire.extend_from_slice(forward_head);
    wire.extend_from_slice(b"\r\n\r\n");
    if !body.is_empty() {
        let _ = io::Write::write_fmt(&mut wire, format_args!("{:x}\r\n", body.len()));
        wire.extend_from_slice(body);
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"0\r\n");
    wire.extend_from_slice(raw_trailers);
    wire.extend_from_slice(b"\r\n");
    wire
}

fn is_upstream_idle_dead(conn: &UpstreamConn) -> bool {
    if !conn.reader.buffer().is_empty() {
        return true;
    }
    let mut cx = Context::from_waker(Waker::noop());
    let mut probe = [0u8; 1];
    let mut read_buf = ReadBuf::new(&mut probe);
    match conn.reader.get_ref() {
        ProxyStream::Plain(tcp) => matches!(tcp.poll_peek(&mut cx, &mut read_buf), Poll::Ready(_)),
        ProxyStream::Tls(tls) => {
            let (tcp, _) = tls.get_ref();
            // 0 bytes = TCP FIN, Err = TCP RST/error. Non-zero TLS bytes may be a TLS 1.3
            // post-handshake NewSessionTicket, so keep the socket alive in that case.
            matches!(
                tcp.poll_peek(&mut cx, &mut read_buf),
                Poll::Ready(Ok(0) | Err(_))
            )
        }
    }
}

async fn take_or_connect_upstream(
    slot: &mut Option<UpstreamConn>,
    pool: &UpstreamPool,
    target: &TargetEndpoint,
    upstream_tls: &Arc<ClientConfig>,
    rules: &ProxyRuntimeRules,
    rules_version: u64,
) -> Result<(UpstreamConn, bool), ConnError> {
    if let Some(conn) = slot.take() {
        if conn.target == *target
            && conn.rules_version == rules_version
            && !is_upstream_idle_dead(&conn)
        {
            return Ok((conn, true));
        }
        if conn.rules_version == rules_version && !is_upstream_idle_dead(&conn) {
            pool.put(conn);
        }
    }

    if let Some(conn) = pool.take(target, rules_version) {
        return Ok((conn, true));
    }

    let conn = connect_upstream(target, upstream_tls, rules, rules_version).await?;
    Ok((conn, false))
}

async fn connect_upstream(
    target: &TargetEndpoint,
    upstream_tls: &Arc<ClientConfig>,
    rules: &ProxyRuntimeRules,
    rules_version: u64,
) -> Result<UpstreamConn, ConnError> {
    let host = strip_ipv6_brackets(&target.host);
    let tcp = tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        crate::upstream::connect_raw_tcp(host, target.port, rules),
    )
    .await
    .map_err(|_| {
        ConnError::Upstream(format!(
            "upstream TCP connect timed out for {host}:{}",
            target.port
        ))
    })?
    .map_err(ConnError::Upstream)?;

    let stream = if target.scheme.eq_ignore_ascii_case("https") {
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|e| ConnError::Upstream(format!("invalid TLS server name {host:?}: {e}")))?;
        let tls = tokio::time::timeout(
            TLS_HANDSHAKE_TIMEOUT,
            TlsConnector::from(Arc::clone(upstream_tls)).connect(server_name, tcp),
        )
        .await
        .map_err(|_| ConnError::Upstream(format!("TLS handshake timed out to {host}")))?
        .map_err(|e| ConnError::Upstream(format!("TLS handshake to {host}: {e}")))?;
        ProxyStream::Tls(Box::new(tls))
    } else {
        ProxyStream::Plain(tcp)
    };

    Ok(UpstreamConn {
        target: target.clone(),
        rules_version,
        reader: BufReader::with_capacity(IO_BUF_BYTES, stream),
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
    let parsed = parse_request_head(&raw_head)?;
    Ok(Some(RequestHead { raw_head, parsed }))
}

fn parse_connect_authority(target: &str) -> Result<(String, u16), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("empty CONNECT target".into());
    }
    parse_host_port(trimmed, 443)
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    let authority = authority.trim();
    if authority.is_empty() {
        return Err("empty authority".into());
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, rest)) = after_bracket.split_once(']') else {
            return Err(format!("unclosed IPv6 bracket in {authority:?}"));
        };
        if host.is_empty() {
            return Err(format!("empty IPv6 host in {authority:?}"));
        }
        if host.parse::<Ipv6Addr>().is_err() {
            return Err(format!("invalid IPv6 literal in {authority:?}"));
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

    if authority.contains('[') || authority.contains(']') {
        return Err(format!("unexpected bracket in authority {authority:?}"));
    }

    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("empty host in {authority:?}"));
        }
        if host.contains(':') {
            return Err(format!(
                "unbracketed IPv6 literal or extra ':' in {authority:?}"
            ));
        }
        if !is_valid_non_ipv6_host(host) {
            return Err(format!("invalid host in {authority:?}"));
        }
        let port = parse_port(port_str, authority)?;
        Ok((host.to_string(), port))
    } else {
        if !is_valid_non_ipv6_host(authority) {
            return Err(format!("invalid host in {authority:?}"));
        }
        Ok((authority.to_string(), default_port))
    }
}

fn is_valid_non_ipv6_host(host: &str) -> bool {
    !host.is_empty() && !host.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn parse_port(port_str: &str, authority: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid port in {authority:?}"));
    }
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
        let origin_target = if is_absolute_http_target(&req_head.parsed.target) {
            parse_absolute_http_target(&req_head.parsed.target)?.1
        } else {
            req_head.parsed.target.clone()
        };
        return Ok((tunnel.clone(), origin_target));
    }

    if is_absolute_http_target(&req_head.parsed.target) {
        return parse_absolute_http_target(&req_head.parsed.target);
    }

    let host_header = req_head
        .parsed
        .framing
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
        req_head.parsed.target.clone(),
    ))
}

struct RequestHeadFlags {
    is_plugin_internal: bool,
    browser_relay: Option<Option<BrowserRelayTransport>>,
    has_expect_100_continue: bool,
    needs_rewrite: bool,
}

/// Scans `raw_head` in a single pass to extract plugin-internal auth, browser-relay header,
/// `Expect: 100-continue`, and whether any hop-by-hop header stripping or CRLF normalization is
/// needed (replacing 4 separate header scans + 4 colon searches per line).
fn scan_request_head_flags(
    raw_head: &[u8],
    expected_token: &str,
    strict_token: bool,
    check_expect: bool,
    check_relay: bool,
) -> RequestHeadFlags {
    let expected = expected_token.as_bytes();
    let mut flags = RequestHeadFlags {
        is_plugin_internal: false,
        browser_relay: None,
        has_expect_100_continue: false,
        needs_rewrite: false,
    };
    let mut pos = 0usize;
    let mut line_index = 0usize;
    while pos <= raw_head.len() {
        let rel_nl = raw_head[pos..].iter().position(|&b| b == b'\n');
        let (line_end, next_pos) = match rel_nl {
            Some(off) => {
                let end = pos + off;
                if end == pos || raw_head[end - 1] != b'\r' {
                    flags.needs_rewrite = true;
                    (end, end + 1)
                } else {
                    (end - 1, end + 1)
                }
            }
            None => (raw_head.len(), raw_head.len() + 1),
        };
        if line_index > 0 {
            let line = &raw_head[pos..line_end];
            if let Some(colon) = line.iter().position(|&b| b == b':') {
                let name = line[..colon].trim_ascii();
                if name.eq_ignore_ascii_case(b"proxy-connection")
                    || name.eq_ignore_ascii_case(b"proxy-authorization")
                {
                    flags.needs_rewrite = true;
                } else if name.eq_ignore_ascii_case(PLUGIN_INTERNAL_HEADER.as_bytes()) {
                    flags.needs_rewrite = true;
                    let value = line[colon + 1..].trim_ascii();
                    if constant_time_eq(value, expected) || (!strict_token && value == b"1") {
                        flags.is_plugin_internal = true;
                    }
                } else if name.eq_ignore_ascii_case(BROWSER_RELAY_HEADER.as_bytes()) {
                    flags.needs_rewrite = true;
                    if check_relay && flags.browser_relay.is_none() {
                        let value = line[colon + 1..].trim_ascii();
                        if !(value.eq_ignore_ascii_case(b"0")
                            || value.eq_ignore_ascii_case(b"false")
                            || value.eq_ignore_ascii_case(b"off"))
                        {
                            if value.eq_ignore_ascii_case(b"xhr")
                                || value.eq_ignore_ascii_case(b"xmlhttprequest")
                            {
                                flags.browser_relay = Some(Some(BrowserRelayTransport::Xhr));
                            } else if value.eq_ignore_ascii_case(b"fetch") {
                                flags.browser_relay = Some(Some(BrowserRelayTransport::Fetch));
                            } else {
                                flags.browser_relay = Some(None);
                            }
                        }
                    }
                } else if check_expect
                    && !flags.has_expect_100_continue
                    && name.eq_ignore_ascii_case(b"expect")
                    && line[colon + 1..]
                        .split(|&b| b == b',')
                        .any(|tok| tok.trim_ascii().eq_ignore_ascii_case(b"100-continue"))
                {
                    flags.has_expect_100_continue = true;
                }
            }
        }
        line_index += 1;
        pos = next_pos;
    }
    flags
}

/// Rewrites only the request-line target (when `new_target` is `Some`) and strips hop-by-hop
/// `Proxy-Connection` headers while preserving all remaining header bytes verbatim.
///
/// Takes ownership of `raw_head` so the common HTTPS/origin-form case with already-CRLF line
/// endings and no stripped headers performs zero allocations and zero copies.
fn rewrite_request_head_with_flag(
    raw_head: Vec<u8>,
    new_target: Option<&str>,
    needs_rewrite: bool,
) -> Vec<u8> {
    if new_target.is_none() && !needs_rewrite {
        return raw_head;
    }

    let mut out = Vec::with_capacity(raw_head.len() + 16);
    let mut pos = 0usize;
    let mut line_index = 0usize;
    let mut wrote_any = false;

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
                write_rewritten_request_line(&mut out, line, origin_target);
            } else {
                out.extend_from_slice(line);
            }
            wrote_any = true;
        } else if !is_stripped_proxy_header(line) {
            if wrote_any {
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(line);
            wrote_any = true;
        }

        line_index += 1;
        pos = next_pos;
    }

    out
}

#[cfg(test)]
fn rewrite_request_head_owned(raw_head: Vec<u8>, new_target: Option<&str>) -> Vec<u8> {
    let flags = scan_request_head_flags(&raw_head, "", false, false, false);
    rewrite_request_head_with_flag(raw_head, new_target, flags.needs_rewrite)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
fn has_plugin_internal_header(raw_head: &[u8], expected_token: &str, strict: bool) -> bool {
    scan_request_head_flags(raw_head, expected_token, strict, false, false).is_plugin_internal
}

#[cfg(test)]
fn has_expect_100_continue(raw_head: &[u8]) -> bool {
    scan_request_head_flags(raw_head, "", false, true, false).has_expect_100_continue
}

enum RelayBodyError {
    TooLarge,
    Conn(ConnError),
}

async fn read_buffered_request_body_for_relay<S>(
    client: &mut BufReader<S>,
    parsed: &ParsedRequestHead,
) -> Result<Vec<u8>, RelayBodyError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if parsed.framing.is_chunked {
        let mut body = Vec::new();
        let mut raw_trailers = Vec::new();
        loop {
            let size_line =
                read_line_crlf_capped(client, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                    .await
                    .map_err(|e| RelayBodyError::Conn(e.into()))?;
            let chunk_size = parse_chunk_size(&size_line)
                .map_err(|e| RelayBodyError::Conn(e.into()))?;
            if chunk_size == 0 {
                read_trailers_buffered(client, &mut raw_trailers)
                    .await
                    .map_err(|e| RelayBodyError::Conn(e.into()))?;
                return Ok(body);
            }
            if body
                .len()
                .checked_add(chunk_size)
                .is_none_or(|total| total > MAX_CAPTURE_BODY_BYTES)
            {
                return Err(RelayBodyError::TooLarge);
            }
            read_exact_into(client, chunk_size, &mut body)
                .await
                .map_err(|e| RelayBodyError::Conn(e.into()))?;
            consume_chunk_terminator(client)
                .await
                .map_err(|e| RelayBodyError::Conn(e.into()))?;
        }
    }

    let Some(content_length) = parsed.framing.content_length else {
        return Ok(Vec::new());
    };
    if content_length > MAX_CAPTURE_BODY_BYTES {
        return Err(RelayBodyError::TooLarge);
    }
    let mut body = Vec::with_capacity(content_length.min(INITIAL_BODY_CAP_BYTES));
    read_exact_into(client, content_length, &mut body)
        .await
        .map_err(|e| RelayBodyError::Conn(e.into()))?;
    Ok(body)
}

fn default_http_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

async fn write_three_slices_all<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut first: &[u8],
    mut second: &[u8],
    mut third: &[u8],
) -> io::Result<()> {
    if !writer.is_write_vectored() {
        if !first.is_empty() {
            writer.write_all(first).await?;
        }
        if !second.is_empty() {
            writer.write_all(second).await?;
        }
        if !third.is_empty() {
            writer.write_all(third).await?;
        }
        return Ok(());
    }
    while !first.is_empty() || !second.is_empty() || !third.is_empty() {
        let bufs = [
            IoSlice::new(first),
            IoSlice::new(second),
            IoSlice::new(third),
        ];
        let mut n = writer.write_vectored(&bufs).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole vectored chunk to client",
            ));
        }
        if n < first.len() {
            first = &first[n..];
            continue;
        }
        n -= first.len();
        first = &[];
        if n < second.len() {
            second = &second[n..];
            continue;
        }
        n -= second.len();
        second = &[];
        third = &third[n.min(third.len())..];
    }
    Ok(())
}

async fn write_two_slices_all<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut first: &[u8],
    mut second: &[u8],
) -> io::Result<()> {
    if second.is_empty() {
        return writer.write_all(first).await;
    }
    if first.is_empty() {
        return writer.write_all(second).await;
    }
    if !writer.is_write_vectored() {
        writer.write_all(first).await?;
        return writer.write_all(second).await;
    }
    while !first.is_empty() || !second.is_empty() {
        let bufs = [IoSlice::new(first), IoSlice::new(second)];
        let n = writer.write_vectored(&bufs).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole vectored response to client",
            ));
        }
        if n < first.len() {
            first = &first[n..];
        } else {
            let rem = n - first.len();
            first = &[];
            second = &second[rem.min(second.len())..];
        }
    }
    Ok(())
}

fn build_browser_relay_response_head(
    request_method: &str,
    resp: &BrowserRelayResponse,
    keep_alive: bool,
) -> (Vec<u8>, bool) {
    let clean_reason = if resp.status_text.contains(['\r', '\n']) {
        Cow::Owned(resp.status_text.replace(['\r', '\n'], " "))
    } else {
        Cow::Borrowed(resp.status_text.as_str())
    };
    let trimmed_reason = clean_reason.trim();
    let reason = if trimmed_reason.is_empty() {
        default_http_reason_phrase(resp.status)
    } else {
        trimmed_reason
    };
    let is_head = request_method.eq_ignore_ascii_case("HEAD");
    let no_body_status =
        resp.status == 204 || resp.status == 304 || (100..200).contains(&resp.status);
    let omit_body = is_head || no_body_status;
    let had_content_encoding = resp.headers.iter().any(|(k, v)| {
        k.trim().eq_ignore_ascii_case("content-encoding")
            && !v.trim().is_empty()
            && !v.trim().eq_ignore_ascii_case("identity")
    });
    let strip_upstream_cl = !is_head || had_content_encoding || no_body_status;

    let header_bytes: usize = resp
        .headers
        .iter()
        .map(|(k, v)| k.len() + v.len() + 4)
        .sum();
    let mut out = Vec::with_capacity(96 + reason.len() + resp.transport_label.len() + header_bytes);
    let _ = io::Write::write_fmt(&mut out, format_args!("HTTP/1.1 {} {}\r\n", resp.status, reason));
    for (k, v) in &resp.headers {
        let name = k.trim();
        if name.is_empty()
            || name.contains('\r')
            || name.contains('\n')
            || (strip_upstream_cl && name.eq_ignore_ascii_case("content-length"))
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-encoding")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("keep-alive")
            || name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("proxy-authenticate")
            || name.eq_ignore_ascii_case("te")
            || name.eq_ignore_ascii_case("trailers")
            || name.eq_ignore_ascii_case("upgrade")
        {
            continue;
        }
        let clean_val = if v.as_bytes().iter().any(|&b| b == b'\r' || b == b'\n') {
            Cow::Owned(v.replace(['\r', '\n'], " "))
        } else {
            Cow::Borrowed(v.as_str())
        };
        let _ = io::Write::write_fmt(&mut out, format_args!("{name}: {clean_val}\r\n"));
    }
    let _ = io::Write::write_fmt(
        &mut out,
        format_args!("X-FloatSuite-Transport: {}\r\n", resp.transport_label),
    );
    if !is_head && !no_body_status {
        let _ = io::Write::write_fmt(&mut out, format_args!("Content-Length: {}\r\n", resp.body.len()));
    }
    if keep_alive {
        out.extend_from_slice(b"Connection: keep-alive\r\n\r\n");
    } else {
        out.extend_from_slice(b"Connection: close\r\n\r\n");
    }
    (out, omit_body)
}

struct PrefixedRead<R> {
    prefix: Vec<u8>,
    offset: usize,
    inner: R,
}

impl<R> PrefixedRead<R> {
    fn new(prefix: Vec<u8>, inner: R) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixedRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            self.offset += take;
            if self.offset >= self.prefix.len() {
                self.prefix.clear();
                self.prefix.shrink_to_fit();
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsHalfExit {
    /// Clean RFC 6455 Close frame was forwarded; allow brief grace drain for peer's Close reply.
    CloseFrame,
    /// EOF, protocol violation, or I/O error; abort the opposite half immediately.
    Aborted,
}

async fn relay_websocket_session<S, U>(
    client: &mut BufReader<S>,
    mut upstream: BufReader<U>,
    connection_id: i64,
    target: TargetEndpoint,
    ws_path: String,
    ws_query: String,
    ctx: Arc<ProxyContext>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let client_prefix = client.buffer().to_vec();
    client.consume(client_prefix.len());
    let upstream_prefix = upstream.buffer().to_vec();
    upstream.consume(upstream_prefix.len());

    let (client_r, mut client_w) = tokio::io::split(client.get_mut());
    let (upstream_r, mut upstream_w) = tokio::io::split(upstream.into_inner());

    let mut client_reader =
        BufReader::with_capacity(IO_BUF_BYTES, PrefixedRead::new(client_prefix, client_r));
    let mut upstream_reader =
        BufReader::with_capacity(IO_BUF_BYTES, PrefixedRead::new(upstream_prefix, upstream_r));

    let c2s = relay_ws_half(
        &mut client_reader,
        &mut upstream_w,
        WsDirection::ClientToServer,
        connection_id,
        &target,
        &ws_path,
        &ws_query,
        &ctx,
    );
    let s2c = relay_ws_half(
        &mut upstream_reader,
        &mut client_w,
        WsDirection::ServerToClient,
        connection_id,
        &target,
        &ws_path,
        &ws_query,
        &ctx,
    );
    tokio::pin!(c2s);
    tokio::pin!(s2c);

    tokio::select! {
        exit = &mut c2s => {
            if exit == WsHalfExit::CloseFrame {
                let _ = tokio::time::timeout(WS_CLOSE_GRACE_TIMEOUT, &mut s2c).await;
            }
        }
        exit = &mut s2c => {
            if exit == WsHalfExit::CloseFrame {
                let _ = tokio::time::timeout(WS_CLOSE_GRACE_TIMEOUT, &mut c2s).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_ws_half<R, W>(
    reader: &mut R,
    writer: &mut W,
    direction: WsDirection,
    connection_id: i64,
    target: &TargetEndpoint,
    ws_path: &str,
    ws_query: &str,
    ctx: &Arc<ProxyContext>,
) -> WsHalfExit
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let ws_scheme = if target.scheme.eq_ignore_ascii_case("https")
        || target.scheme.eq_ignore_ascii_case("wss")
    {
        "wss"
    } else {
        "ws"
    };
    let mut frag_opcode: Option<WsOpcode> = None;
    let mut frag_rsv1 = false;
    let mut frag_masked = direction == WsDirection::ClientToServer;
    let mut frag_streaming = false;
    let mut frag_buf: Vec<u8> = Vec::new();

    loop {
        let frame = match read_ws_frame(reader, MAX_WS_CAPTURE_BYTES).await {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => {
                let _ = writer.shutdown().await;
                return WsHalfExit::Aborted;
            }
        };

        // Control frames (Ping / Pong / Close) may be interleaved between fragmented data frames.
        if frame.opcode.is_control() {
            let write_res = write_ws_frame(
                writer,
                frame.opcode,
                &frame.payload,
                frame.masked,
                true,
                false,
            )
            .await;
            if frame.opcode == WsOpcode::Close {
                ctx.record_ws_message(NewWsMessage {
                    connection_id,
                    timestamp_ms: now_unix_ms(),
                    direction,
                    opcode: WsOpcode::Close,
                    payload: frame.payload,
                    edited: false,
                    dropped: false,
                    truncated: false,
                    note: String::new(),
                });
            }
            if write_res.is_err() {
                let _ = writer.shutdown().await;
                return WsHalfExit::Aborted;
            }
            if frame.opcode == WsOpcode::Close {
                let _ = writer.shutdown().await;
                return WsHalfExit::CloseFrame;
            }
            continue;
        }

        // Reassemble fragmented data messages (FIN=0 followed by Continuation frames).
        // If cumulative size exceeds MAX_WS_CAPTURE_BYTES, transition to streaming bypass so the
        // peer receives every byte verbatim without corruption while History keeps a 10 MiB prefix.
        let (msg_opcode, msg_rsv1, msg_masked, msg_payload) =
            if frame.opcode == WsOpcode::Continuation {
                let Some(op) = frag_opcode else {
                    // RFC 6455 §5.4: unsolicited continuation frame without an initial fragment.
                    let _ = writer.shutdown().await;
                    return WsHalfExit::Aborted;
                };
                if frag_streaming {
                    if write_ws_frame(
                        writer,
                        WsOpcode::Continuation,
                        &frame.payload,
                        frame.masked,
                        frame.fin,
                        false,
                    )
                    .await
                    .is_err()
                    {
                        let _ = writer.shutdown().await;
                        return WsHalfExit::Aborted;
                    }
                    if frame.fin {
                        let captured = std::mem::take(&mut frag_buf);
                        let recorded = if frag_rsv1 {
                            inflate_permessage_deflate(&captured, MAX_WS_CAPTURE_BYTES)
                                .unwrap_or(captured)
                        } else {
                            captured
                        };
                        ctx.record_ws_message(NewWsMessage {
                            connection_id,
                            timestamp_ms: now_unix_ms(),
                            direction,
                            opcode: op,
                            payload: recorded,
                            edited: false,
                            dropped: false,
                            truncated: true,
                            note: String::new(),
                        });
                        frag_opcode = None;
                        frag_rsv1 = false;
                        frag_streaming = false;
                    }
                    continue;
                }

                if frag_buf.len().saturating_add(frame.payload.len()) > MAX_WS_CAPTURE_BYTES {
                    // Flush buffered prefix as opening fragment, then stream this continuation verbatim.
                    if write_ws_frame(writer, op, &frag_buf, frag_masked, false, frag_rsv1)
                        .await
                        .is_err()
                        || write_ws_frame(
                            writer,
                            WsOpcode::Continuation,
                            &frame.payload,
                            frame.masked,
                            frame.fin,
                            false,
                        )
                        .await
                        .is_err()
                    {
                        let _ = writer.shutdown().await;
                        return WsHalfExit::Aborted;
                    }
                    let room = MAX_WS_CAPTURE_BYTES.saturating_sub(frag_buf.len());
                    if room > 0 {
                        let take = frame.payload.len().min(room);
                        frag_buf.extend_from_slice(&frame.payload[..take]);
                    }
                    if frame.fin {
                        let captured = std::mem::take(&mut frag_buf);
                        let recorded = if frag_rsv1 {
                            inflate_permessage_deflate(&captured, MAX_WS_CAPTURE_BYTES)
                                .unwrap_or(captured)
                        } else {
                            captured
                        };
                        ctx.record_ws_message(NewWsMessage {
                            connection_id,
                            timestamp_ms: now_unix_ms(),
                            direction,
                            opcode: op,
                            payload: recorded,
                            edited: false,
                            dropped: false,
                            truncated: true,
                            note: String::new(),
                        });
                        frag_opcode = None;
                        frag_rsv1 = false;
                        frag_streaming = false;
                    } else {
                        frag_streaming = true;
                    }
                    continue;
                }

                frag_buf.extend_from_slice(&frame.payload);
                if !frame.fin {
                    continue;
                }
                frag_opcode = None;
                let rsv1 = frag_rsv1;
                let masked = frag_masked;
                frag_rsv1 = false;
                (op, rsv1, masked, std::mem::take(&mut frag_buf))
            } else if !frame.fin {
                // RFC 6455 §5.4: a new data frame cannot start while a fragmented message is open.
                if frag_opcode.is_some() || frag_streaming {
                    let _ = writer.shutdown().await;
                    return WsHalfExit::Aborted;
                }
                frag_opcode = Some(frame.opcode);
                frag_rsv1 = frame.rsv1;
                frag_masked = frame.masked;
                frag_buf = frame.payload;
                continue;
            } else {
                // RFC 6455 §5.4: a new data frame cannot interleave an active fragmented message.
                if frag_opcode.is_some() || frag_streaming {
                    let _ = writer.shutdown().await;
                    return WsHalfExit::Aborted;
                }
                (frame.opcode, frame.rsv1, frame.masked, frame.payload)
            };

        let mut msg_opcode = msg_opcode;
        let mut msg_rsv1 = msg_rsv1;
        let mut msg_payload = msg_payload;
        let mut plugin_edited = false;
        let mut plugin_note = String::new();
        // Lazily cached plaintext payload so compressed frames are inflated at most once per
        // message even when `onWsMessage`, Intercept, and History capture all inspect it.
        let mut cached_plain: Option<Vec<u8>> = None;

        // Run optional `onWsMessage(conn, msg)` plugin hooks before interactive WS Intercept.
        if let Some(hook) = ctx.plugin_hook.as_ref()
            && hook.has_ws_message_hooks()
            && (msg_rsv1
                || hook.matches_ws_message(
                    ws_scheme,
                    &target.host,
                    target.port,
                    ws_path,
                    msg_payload.len(),
                ))
        {
            let hook_payload = if msg_rsv1 {
                let inflated = inflate_permessage_deflate(&msg_payload, MAX_WS_CAPTURE_BYTES)
                    .unwrap_or_else(|| msg_payload.clone());
                cached_plain = Some(inflated.clone());
                if !hook.matches_ws_message(
                    ws_scheme,
                    &target.host,
                    target.port,
                    ws_path,
                    inflated.len(),
                ) {
                    Vec::new()
                } else {
                    inflated
                }
            } else {
                msg_payload.clone()
            };
            if !msg_rsv1
                || hook.matches_ws_message(
                    ws_scheme,
                    &target.host,
                    target.port,
                    ws_path,
                    hook_payload.len(),
                )
            {
                let hook_input = crate::plugin_hook::ProxyWsMessageHookInput {
                    connection_id,
                    scheme: ws_scheme.to_owned(),
                    host: target.host.clone(),
                    port: target.port,
                    path: ws_path.to_owned(),
                    query: ws_query.to_owned(),
                    direction,
                    opcode: msg_opcode,
                    payload: hook_payload,
                    truncated: false,
                };
                let hook_arc = Arc::clone(hook);
                let decision =
                    tokio::task::spawn_blocking(move || hook_arc.on_ws_message(hook_input))
                        .await
                        .unwrap_or_default();
                if let Some(n) = decision.note {
                    plugin_note = n;
                }
                if decision.drop {
                    let recorded = cached_plain.take().unwrap_or(msg_payload);
                    ctx.record_ws_message(NewWsMessage {
                        connection_id,
                        timestamp_ms: now_unix_ms(),
                        direction,
                        opcode: msg_opcode,
                        payload: recorded,
                        edited: false,
                        dropped: true,
                        truncated: false,
                        note: plugin_note,
                    });
                    continue;
                }
                if let Some(new_payload) = decision.payload {
                    msg_payload = new_payload;
                    msg_rsv1 = false;
                    cached_plain = None;
                    plugin_edited = true;
                }
                if let Some(new_op) = decision.opcode {
                    msg_opcode = new_op;
                    plugin_edited = true;
                }
            }
        }

        let should_intercept = if ctx.intercept.is_enabled() {
            let (rules, _) = ctx.rules_snapshot();
            rules
                .intercept
                .should_intercept_ws_frame(&target.host, ws_path, direction)
        } else {
            false
        };

        let out_masked = if plugin_edited {
            direction == WsDirection::ClientToServer
        } else {
            msg_masked
        };

        if !should_intercept {
            if write_ws_frame(
                writer,
                msg_opcode,
                &msg_payload,
                out_masked,
                true,
                msg_rsv1,
            )
            .await
            .is_err()
            {
                let _ = writer.shutdown().await;
                return WsHalfExit::Aborted;
            }
            let recorded_payload = if let Some(plain) = cached_plain {
                plain
            } else if msg_rsv1 {
                inflate_permessage_deflate(&msg_payload, MAX_WS_CAPTURE_BYTES)
                    .unwrap_or(msg_payload)
            } else {
                msg_payload
            };
            ctx.record_ws_message(NewWsMessage {
                connection_id,
                timestamp_ms: now_unix_ms(),
                direction,
                opcode: msg_opcode,
                payload: recorded_payload,
                edited: plugin_edited,
                dropped: false,
                truncated: false,
                note: plugin_note,
            });
            continue;
        }

        // Intercept path: prepare readable copy for UI editing/inspection.
        let display_payload = if let Some(plain) = cached_plain.take() {
            plain
        } else if msg_rsv1 {
            inflate_permessage_deflate(&msg_payload, MAX_WS_CAPTURE_BYTES)
                .unwrap_or_else(|| msg_payload.clone())
        } else {
            msg_payload.clone()
        };

        let body = if msg_opcode == WsOpcode::Text
            && display_payload.len() <= floatsuite_core::http_wire::MAX_INLINE_EDIT_BYTES
        {
            match String::from_utf8(display_payload.clone()) {
                Ok(s) => RequestBody::Utf8(s),
                Err(_) => RequestBody::RawBytes(display_payload.clone()),
            }
        } else {
            RequestBody::RawBytes(display_payload.clone())
        };

        let decision = match ctx.intercept.enqueue_ws_frame(
            connection_id,
            target.clone(),
            ws_path.to_owned(),
            direction,
            msg_opcode,
            body,
            display_payload.clone(),
        ) {
            Some(pending) => Some(pending.wait().await),
            None => None,
        };

        match decision {
            Some(InterceptDecision::Drop) => {
                ctx.record_ws_message(NewWsMessage {
                    connection_id,
                    timestamp_ms: now_unix_ms(),
                    direction,
                    opcode: msg_opcode,
                    payload: display_payload,
                    edited: plugin_edited,
                    dropped: true,
                    truncated: false,
                    note: plugin_note,
                });
            }
            Some(InterceptDecision::ForwardModified { body, .. }) => {
                let mod_bytes = match body {
                    RequestBody::Utf8(s) => s.into_bytes(),
                    RequestBody::RawBytes(b) => b,
                };
                let mod_masked = direction == WsDirection::ClientToServer;
                if write_ws_frame(writer, msg_opcode, &mod_bytes, mod_masked, true, false)
                    .await
                    .is_err()
                {
                    let _ = writer.shutdown().await;
                    return WsHalfExit::Aborted;
                }
                ctx.record_ws_message(NewWsMessage {
                    connection_id,
                    timestamp_ms: now_unix_ms(),
                    direction,
                    opcode: msg_opcode,
                    payload: mod_bytes,
                    edited: true,
                    dropped: false,
                    truncated: false,
                    note: plugin_note,
                });
            }
            Some(InterceptDecision::ForwardOriginal)
            | Some(InterceptDecision::ForwardOriginalAndInterceptResponse)
            | None => {
                if write_ws_frame(
                    writer,
                    msg_opcode,
                    &msg_payload,
                    out_masked,
                    true,
                    msg_rsv1,
                )
                .await
                .is_err()
                {
                    let _ = writer.shutdown().await;
                    return WsHalfExit::Aborted;
                }
                ctx.record_ws_message(NewWsMessage {
                    connection_id,
                    timestamp_ms: now_unix_ms(),
                    direction,
                    opcode: msg_opcode,
                    payload: display_payload,
                    edited: plugin_edited,
                    dropped: false,
                    truncated: false,
                    note: plugin_note,
                });
            }
        }
    }
}

#[cfg(test)]
fn build_browser_relay_response_wire(
    request_method: &str,
    resp: &BrowserRelayResponse,
    keep_alive: bool,
) -> Vec<u8> {
    let (mut out, omit_body) = build_browser_relay_response_head(request_method, resp, keep_alive);
    if !omit_body {
        out.reserve(resp.body.len());
        out.extend_from_slice(&resp.body);
    }
    out
}

async fn write_browser_relay_error_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &str,
) -> io::Result<()> {
    let body = message.as_bytes();
    let head = format!(
        "HTTP/1.1 502 Bad Gateway\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         X-FloatSuite-Transport: browser-tunnel-error\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

fn is_stripped_proxy_header(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return false;
    };
    let name = line[..colon].trim_ascii();
    name.eq_ignore_ascii_case(b"proxy-connection")
        || name.eq_ignore_ascii_case(b"proxy-authorization")
        || name.eq_ignore_ascii_case(PLUGIN_INTERNAL_HEADER.as_bytes())
        || name.eq_ignore_ascii_case(BROWSER_RELAY_HEADER.as_bytes())
}

fn write_rewritten_request_line(out: &mut Vec<u8>, line: &[u8], new_target: &str) {
    let Some(sp1) = line.iter().position(|&b| b == b' ') else {
        out.extend_from_slice(line);
        return;
    };
    let rest = &line[sp1 + 1..];
    let Some(sp2) = rest.iter().rposition(|&b| b == b' ') else {
        out.extend_from_slice(line);
        return;
    };
    let method = &line[..sp1];
    let version = &rest[sp2 + 1..];

    out.extend_from_slice(method);
    out.push(b' ');
    out.extend_from_slice(new_target.as_bytes());
    out.push(b' ');
    out.extend_from_slice(version);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_host_port_handles_ipv6_and_rejects_malformed_authorities() {
        assert_eq!(parse_host_port("[::1]", 80).unwrap(), ("::1".into(), 80));
        assert_eq!(
            parse_host_port("[::1]:8080", 80).unwrap(),
            ("::1".into(), 8080)
        );
        assert_eq!(
            parse_host_port(" [2001:db8::1]:443 ", 80).unwrap(),
            ("2001:db8::1".into(), 443)
        );
        assert_eq!(
            parse_host_port("127.0.0.1:8080", 80).unwrap(),
            ("127.0.0.1".into(), 8080)
        );
        assert_eq!(
            parse_host_port("example.com", 443).unwrap(),
            ("example.com".into(), 443)
        );

        for invalid in [
            "",
            "   ",
            "[::1",
            "[]",
            "[]:80",
            "[not-an-ip]:80",
            "[example.com]",
            "[::1]extra",
            "[::1]:",
            "[::1]:0",
            "[::1]:+80",
            "::1",
            "::1:8080",
            "2001:db8::1",
            "example.com:80:90",
            "example.com:+80",
            "example.com:0",
            "example.com]",
            "foo bar:80",
            ":8080",
        ] {
            assert!(
                parse_host_port(invalid, 80).is_err(),
                "expected authority {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn parse_absolute_http_target_supports_ipv6() {
        let (target, origin) =
            parse_absolute_http_target("http://[::1]:8080/items?a=1#frag").unwrap();
        assert_eq!(
            target,
            TargetEndpoint {
                scheme: "http".into(),
                host: "::1".into(),
                port: 8080,
            }
        );
        assert_eq!(origin, "/items?a=1");

        let (target, origin) =
            parse_absolute_http_target("https://user:pass@[2001:db8::1]/api").unwrap();
        assert_eq!(
            target,
            TargetEndpoint {
                scheme: "https".into(),
                host: "2001:db8::1".into(),
                port: 443,
            }
        );
        assert_eq!(origin, "/api");

        assert!(parse_absolute_http_target("http://::1/bad").is_err());
    }

    #[test]
    fn rewrite_request_head_owned_zero_copy_fast_path_and_strip() {
        let clean = b"GET /api HTTP/1.1\r\nHost: example.com\r\nAccept: */*".to_vec();
        let orig_ptr = clean.as_ptr();
        let out = rewrite_request_head_owned(clean, None);
        assert_eq!(out.as_ptr(), orig_ptr, "clean head must avoid reallocation");

        let dirty = b"GET http://example.com/api HTTP/1.1\r\nProxy-Connection: keep-alive\r\nX-Keep: 1\nHost: example.com".to_vec();
        let rewritten = rewrite_request_head_owned(dirty, Some("/api"));
        assert_eq!(
            rewritten,
            b"GET /api HTTP/1.1\r\nX-Keep: 1\r\nHost: example.com"
        );
    }

    #[test]
    fn cached_upstream_tls_config_reuses_arc() {
        let a = cached_upstream_tls_config(false);
        let b = cached_upstream_tls_config(false);
        let c = cached_upstream_tls_config(true);
        let d = cached_upstream_tls_config(true);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&c, &d));
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[test]
    fn idempotent_retry_method_classification() {
        for m in ["GET", "get", "HEAD", "OPTIONS", "TRACE"] {
            assert!(is_idempotent_retry_method(m), "{m} should be retryable");
        }
        for m in ["POST", "PUT", "PATCH", "DELETE", "CONNECT", "CUSTOM"] {
            assert!(
                !is_idempotent_retry_method(m),
                "{m} must not be blindly retried after flush"
            );
        }
    }

    #[test]
    fn strip_proxy_authorization_and_expect_and_plugin_internal_token_matching() {
        let dirty = b"GET http://example.com/api HTTP/1.1\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\nX-FloatSuite-Plugin-Internal: spoof\r\nHost: example.com".to_vec();
        let rewritten = rewrite_request_head_owned(dirty, Some("/api"));
        assert_eq!(rewritten, b"GET /api HTTP/1.1\r\nHost: example.com");

        let tok = generate_plugin_internal_token();
        assert_eq!(tok.len(), 32);
        assert!(tok.bytes().all(|b| b.is_ascii_hexdigit()));

        let spoofed_head = b"GET / HTTP/1.1\r\nX-FloatSuite-Plugin-Internal: 1\r\nHost: a";
        assert!(has_plugin_internal_header(spoofed_head, &tok, false));
        assert!(!has_plugin_internal_header(spoofed_head, &tok, true));

        let valid_head = format!("GET / HTTP/1.1\r\nX-FloatSuite-Plugin-Internal: {tok}\r\nHost: a");
        assert!(has_plugin_internal_header(valid_head.as_bytes(), &tok, true));

        let expect_head = b"POST /up HTTP/1.1\r\nHost: a\r\nExpect: 100-Continue\r\nContent-Length: 5";
        assert!(has_expect_100_continue(expect_head));
        let no_expect_head = b"POST /up HTTP/1.1\r\nHost: a\r\nContent-Length: 5";
        assert!(!has_expect_100_continue(no_expect_head));
    }

    #[test]
    fn build_browser_relay_response_wire_preserves_head_content_length_and_sanitizes_status_text() {
        // 1) HEAD without Content-Encoding preserves upstream Content-Length instead of forcing 0.
        let head_resp = BrowserRelayResponse {
            status: 200,
            status_text: "OK\r\nX-Injected: evil".to_owned(),
            headers: vec![
                ("Content-Type".to_owned(), "application/octet-stream".to_owned()),
                ("Content-Length".to_owned(), "1048576".to_owned()),
            ],
            body: Vec::new(),
            elapsed_ms: 4,
            transport_label: "browser-tunnel-cdp",
        };
        let wire = build_browser_relay_response_wire("HEAD", &head_resp, true);
        let text = String::from_utf8(wire).expect("utf8");
        let first_line = text.split("\r\n").next().unwrap_or("");
        assert_eq!(first_line, "HTTP/1.1 200 OK  X-Injected: evil");
        assert!(
            !text.contains("\r\nX-Injected:"),
            "CRLF in status_text must never inject a header line: {text:?}"
        );
        assert!(
            text.contains("\r\nContent-Length: 1048576\r\n"),
            "HEAD must preserve upstream Content-Length: {text:?}"
        );
        assert!(
            !text.contains("\r\nContent-Length: 0\r\n"),
            "HEAD must not overwrite Content-Length with 0: {text:?}"
        );
        assert!(text.ends_with("\r\n\r\n"));

        // 2) HEAD with Content-Encoding: gzip strips compressed Content-Length & Content-Encoding
        //    and still omits synthetic Content-Length: 0.
        let head_gzip = BrowserRelayResponse {
            status: 200,
            status_text: "\r\n  ".to_owned(),
            headers: vec![
                ("Content-Encoding".to_owned(), "gzip".to_owned()),
                ("Content-Length".to_owned(), "512".to_owned()),
            ],
            body: Vec::new(),
            elapsed_ms: 2,
            transport_label: "browser-tunnel-cdp",
        };
        let wire_gzip = String::from_utf8(build_browser_relay_response_wire("HEAD", &head_gzip, false)).unwrap();
        assert!(wire_gzip.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(!wire_gzip.to_ascii_lowercase().contains("content-encoding:"));
        assert!(!wire_gzip.to_ascii_lowercase().contains("content-length:"));

        // 3) GET still emits exact body Content-Length and strips upstream Content-Length.
        let get_resp = BrowserRelayResponse {
            status: 200,
            status_text: "OK".to_owned(),
            headers: vec![("Content-Length".to_owned(), "9999".to_owned())],
            body: b"hello".to_vec(),
            elapsed_ms: 1,
            transport_label: "browser-tunnel-cdp",
        };
        let wire_get = String::from_utf8(build_browser_relay_response_wire("GET", &get_resp, false)).unwrap();
        assert!(wire_get.contains("\r\nContent-Length: 5\r\n"));
        assert!(!wire_get.contains("\r\nContent-Length: 9999\r\n"));
        assert!(wire_get.ends_with("\r\n\r\nhello"));
    }

    #[tokio::test]
    async fn upstream_pool_reuses_healthy_sockets_enforces_version_and_discards_dead() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let target = TargetEndpoint {
            scheme: "http".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
        };
        let pool = UpstreamPool::new();

        // Establish a live loopback TCP pair.
        let (client_res, server_res) = tokio::join!(
            TcpStream::connect(("127.0.0.1", port)),
            listener.accept()
        );
        let client = client_res.expect("connect");
        let (server_sock, _) = server_res.expect("accept");
        pool.put(UpstreamConn {
            target: target.clone(),
            rules_version: 7,
            reader: BufReader::with_capacity(IO_BUF_BYTES, ProxyStream::Plain(client)),
        });

        // Wrong rules_version misses.
        assert!(pool.take(&target, 8).is_none());
        // Matching target + rules_version hits.
        let reused = pool.take(&target, 7).expect("pool hit");
        assert_eq!(reused.rules_version, 7);
        assert!(pool.take(&target, 7).is_none());

        // Put back, then close peer so live probe rejects the dead socket.
        pool.put(reused);
        drop(server_sock);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            pool.take(&target, 7).is_none(),
            "dead pooled socket must be discarded on take"
        );
    }

    #[tokio::test]
    async fn write_two_slices_all_writes_head_and_body_without_concatenation() {
        let mut sink = Vec::new();
        write_two_slices_all(&mut sink, b"HTTP/1.1 200 OK\r\n\r\n", b"payload-bytes")
            .await
            .expect("write");
        assert_eq!(sink, b"HTTP/1.1 200 OK\r\n\r\npayload-bytes");
    }

    #[test]
    fn response_mr_helpers_split_header_vs_body_and_handle_large_bodies() {
        use floatsuite_core::proxy_rules::MatchReplaceRule;
        let mut rules = ProxyRuntimeRules::default();
        rules.match_replace.push(MatchReplaceRule {
            enabled: true,
            scope: MatchReplaceScope::ResponseHeader,
            match_pattern: String::new(),
            replace: "X-Streamed: yes".to_owned(),
            case_sensitive: false,
            comment: String::new(),
        });
        assert!(has_response_header_mr(&rules));
        assert!(!has_response_body_mr(&rules));

        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 4";
        let (new_head, _) = run_response_mr(&rules, head, &[], None, false).expect("header mr");
        assert!(
            String::from_utf8_lossy(&new_head).contains("X-Streamed: yes"),
            "header-only M&R must inject header without reading body"
        );

        rules.match_replace.push(MatchReplaceRule {
            enabled: true,
            scope: MatchReplaceScope::ResponseBody,
            match_pattern: "NEEDLE".to_owned(),
            replace: "FOUND".to_owned(),
            case_sensitive: true,
            comment: String::new(),
        });
        assert!(has_response_body_mr(&rules));
        let large_body = format!("{}NEEDLE", "a".repeat(RESPONSE_MR_OFFLOAD_THRESHOLD));
        let (_, new_body) =
            run_response_mr(&rules, head, large_body.as_bytes(), None, true).expect("body mr");
        assert!(new_body.ends_with(b"FOUND"));
    }

    #[tokio::test]
    async fn scan_request_head_flags_and_write_three_slices_match_semantics() {
        let head = b"POST /api HTTP/1.1\r\nHost: example.com\r\nExpect: 100-continue\r\nX-FloatSuite-Browser: xhr\r\nX-FloatSuite-Plugin-Internal: tok123\r\nProxy-Connection: keep-alive";
        let flags = scan_request_head_flags(head, "tok123", true, true, true);
        assert!(flags.is_plugin_internal);
        assert_eq!(flags.browser_relay, Some(Some(BrowserRelayTransport::Xhr)));
        assert!(flags.has_expect_100_continue);
        assert!(flags.needs_rewrite);

        // Clean HTTPS request needs no rewrite and sets no flags.
        let clean = b"GET /ok HTTP/1.1\r\nHost: example.com\r\nAccept: */*";
        let clean_flags = scan_request_head_flags(clean, "tok123", true, true, true);
        assert!(!clean_flags.is_plugin_internal);
        assert_eq!(clean_flags.browser_relay, None);
        assert!(!clean_flags.has_expect_100_continue);
        assert!(!clean_flags.needs_rewrite);

        let mut sink = Vec::new();
        write_three_slices_all(&mut sink, b"5\r\n", b"hello", b"\r\n")
            .await
            .expect("write_three_slices_all");
        assert_eq!(sink, b"5\r\nhello\r\n");
    }
}
