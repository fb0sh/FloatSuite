//! Pure-Rust Chrome DevTools Protocol (CDP) WebSocket client & managed `moli serve` runtime
//! powering FloatSuite's **Browser Console** (`console.browser`), Repeater/Fuzzer browser-context
//! sending, AI Agent `browser_console_*` tools, and Plugin SDK `floatsuite.browser.session()`.
//!
//! Design invariants:
//! - Strictly loopback-oriented (`127.0.0.1` / `localhost`) for local Chrome/Edge & `moli serve`
//!   debugging endpoints.
//! - Zero external WebSocket crate dependencies: implements clean RFC 6455 framing over
//!   `tokio::net::TcpStream`.
//! - Safe JS value serialization & output capping (`256 KiB`) so evaluating `window` or circular
//!   DOM trees never crashes CDP or blows LLM context limits.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha1::{Digest as _, Sha1};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::browser::normalize_proxy_url_for_browser;
use crate::http_wire::{
    MAX_CHUNK_SIZE_LINE_BYTES, MAX_HEADER_BYTES, chunk_size_line_too_large,
    consume_chunk_terminator, parse_chunk_size, read_line_crlf_capped,
};

const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_EVAL_OUTPUT_CHARS: usize = 256 * 1024;
static MOLI_SERVE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Allocates an ephemeral free TCP port on `127.0.0.1`.
pub fn pick_free_loopback_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("分配本地 CDP 端口失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("获取本地 CDP 端口失败: {e}"))?
        .port();
    Ok(port)
}

/// One discoverable browser page/tab returned by CDP `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub target_type: String,
    pub ws_debugger_url: String,
}

/// Captured `console.log` / `warn` / `error` line emitted during CDP execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpConsoleLog {
    pub level: String,
    pub text: String,
}

/// Captured browser dialog (`alert` / `confirm` / `prompt` / `beforeunload`) during navigation/eval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpDialogEvent {
    pub dialog_type: String,
    pub message: String,
}

/// Result of executing JavaScript in a browser page context via CDP `Runtime.evaluate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpEvalResult {
    pub ok: bool,
    pub value_json: Option<JsonValue>,
    pub value_text: String,
    pub value_type: String,
    pub console_logs: Vec<CdpConsoleLog>,
    pub dialogs: Vec<CdpDialogEvent>,
    pub exception: Option<String>,
    pub elapsed_ms: u64,
}

/// Result of navigating a browser target via CDP `Page.navigate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpNavigateResult {
    pub ok: bool,
    pub url: String,
    pub title: String,
    pub console_logs: Vec<CdpConsoleLog>,
    pub dialogs: Vec<CdpDialogEvent>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// In-page JavaScript HTTP engine used by [`cdp_fetch_in_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CdpHttpTransport {
    /// Uses `window.fetch(..., { credentials: "include" })`.
    #[default]
    Fetch,
    /// Uses `new XMLHttpRequest()` with `withCredentials = true` so site hooks on
    /// `XMLHttpRequest.prototype.open/send` (e.g. Axios / jQuery / dynamic WAF token injectors)
    /// are triggered faithfully.
    Xhr,
}

/// HTTP request translated into an in-page `fetch` or `XMLHttpRequest` call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CdpHttpFetchSpec {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub body_base64: Option<String>,
    #[serde(default)]
    pub transport: CdpHttpTransport,
}

/// Result of executing an HTTP request inside the browser page context via `fetch()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpHttpFetchResult {
    pub ok: bool,
    pub status: u16,
    pub status_text: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub body_base64: Option<String>,
    pub skipped_headers: Vec<String>,
    pub console_logs: Vec<CdpConsoleLog>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// Result of probing one URL in a temporary CDP page for DOM-XSS dialogs & runtime exceptions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpDomProbeResult {
    pub ok: bool,
    pub final_url: String,
    pub title: String,
    pub dialogs: Vec<CdpDialogEvent>,
    pub exceptions: Vec<String>,
    pub console_logs: Vec<CdpConsoleLog>,
    pub html_len: usize,
    pub text_preview: String,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// Kind of a live JavaScript runtime completion candidate returned by CDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CdpCompletionKind {
    Function,
    Object,
    Property,
    Keyword,
    CommandApi,
}

/// One Chrome DevTools-style autocomplete entry discovered from the live browser V8 runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpCompletionItem {
    pub label: String,
    pub kind: CdpCompletionKind,
    /// Short type/class hint displayed on the right (e.g. `HTMLDocument`, `Storage`, `ƒ()`, `getter`).
    pub detail: String,
    /// `true` when it is an own property directly on the target object (ranked above inherited).
    pub is_own: bool,
}

/// Managed `moli serve` child process bound strictly to `127.0.0.1:<port>`.
pub struct ManagedMoliServer {
    child: Child,
    http_endpoint: String,
    profile_dir: PathBuf,
}

impl ManagedMoliServer {
    /// Spawns `moli serve --host 127.0.0.1 --port <port>` and waits until CDP responds.
    pub async fn start(
        moli_path: &Path,
        proxy_addr: Option<&str>,
        layout: bool,
        startup_timeout: Duration,
    ) -> Result<Self, String> {
        let port = pick_free_loopback_port()?;
        let seq = MOLI_SERVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let profile_dir = std::env::temp_dir().join(format!(
            "floatsuite-moli-serve-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&profile_dir)
            .map_err(|e| format!("创建 Moli 服务临时目录失败: {e}"))?;

        let mut cmd = Command::new(moli_path);
        cmd.arg("serve")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--profile-dir")
            .arg(&profile_dir);
        if layout {
            cmd.arg("--layout");
        }
        if let Some(proxy_url) = proxy_addr.and_then(normalize_proxy_url_for_browser) {
            cmd.arg("--http-proxy")
                .arg(proxy_url)
                .arg("--insecure-disable-tls-host-verification");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 moli serve 失败: {e}"))?;
        let http_endpoint = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + startup_timeout;

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let _ = fs::remove_dir_all(&profile_dir);
                return Err(format!("moli serve 提前退出 (exit={:?})", status.code()));
            }
            if cdp_get_version(&http_endpoint, Duration::from_millis(600))
                .await
                .is_ok()
            {
                // Ensure at least one page target exists so Console can immediately attach.
                if let Ok(targets) = cdp_list_targets(&http_endpoint, Duration::from_secs(2)).await
                    && targets.is_empty()
                {
                    let _ =
                        cdp_create_target(&http_endpoint, "about:blank", Duration::from_secs(2))
                            .await;
                }
                return Ok(Self {
                    child,
                    http_endpoint,
                    profile_dir,
                });
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&profile_dir);
                return Err("等待 moli serve 启动 CDP 端口超时".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    pub fn http_endpoint(&self) -> &str {
        &self.http_endpoint
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

impl Drop for ManagedMoliServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn is_loopback_cdp_host(host: &str) -> bool {
    let h = host.trim();
    h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Validates that a CDP HTTP/WebSocket endpoint URL uses `http://` or `ws://` and targets
/// a local loopback host (`localhost` or an [`IpAddr::is_loopback`] address).
pub fn validate_local_cdp_url(raw: &str) -> Result<(), String> {
    parse_local_http_or_ws_url(raw).map(|_| ())
}

fn parse_local_http_or_ws_url(raw: &str) -> Result<(String, u16, String), String> {
    let trimmed = raw.trim();
    if trimmed.contains('\r') || trimmed.contains('\n') {
        return Err("CDP 端点不能包含换行符".to_owned());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("ws://"))
        .ok_or_else(|| format!("CDP 端点仅支持本地 http:// 或 ws:// 地址: {trimmed}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| format!("无效 IPv6 地址: {authority}"))?;
        let h = &authority[1..end];
        let after = &authority[end + 1..];
        let p = if after.is_empty() {
            9222
        } else if let Some(p_str) = after.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("无效 CDP 端口: {authority}"))?
        } else {
            return Err(format!("无效 IPv6 地址: {authority}"));
        };
        (h.to_owned(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':')
        && let Ok(p) = p_str.parse::<u16>()
    {
        (h.to_owned(), p)
    } else {
        (authority.to_owned(), 9222)
    };
    if host.is_empty() {
        return Err(format!("CDP 端点缺少主机名: {trimmed}"));
    }
    if !is_loopback_cdp_host(&host) {
        return Err(format!(
            "CDP 端点仅允许本地回环地址 (localhost / 127.0.0.1 / ::1)，已拒绝: {host}"
        ));
    }
    Ok((host, port, path.to_owned()))
}

async fn cdp_http_request(
    method: &str,
    http_endpoint: &str,
    path: &str,
    timeout: Duration,
) -> Result<String, String> {
    let base = http_endpoint.trim().trim_end_matches('/');
    let full = format!("{base}{path}");
    let (host, port, req_path) = parse_local_http_or_ws_url(&full)?;
    let fut = async {
        let stream = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| format!("无法连接 CDP 端点 {host}:{port}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let (rh, mut wh) = tokio::io::split(stream);
        let mut reader = BufReader::new(rh);

        let host_hdr = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let req = format!(
            "{method} {req_path} HTTP/1.1\r\nHost: {host_hdr}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        wh.write_all(req.as_bytes())
            .await
            .map_err(|e| format!("发送 CDP HTTP 请求失败: {e}"))?;
        wh.flush()
            .await
            .map_err(|e| format!("刷新 CDP HTTP 请求失败: {e}"))?;

        // Read HTTP response headers line-by-line (Chromium's DevTools HTTP server often keeps
        // HTTP/1.1 connections alive even when `Connection: close` is sent, so we MUST NOT wait
        // for EOF via `read_to_end` when `Content-Length` or `Transfer-Encoding: chunked` is set).
        let mut status_line = String::new();
        let n = reader
            .read_line(&mut status_line)
            .await
            .map_err(|e| format!("读取 CDP HTTP 状态行失败: {e}"))?;
        if n == 0 {
            return Err("CDP HTTP 响应为空（连接已关闭）".to_owned());
        }
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);

        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
        let mut header_count = 0usize;
        loop {
            let mut line = String::new();
            let read_n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("读取 CDP HTTP 响应头失败: {e}"))?;
            if read_n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            header_count += 1;
            if header_count > 128 {
                return Err("CDP HTTP 响应头过多".to_owned());
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("content-length") {
                    if let Ok(len) = val.parse::<usize>() {
                        content_length = Some(len);
                    }
                } else if key.eq_ignore_ascii_case("transfer-encoding")
                    && val.to_ascii_lowercase().contains("chunked")
                {
                    is_chunked = true;
                }
            }
        }

        let body = if is_chunked {
            read_chunked_body(&mut reader).await?
        } else if let Some(len) = content_length {
            if len > 16 * 1024 * 1024 {
                return Err(format!("CDP HTTP 响应体过大 ({len} B)"));
            }
            let mut buf = vec![0u8; len];
            if len > 0 {
                reader
                    .read_exact(&mut buf)
                    .await
                    .map_err(|e| format!("读取 CDP HTTP 响应体失败: {e}"))?;
            }
            buf
        } else if matches!(status, 204 | 304) {
            Vec::new()
        } else {
            const MAX_CDP_HTTP_BODY: usize = 16 * 1024 * 1024;
            let mut buf = Vec::with_capacity(4096);
            reader
                .take((MAX_CDP_HTTP_BODY as u64) + 1)
                .read_to_end(&mut buf)
                .await
                .map_err(|e| format!("读取 CDP HTTP 响应失败: {e}"))?;
            if buf.len() > MAX_CDP_HTTP_BODY {
                return Err("CDP HTTP 响应体超过 16 MiB 上限".to_owned());
            }
            buf
        };

        let body_text = String::from_utf8_lossy(&body).into_owned();
        if !(200..300).contains(&status) {
            return Err(format!("CDP HTTP {status}: {}", body_text.trim()));
        }
        Ok(body_text)
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("CDP 请求超时 ({}ms)", timeout.as_millis()))?
}

async fn read_chunked_body<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let size_line =
            read_line_crlf_capped(reader, MAX_CHUNK_SIZE_LINE_BYTES, chunk_size_line_too_large)
                .await
                .map_err(|e| format!("读取 CDP chunked 长度失败: {e}"))?;
        let len = parse_chunk_size(&size_line)
            .map_err(|e| format!("无效的 CDP chunked 长度: {e}"))?;
        if len == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let cap = MAX_HEADER_BYTES.saturating_sub(trailer_bytes);
                match read_line_crlf_capped(
                    reader,
                    cap,
                    crate::http_wire::WireError::HeaderTooLarge,
                )
                .await
                {
                    Ok(line) if line.is_empty() => break,
                    Ok(line) => {
                        trailer_bytes = trailer_bytes.saturating_add(line.len() + 2);
                        if trailer_bytes > MAX_HEADER_BYTES {
                            return Err("CDP chunked 尾部响应头过大".to_owned());
                        }
                    }
                    Err(crate::http_wire::WireError::HeaderTooLarge(_)) => {
                        return Err("CDP chunked 尾部响应头过大".to_owned());
                    }
                    Err(crate::http_wire::WireError::UnexpectedEof) => break,
                    Err(e) => return Err(format!("读取 CDP chunked 尾部失败: {e}")),
                }
            }
            break;
        }
        if out.len().saturating_add(len) > 16 * 1024 * 1024 {
            return Err("CDP chunked 响应体超过 16 MiB 上限".to_owned());
        }
        let start = out.len();
        out.resize(start + len, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .map_err(|e| format!("读取 CDP chunked 数据失败: {e}"))?;
        consume_chunk_terminator(reader)
            .await
            .map_err(|e| format!("CDP chunked 分隔符无效: {e}"))?;
    }
    Ok(out)
}

/// Fetches `/json/version` metadata from a CDP HTTP endpoint (e.g. `http://127.0.0.1:9222`).
pub async fn cdp_get_version(
    http_endpoint: &str,
    timeout: Duration,
) -> Result<JsonValue, String> {
    let text = cdp_http_request("GET", http_endpoint, "/json/version", timeout).await?;
    serde_json::from_str(&text).map_err(|e| format!("解析 /json/version 失败: {e}"))
}

/// Lists all open `page` targets (tabs) on a CDP HTTP endpoint.
pub async fn cdp_list_targets(
    http_endpoint: &str,
    timeout: Duration,
) -> Result<Vec<CdpTarget>, String> {
    let text = cdp_http_request("GET", http_endpoint, "/json/list", timeout).await?;
    let arr: Vec<JsonValue> =
        serde_json::from_str(&text).map_err(|e| format!("解析 /json/list 失败: {e}"))?;
    let mut out = Vec::new();
    for item in arr {
        let target_type = item
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or("page")
            .to_owned();
        if target_type != "page" {
            continue;
        }
        let Some(ws) = item
            .get("webSocketDebuggerUrl")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let title = item
            .get("title")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let url = item
            .get("url")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(CdpTarget {
            id,
            title,
            url,
            target_type,
            ws_debugger_url: ws.to_owned(),
        });
    }
    Ok(out)
}

/// Opens a new browser tab via CDP `/json/new` (tries `PUT` first per modern Chrome, falls back to `GET`).
pub async fn cdp_create_target(
    http_endpoint: &str,
    url: &str,
    timeout: Duration,
) -> Result<CdpTarget, String> {
    let encoded: String = url
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' | b'/' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    let path = format!("/json/new?{encoded}");
    let text = match cdp_http_request("PUT", http_endpoint, &path, timeout).await {
        Ok(t) => t,
        Err(_) => cdp_http_request("GET", http_endpoint, &path, timeout).await?,
    };
    let item: JsonValue =
        serde_json::from_str(&text).map_err(|e| format!("解析 /json/new 失败: {e}"))?;
    let ws = item
        .get("webSocketDebuggerUrl")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "CDP /json/new 未返回 webSocketDebuggerUrl".to_owned())?
        .to_owned();
    Ok(CdpTarget {
        id: item
            .get("id")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned(),
        title: item
            .get("title")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned(),
        url: item
            .get("url")
            .and_then(JsonValue::as_str)
            .unwrap_or(url)
            .to_owned(),
        target_type: "page".to_owned(),
        ws_debugger_url: ws,
    })
}

/// Closes a browser target via CDP `/json/close/<id>`.
pub async fn cdp_close_target(http_endpoint: &str, target_id: &str, timeout: Duration) {
    let path = format!("/json/close/{target_id}");
    let _ = cdp_http_request("GET", http_endpoint, &path, timeout).await;
}

/// Minimal pure-Rust RFC 6455 WebSocket client for loopback CDP JSON-RPC sessions.
struct CdpWsConn {
    reader: BufReader<tokio::io::ReadHalf<TcpStream>>,
    writer: tokio::io::WriteHalf<TcpStream>,
    next_id: u64,
}

impl CdpWsConn {
    async fn connect(ws_url: &str, timeout: Duration) -> Result<Self, String> {
        let (host, port, path) = parse_local_http_or_ws_url(ws_url)?;
        let fut = async {
            let stream = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| format!("连接 CDP WebSocket {host}:{port} 失败: {e}"))?;
            let _ = stream.set_nodelay(true);
            let (rh, mut wh) = tokio::io::split(stream);
            let mut reader = BufReader::new(rh);

            let mut key_raw = [0u8; 16];
            rand::rng().fill_bytes(&mut key_raw);
            let ws_key = B64_STD.encode(key_raw);

            let host_hdr = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: {host_hdr}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            wh.write_all(req.as_bytes())
                .await
                .map_err(|e| format!("发送 WebSocket 握手失败: {e}"))?;
            wh.flush()
                .await
                .map_err(|e| format!("刷新 WebSocket 握手失败: {e}"))?;

            let mut head_lines = Vec::new();
            loop {
                let mut line = String::new();
                let n = reader
                    .read_line(&mut line)
                    .await
                    .map_err(|e| format!("读取 WebSocket 握手响应失败: {e}"))?;
                if n == 0 {
                    return Err("CDP WebSocket 握手时连接意外关闭".to_owned());
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                head_lines.push(line);
                if head_lines.len() > 128 {
                    return Err("WebSocket 握手响应头过多".to_owned());
                }
            }
            let status_line = head_lines.first().map(String::as_str).unwrap_or("");
            if !status_line.contains(" 101 ") {
                return Err(format!("CDP WebSocket 握手失败: {}", status_line.trim()));
            }
            let mut expected_hasher = Sha1::new();
            expected_hasher.update(ws_key.as_bytes());
            expected_hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            let expected_accept = B64_STD.encode(expected_hasher.finalize());
            let got_accept = head_lines.iter().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-accept")
                    .then(|| v.trim().to_owned())
            });
            if got_accept.as_deref() != Some(expected_accept.as_str()) {
                return Err("CDP WebSocket Sec-WebSocket-Accept 校验不匹配".to_owned());
            }

            Ok(Self {
                reader,
                writer: wh,
                next_id: 1,
            })
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| "连接 CDP WebSocket 超时".to_owned())?
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0F)); // FIN=1
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65_535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mut mask = [0u8; 4];
        rand::rng().fill_bytes(&mut mask);
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.writer
            .write_all(&frame)
            .await
            .map_err(|e| format!("写入 CDP WebSocket 帧失败: {e}"))?;
        self.writer
            .flush()
            .await
            .map_err(|e| format!("刷新 CDP WebSocket 帧失败: {e}"))?;
        Ok(())
    }

    async fn read_text_message(&mut self, deadline: Instant) -> Result<String, String> {
        let mut assembled = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("CDP 命令执行超时".to_owned());
            }
            let mut hdr = [0u8; 2];
            tokio::time::timeout(rem, self.reader.read_exact(&mut hdr))
                .await
                .map_err(|_| "CDP 命令执行超时".to_owned())?
                .map_err(|e| format!("读取 CDP 帧头失败: {e}"))?;

            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                tokio::time::timeout(rem, self.reader.read_exact(&mut ext))
                    .await
                    .map_err(|_| "CDP 帧长度读取超时".to_owned())?
                    .map_err(|e| format!("读取 CDP 扩展长度失败: {e}"))?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                tokio::time::timeout(rem, self.reader.read_exact(&mut ext))
                    .await
                    .map_err(|_| "CDP 帧长度读取超时".to_owned())?
                    .map_err(|e| format!("读取 CDP 64 位长度失败: {e}"))?;
                len = u64::from_be_bytes(ext) as usize;
            }
            if assembled.len().saturating_add(len) > MAX_WS_FRAME_BYTES {
                return Err("CDP 响应帧超过 16 MiB 限制".to_owned());
            }
            let mut mask = [0u8; 4];
            if masked {
                tokio::time::timeout(rem, self.reader.read_exact(&mut mask))
                    .await
                    .map_err(|_| "CDP 掩码读取超时".to_owned())?
                    .map_err(|e| format!("读取 CDP 掩码失败: {e}"))?;
            }
            let mut payload = vec![0u8; len];
            if len > 0 {
                tokio::time::timeout(rem, self.reader.read_exact(&mut payload))
                    .await
                    .map_err(|_| "CDP 数据读取超时".to_owned())?
                    .map_err(|e| format!("读取 CDP 载荷失败: {e}"))?;
            }
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }

            match opcode {
                0x8 => return Err("CDP 连接已被浏览器关闭".to_owned()),
                0x9 => {
                    // Ping -> Pong
                    let _ = self.write_frame(0xA, &payload).await;
                }
                0xA => {} // Pong
                0x0..=0x2 => {
                    if assembled.is_empty() {
                        if fin {
                            return Ok(match String::from_utf8(payload) {
                                Ok(s) => s,
                                Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
                            });
                        }
                        assembled = payload;
                    } else {
                        assembled.extend_from_slice(&payload);
                        if fin {
                            return Ok(match String::from_utf8(assembled) {
                                Ok(s) => s,
                                Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    async fn dismiss_js_dialog(&mut self) {
        let dismiss_id = self.next_id;
        self.next_id += 1;
        let dismiss_msg = json!({
            "id": dismiss_id,
            "method": "Page.handleJavaScriptDialog",
            "params": { "accept": false },
        });
        if let Ok(bytes) = serde_json::to_vec(&dismiss_msg) {
            let _ = self.write_frame(0x1, &bytes).await;
        }
    }

    async fn send_command_with_events<F>(
        &mut self,
        method: &str,
        params: JsonValue,
        deadline: Instant,
        mut on_event: F,
    ) -> Result<JsonValue, String>
    where
        F: FnMut(&str, &JsonValue),
    {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let raw = serde_json::to_vec(&msg).map_err(|e| format!("序列化 CDP 命令失败: {e}"))?;
        self.write_frame(0x1, &raw).await?;

        loop {
            let text = self.read_text_message(deadline).await?;
            let Ok(doc) = serde_json::from_str::<JsonValue>(&text) else {
                continue;
            };
            if let Some(resp_id) = doc.get("id").and_then(JsonValue::as_u64) {
                if resp_id == id {
                    if let Some(err) = doc.get("error") {
                        let emsg = err
                            .get("message")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("CDP error");
                        return Err(format!("CDP {method}: {emsg}"));
                    }
                    return Ok(doc.get("result").cloned().unwrap_or(JsonValue::Null));
                }
                continue;
            }
            if let Some(ev_method) = doc.get("method").and_then(JsonValue::as_str) {
                let ev_params = doc.get("params").unwrap_or(&JsonValue::Null);
                if ev_method == "Page.javascriptDialogOpening" {
                    // Auto-dismiss modal alert/confirm/prompt so headless/Fuzz sessions never hang.
                    self.dismiss_js_dialog().await;
                }
                on_event(ev_method, ev_params);
            }
        }
    }
}

fn format_cdp_remote_object(obj: &JsonValue) -> String {
    if let Some(v) = obj.get("value") {
        if let Some(s) = v.as_str() {
            return s.to_owned();
        }
        return v.to_string();
    }
    if let Some(preview) = obj.get("preview")
        && let Some(props) = preview.get("properties").and_then(JsonValue::as_array)
        && !props.is_empty()
    {
        let header = obj
            .get("className")
            .or_else(|| preview.get("description"))
            .or_else(|| obj.get("description"))
            .and_then(JsonValue::as_str)
            .unwrap_or("Object");
        let is_array = preview.get("subtype").and_then(JsonValue::as_str) == Some("array");
        let mut parts = Vec::with_capacity(props.len());
        for p in props {
            let name = p.get("name").and_then(JsonValue::as_str).unwrap_or("");
            let ptype = p.get("type").and_then(JsonValue::as_str).unwrap_or("");
            let val = p
                .get("value")
                .and_then(JsonValue::as_str)
                .map(|s| {
                    if ptype == "string" {
                        format!("{s:?}")
                    } else {
                        s.to_owned()
                    }
                })
                .unwrap_or_else(|| ptype.to_owned());
            if is_array {
                parts.push(val);
            } else {
                parts.push(format!("{name}: {val}"));
            }
        }
        let overflow = preview
            .get("overflow")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if overflow {
            parts.push("…".to_owned());
        }
        return if is_array {
            format!("{header} [{}]", parts.join(", "))
        } else {
            format!("{header} {{ {} }}", parts.join(", "))
        };
    }
    if let Some(desc) = obj.get("description").and_then(JsonValue::as_str) {
        return desc.to_owned();
    }
    if let Some(unser) = obj.get("unserializableValue").and_then(JsonValue::as_str) {
        return unser.to_owned();
    }
    obj.get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or("undefined")
        .to_owned()
}

fn collect_cdp_event(
    method: &str,
    params: &JsonValue,
    console_logs: &mut Vec<CdpConsoleLog>,
    dialogs: &mut Vec<CdpDialogEvent>,
    exceptions: Option<&mut Vec<String>>,
) {
    match method {
        "Runtime.consoleAPICalled" => {
            let level = params
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or("log")
                .to_owned();
            let text = params
                .get("args")
                .and_then(JsonValue::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(format_cdp_remote_object)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            if console_logs.len() < 100 {
                console_logs.push(CdpConsoleLog { level, text });
            }
        }
        "Page.javascriptDialogOpening" => {
            let dialog_type = params
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or("alert")
                .to_owned();
            let message = params
                .get("message")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            if dialogs.len() < 32 {
                dialogs.push(CdpDialogEvent {
                    dialog_type,
                    message,
                });
            }
        }
        "Runtime.exceptionThrown" => {
            if let Some(ex_list) = exceptions {
                let msg = params
                    .get("exceptionDetails")
                    .map(format_exception_details)
                    .unwrap_or_else(|| "Uncaught JS exception".to_owned());
                if ex_list.len() < 32 {
                    ex_list.push(msg);
                }
            }
        }
        _ => {}
    }
}

fn format_exception_details(details: &JsonValue) -> String {
    if let Some(desc) = details
        .get("exception")
        .and_then(|e| e.get("description").and_then(JsonValue::as_str))
        .filter(|s| !s.is_empty())
    {
        return desc.to_owned();
    }
    details
        .get("text")
        .and_then(JsonValue::as_str)
        .unwrap_or("JavaScript execution error")
        .to_owned()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_owned();
    }
    match s.char_indices().nth(max_chars) {
        None => s.to_owned(),
        Some((byte_idx, _)) => {
            const SUFFIX: &str = "\n...[truncated]";
            let mut out = String::with_capacity(byte_idx + SUFFIX.len());
            out.push_str(&s[..byte_idx]);
            out.push_str(SUFFIX);
            out
        }
    }
}

/// Returns `true` if `name` is a valid JavaScript dot-access identifier.
fn is_valid_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Parses a CDP `Runtime.getProperties` result payload into sorted, deduplicated
/// [`CdpCompletionItem`] candidates (matching Chrome DevTools Console's live completion behavior).
pub fn parse_cdp_get_properties_response(res: &JsonValue) -> Vec<CdpCompletionItem> {
    let Some(props) = res.get("result").and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    let mut by_name: HashMap<String, CdpCompletionItem> = HashMap::with_capacity(props.len());
    for prop in props {
        let Some(name) = prop.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        if !is_valid_js_identifier(name) {
            continue;
        }
        let is_own = prop
            .get("isOwn")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let (kind, detail) = if let Some(val) = prop.get("value") {
            let vtype = val
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or("undefined");
            let subtype = val.get("subtype").and_then(JsonValue::as_str).unwrap_or("");
            let class_name = val.get("className").and_then(JsonValue::as_str).unwrap_or("");
            match vtype {
                "function" => (CdpCompletionKind::Function, "ƒ()".to_owned()),
                "object" if subtype == "null" => (CdpCompletionKind::Property, "null".to_owned()),
                "object" => {
                    let hint = if !class_name.is_empty() {
                        class_name.to_owned()
                    } else if !subtype.is_empty() {
                        subtype.to_owned()
                    } else {
                        "Object".to_owned()
                    };
                    (CdpCompletionKind::Object, hint)
                }
                other => (CdpCompletionKind::Property, other.to_owned()),
            }
        } else if prop.get("get").is_some() {
            (CdpCompletionKind::Property, "getter".to_owned())
        } else {
            (CdpCompletionKind::Property, "prop".to_owned())
        };

        let replace = match by_name.get(name) {
            None => true,
            Some(existing) => is_own && !existing.is_own,
        };
        if replace {
            by_name.insert(
                name.to_owned(),
                CdpCompletionItem {
                    label: name.to_owned(),
                    kind,
                    detail,
                    is_own,
                },
            );
        }
    }

    let mut items: Vec<CdpCompletionItem> = by_name.into_values().collect();
    items.sort_by(|a, b| {
        let a_priv = a.label.starts_with('_');
        let b_priv = b.label.starts_with('_');
        a_priv
            .cmp(&b_priv)
            .then_with(|| b.is_own.cmp(&a.is_own))
            .then_with(|| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()))
            .then_with(|| a.label.cmp(&b.label))
    });
    if items.len() > 800 {
        items.truncate(800);
    }
    items
}

/// Queries live JavaScript properties of `receiver_expr` (or `globalThis` when empty) inside the
/// target browser tab using Chrome DevTools' exact side-effect-free protocol:
/// `Runtime.evaluate(throwOnSideEffect: true)` -> `Runtime.getProperties` -> `Runtime.releaseObjectGroup`.
pub async fn cdp_complete_properties(
    ws_url: &str,
    receiver_expr: &str,
    timeout: Duration,
) -> Result<Vec<CdpCompletionItem>, String> {
    let deadline = Instant::now() + timeout;
    let mut conn = CdpWsConn::connect(ws_url, timeout.min(Duration::from_millis(1000))).await?;
    let expr = {
        let t = receiver_expr.trim();
        if t.is_empty() { "globalThis" } else { t }
    };

    let eval_res = conn
        .send_command_with_events(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "objectGroup": "floatsuite_complete",
                "includeCommandLineAPI": true,
                "silent": true,
                "returnByValue": false,
                "generatePreview": false,
                "throwOnSideEffect": true,
            }),
            deadline,
            |_, _| {},
        )
        .await?;

    if eval_res.get("exceptionDetails").is_some() {
        return Ok(Vec::new());
    }

    let remote = eval_res.get("result").unwrap_or(&JsonValue::Null);
    let mut object_id = remote
        .get("objectId")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);

    // Primitive receiver (e.g. `"hello".`, `(42).`, `document.title.`): resolve its prototype so
    // String/Number/Boolean methods autocomplete identically to Chrome DevTools Console!
    if object_id.is_none() {
        let proto_expr = match remote.get("type").and_then(JsonValue::as_str) {
            Some("string") => Some("String.prototype"),
            Some("number") => Some("Number.prototype"),
            Some("boolean") => Some("Boolean.prototype"),
            Some("bigint") => Some("BigInt.prototype"),
            _ => None,
        };
        if let Some(p_expr) = proto_expr
            && let Ok(proto_res) = conn
                .send_command_with_events(
                    "Runtime.evaluate",
                    json!({
                        "expression": p_expr,
                        "objectGroup": "floatsuite_complete",
                        "silent": true,
                        "returnByValue": false,
                        "throwOnSideEffect": true,
                    }),
                    deadline,
                    |_, _| {},
                )
                .await
        {
            object_id = proto_res
                .get("result")
                .and_then(|r| r.get("objectId"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
        }
    }

    let Some(obj_id) = object_id else {
        return Ok(Vec::new());
    };

    let props_res = conn
        .send_command_with_events(
            "Runtime.getProperties",
            json!({
                "objectId": obj_id,
                "ownProperties": false,
                "accessorPropertiesOnly": false,
                "generatePreview": false,
            }),
            deadline,
            |_, _| {},
        )
        .await;

    // Best-effort release so V8 doesn't retain completion object handles.
    let _ = conn
        .send_command_with_events(
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": "floatsuite_complete" }),
            Instant::now() + Duration::from_millis(200),
            |_, _| {},
        )
        .await;

    let props_val = props_res?;
    Ok(parse_cdp_get_properties_response(&props_val))
}

struct CdpDirectJsonEvalResult {
    ok: bool,
    value_json: Option<JsonValue>,
    console_logs: Vec<CdpConsoleLog>,
    exception: Option<String>,
}

/// Fast-path CDP evaluation for expressions guaranteed to return a plain JSON value (such as
/// `cdp_fetch_in_page`): uses `returnByValue: true, generatePreview: false` in a single
/// `Runtime.evaluate` RPC, skipping `Runtime.callFunctionOn` and avoiding multi-MB pretty-printing
/// / truncation of unused `value_text`.
async fn cdp_eval_json_direct(
    ws_url: &str,
    expression: &str,
    await_promise: bool,
    timeout: Duration,
) -> CdpDirectJsonEvalResult {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut console_logs = Vec::new();
    let mut dialogs = Vec::new();

    let mut conn = match CdpWsConn::connect(ws_url, timeout.min(Duration::from_secs(5))).await {
        Ok(c) => c,
        Err(err) => {
            return CdpDirectJsonEvalResult {
                ok: false,
                value_json: None,
                console_logs,
                exception: Some(err),
            };
        }
    };

    let _ = conn
        .send_command_with_events("Runtime.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;
    let _ = conn
        .send_command_with_events("Page.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;

    let eval_res = conn
        .send_command_with_events(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "awaitPromise": await_promise,
                "returnByValue": true,
                "replMode": false,
                "includeCommandLineAPI": false,
                "generatePreview": false,
                "userGesture": true,
            }),
            deadline,
            |m, p| {
                collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
            },
        )
        .await;

    match eval_res {
        Ok(doc) => {
            if let Some(ex) = doc.get("exceptionDetails") {
                return CdpDirectJsonEvalResult {
                    ok: false,
                    value_json: None,
                    console_logs,
                    exception: Some(truncate_chars(&format_exception_details(ex), 8192)),
                };
            }
            let value_json = doc.pointer("/result/value").cloned();
            CdpDirectJsonEvalResult {
                ok: true,
                value_json,
                console_logs,
                exception: None,
            }
        }
        Err(err) => CdpDirectJsonEvalResult {
            ok: false,
            value_json: None,
            console_logs,
            exception: Some(err),
        },
    }
}

/// Evaluates arbitrary JavaScript (supporting top-level `await` & Chrome DevTools Command Line API)
/// inside a browser page target.
pub async fn cdp_eval_js(
    ws_url: &str,
    expression: &str,
    await_promise: bool,
    timeout: Duration,
) -> CdpEvalResult {
    cdp_eval_js_with_mode(ws_url, expression, await_promise, true, timeout).await
}

async fn cdp_eval_js_with_mode(
    ws_url: &str,
    expression: &str,
    await_promise: bool,
    repl_mode: bool,
    timeout: Duration,
) -> CdpEvalResult {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut console_logs = Vec::new();
    let mut dialogs = Vec::new();

    let mut conn = match CdpWsConn::connect(ws_url, timeout.min(Duration::from_secs(5))).await {
        Ok(c) => c,
        Err(err) => {
            return CdpEvalResult {
                ok: false,
                value_json: None,
                value_text: String::new(),
                value_type: "error".to_owned(),
                console_logs,
                dialogs,
                exception: Some(err),
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }
    };

    let _ = conn
        .send_command_with_events("Runtime.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;
    let _ = conn
        .send_command_with_events("Page.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;

    // Evaluate once with `returnByValue: false, generatePreview: true` so side effects never
    // execute twice when the result is a cyclic/DOM object. For non-primitive `objectId` results,
    // attempt by-value serialization via `Runtime.callFunctionOn` on the already-evaluated handle,
    // falling back cleanly to the preview if serialization fails.
    let eval_res = conn
        .send_command_with_events(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "awaitPromise": await_promise,
                "returnByValue": false,
                "replMode": repl_mode,
                "includeCommandLineAPI": repl_mode,
                "generatePreview": true,
                "userGesture": true,
            }),
            deadline,
            |m, p| {
                collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
            },
        )
        .await;

    match eval_res {
        Ok(doc) => {
            if let Some(ex) = doc.get("exceptionDetails") {
                return CdpEvalResult {
                    ok: false,
                    value_json: None,
                    value_text: String::new(),
                    value_type: "error".to_owned(),
                    console_logs,
                    dialogs,
                    exception: Some(truncate_chars(&format_exception_details(ex), 8192)),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                };
            }
            let remote = doc.get("result").unwrap_or(&JsonValue::Null);
            let value_type = remote
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or("undefined")
                .to_owned();
            let mut value_json = remote.get("value").cloned();
            if value_json.is_none()
                && let Some(object_id) = remote.get("objectId").and_then(JsonValue::as_str)
                && let Ok(val_doc) = conn
                    .send_command_with_events(
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": object_id,
                            "functionDeclaration": "function() { return this; }",
                            "returnByValue": true,
                            "silent": true,
                        }),
                        deadline,
                        |m, p| {
                            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
                        },
                    )
                    .await
                && val_doc.get("exceptionDetails").is_none()
            {
                value_json = val_doc.pointer("/result/value").cloned();
            }
            let raw_text = match value_json.as_ref() {
                Some(JsonValue::String(s)) => s.clone(),
                Some(other) => {
                    serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())
                }
                None => format_cdp_remote_object(remote),
            };
            CdpEvalResult {
                ok: true,
                value_json,
                value_text: truncate_chars(&raw_text, MAX_EVAL_OUTPUT_CHARS),
                value_type,
                console_logs,
                dialogs,
                exception: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }
        }
        Err(err) => CdpEvalResult {
            ok: false,
            value_json: None,
            value_text: String::new(),
            value_type: "error".to_owned(),
            console_logs,
            dialogs,
            exception: Some(err),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
    }
}

/// Navigates a CDP target to `url` and waits briefly for page load completion.
pub async fn cdp_navigate(ws_url: &str, url: &str, timeout: Duration) -> CdpNavigateResult {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut console_logs = Vec::new();
    let mut dialogs = Vec::new();

    let mut conn = match CdpWsConn::connect(ws_url, timeout.min(Duration::from_secs(5))).await {
        Ok(c) => c,
        Err(err) => {
            return CdpNavigateResult {
                ok: false,
                url: url.to_owned(),
                title: String::new(),
                console_logs,
                dialogs,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(err),
            };
        }
    };

    let _ = conn
        .send_command_with_events("Page.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;
    let _ = conn
        .send_command_with_events("Runtime.enable", json!({}), deadline, |m, p| {
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await;

    let mut load_fired = false;
    match conn
        .send_command_with_events("Page.navigate", json!({ "url": url }), deadline, |m, p| {
            if m == "Page.loadEventFired" {
                load_fired = true;
            }
            collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
        })
        .await
    {
        Ok(res) => {
            if let Some(err_text) = res.get("errorText").and_then(JsonValue::as_str)
                && !err_text.is_empty()
            {
                return CdpNavigateResult {
                    ok: false,
                    url: url.to_owned(),
                    title: String::new(),
                    console_logs,
                    dialogs,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    error: Some(err_text.to_owned()),
                };
            }
        }
        Err(err) => {
            return CdpNavigateResult {
                ok: false,
                url: url.to_owned(),
                title: String::new(),
                console_logs,
                dialogs,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(err),
            };
        }
    }

    if !load_fired {
        let wait_deadline = (Instant::now() + Duration::from_secs(6)).min(deadline);
        while Instant::now() < wait_deadline {
            match conn.read_text_message(wait_deadline).await {
                Ok(text) => {
                    if let Ok(doc) = serde_json::from_str::<JsonValue>(&text)
                        && let Some(m) = doc.get("method").and_then(JsonValue::as_str)
                    {
                        let p = doc.get("params").unwrap_or(&JsonValue::Null);
                        if m == "Page.javascriptDialogOpening" {
                            conn.dismiss_js_dialog().await;
                        }
                        collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
                        if m == "Page.loadEventFired" {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    let meta = conn
        .send_command_with_events(
            "Runtime.evaluate",
            json!({
                "expression": "({ url: String(location.href || ''), title: String(document.title || '') })",
                "returnByValue": true,
            }),
            deadline,
            |m, p| {
                collect_cdp_event(m, p, &mut console_logs, &mut dialogs, None);
            },
        )
        .await
        .ok();
    let final_url = meta
        .as_ref()
        .and_then(|d| d.pointer("/result/value/url").and_then(JsonValue::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(url)
        .to_owned();
    let title = meta
        .as_ref()
        .and_then(|d| d.pointer("/result/value/title").and_then(JsonValue::as_str))
        .unwrap_or("")
        .to_owned();

    CdpNavigateResult {
        ok: true,
        url: final_url,
        title,
        console_logs,
        dialogs,
        elapsed_ms: started.elapsed().as_millis() as u64,
        error: None,
    }
}

/// Sends a raw CDP command to a target WebSocket (escape hatch for advanced plugins).
pub async fn cdp_send_raw_command(
    ws_url: &str,
    method: &str,
    params: JsonValue,
    timeout: Duration,
) -> Result<JsonValue, String> {
    let deadline = Instant::now() + timeout;
    let mut conn = CdpWsConn::connect(ws_url, timeout.min(Duration::from_secs(5))).await?;
    conn.send_command_with_events(method, params, deadline, |_, _| {})
        .await
}

fn is_forbidden_fetch_header(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low.starts_with("sec-")
        || low.starts_with("proxy-")
        || matches!(
            low.as_str(),
            "host"
                | "connection"
                | "content-length"
                | "cookie"
                | "cookie2"
                | "origin"
                | "referer"
                | "accept-encoding"
                | "keep-alive"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "via"
                | "dnt"
                | "date"
                | "expect"
        )
}

/// Executes an HTTP request inside the browser page context via `fetch(..., { credentials: "include" })`,
/// optionally running a user-supplied `pre_script` (e.g. computing frontend dynamic signatures)
/// against `{ method, url, headers, body }` before sending.
pub async fn cdp_fetch_in_page(
    ws_url: &str,
    spec: &CdpHttpFetchSpec,
    pre_script: Option<&str>,
    timeout: Duration,
) -> CdpHttpFetchResult {
    let started = Instant::now();
    let method = if spec.method.trim().is_empty() {
        "GET".to_owned()
    } else {
        spec.method.trim().to_ascii_uppercase()
    };

    let mut ordered_headers: Vec<(String, String)> = Vec::new();
    let mut header_idx: HashMap<String, usize> = HashMap::new();
    let mut skipped_headers: Vec<String> = Vec::new();
    for (k, v) in &spec.headers {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        if is_forbidden_fetch_header(key) {
            if !skipped_headers.iter().any(|s| s.eq_ignore_ascii_case(key)) {
                skipped_headers.push(key.to_owned());
            }
            continue;
        }
        let low = key.to_ascii_lowercase();
        if let Some(&idx) = header_idx.get(&low) {
            if !v.is_empty() {
                if !ordered_headers[idx].1.is_empty() {
                    ordered_headers[idx].1.push_str(", ");
                }
                ordered_headers[idx].1.push_str(v);
            }
        } else {
            let idx = ordered_headers.len();
            header_idx.insert(low, idx);
            ordered_headers.push((key.to_owned(), v.clone()));
        }
    }
    let clean_headers: serde_json::Map<String, JsonValue> = ordered_headers
        .into_iter()
        .map(|(k, v)| (k, JsonValue::String(v)))
        .collect();

    let req_json = serde_json::to_string(&json!({
        "method": method,
        "url": spec.url,
        "headers": JsonValue::Object(clean_headers),
        "body": spec.body,
        "bodyBase64": spec.body_base64,
    }))
    .unwrap_or_else(|_| "{}".to_owned());

    let pre_block = pre_script
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let pre_runner = if pre_block.is_empty() {
        String::new()
    } else {
        format!(
            "const __preFn = async (req) => {{\n{pre_block}\nreturn req;\n}};\n\
             const __preOut = await __preFn(req);\n\
             if (__preOut && typeof __preOut === \"object\") {{ Object.assign(req, __preOut); }}\n"
        )
    };

    let expr = match spec.transport {
        CdpHttpTransport::Fetch => format!(
            r#"(async () => {{
  const req = {req_json};
  if (req.bodyBase64 && !req.body) {{
    const bin = atob(req.bodyBase64);
    const arr = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
    req.body = arr;
  }}
  {pre_runner}
  let __headers = req.headers || {{}};
  if (__headers && typeof __headers === "object" && !(typeof Headers !== "undefined" && __headers instanceof Headers) && !Array.isArray(__headers)) {{
    const __norm = {{}};
    const __seen = new Map();
    for (const [k, v] of Object.entries(__headers)) {{
      const lk = k.toLowerCase();
      if (__seen.has(lk)) delete __norm[__seen.get(lk)];
      __seen.set(lk, k);
      __norm[k] = v;
    }}
    __headers = __norm;
  }}
  const init = {{
    method: req.method || "GET",
    headers: __headers,
    credentials: "include",
  }};
  const mUp = String(init.method).toUpperCase();
  if (mUp !== "GET" && mUp !== "HEAD" && req.body !== null && req.body !== undefined) {{
    init.body = req.body;
  }}
  const t0 = performance.now();
  const resp = await fetch(req.url, init);
  const headers = [];
  resp.headers.forEach((v, k) => headers.push([k, v]));
  const buf = await resp.arrayBuffer();
  const bytes = new Uint8Array(buf);
  let body = "";
  let bodyBase64 = null;
  try {{
    body = new TextDecoder("utf-8", {{ fatal: true, ignoreBOM: true }}).decode(bytes);
  }} catch (_) {{
    let bin = "";
    const step = 8192;
    for (let i = 0; i < bytes.length; i += step) {{
      bin += String.fromCharCode.apply(null, bytes.subarray(i, i + step));
    }}
    bodyBase64 = btoa(bin);
    body = new TextDecoder("utf-8", {{ fatal: false, ignoreBOM: true }}).decode(bytes.subarray(0, 65536));
  }}
  return {{
    status: resp.status,
    statusText: resp.statusText || "",
    responseType: resp.type || "",
    url: resp.url || req.url,
    headers,
    body,
    bodyBase64,
    elapsedMs: Math.round(performance.now() - t0),
  }};
}})()"#
        ),
        CdpHttpTransport::Xhr => format!(
            r#"(async () => {{
  const req = {req_json};
  if (req.bodyBase64 && !req.body) {{
    const bin = atob(req.bodyBase64);
    const arr = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
    req.body = arr;
  }}
  {pre_runner}
  const __normHdrs = {{}};
  if (req.headers && typeof req.headers === "object") {{
    const __seen = new Map();
    for (const [k, v] of Object.entries(req.headers)) {{
      const lk = k.toLowerCase();
      if (__seen.has(lk)) delete __normHdrs[__seen.get(lk)];
      __seen.set(lk, k);
      __normHdrs[k] = v;
    }}
  }}
  const mUp = String(req.method || "GET").toUpperCase();
  const t0 = performance.now();
  const resp = await new Promise((resolve, reject) => {{
    const xhr = new XMLHttpRequest();
    xhr.open(mUp, req.url, true);
    xhr.withCredentials = true;
    xhr.responseType = "arraybuffer";
    for (const [k, v] of Object.entries(__normHdrs)) {{
      try {{ xhr.setRequestHeader(k, String(v)); }} catch (_) {{}}
    }}
    xhr.onload = () => {{
      const rawH = xhr.getAllResponseHeaders() || "";
      const headers = [];
      for (const line of rawH.split(/\r?\n/)) {{
        const idx = line.indexOf(":");
        if (idx > 0) headers.push([line.slice(0, idx).trim(), line.slice(idx + 1).trim()]);
      }}
      resolve({{
        status: xhr.status,
        statusText: xhr.statusText || "",
        responseType: "xhr",
        url: xhr.responseURL || req.url,
        headers,
        buf: xhr.response instanceof ArrayBuffer ? xhr.response : new ArrayBuffer(0),
      }});
    }};
    xhr.onerror = () => reject(new TypeError("Failed to fetch (XMLHttpRequest network/CORS error)"));
    xhr.onabort = () => reject(new Error("XMLHttpRequest aborted"));
    xhr.ontimeout = () => reject(new Error("XMLHttpRequest timeout"));
    if (mUp !== "GET" && mUp !== "HEAD" && req.body !== null && req.body !== undefined) {{
      xhr.send(req.body);
    }} else {{
      xhr.send();
    }}
  }});
  const bytes = new Uint8Array(resp.buf);
  let body = "";
  let bodyBase64 = null;
  try {{
    body = new TextDecoder("utf-8", {{ fatal: true, ignoreBOM: true }}).decode(bytes);
  }} catch (_) {{
    let bin = "";
    const step = 8192;
    for (let i = 0; i < bytes.length; i += step) {{
      bin += String.fromCharCode.apply(null, bytes.subarray(i, i + step));
    }}
    bodyBase64 = btoa(bin);
    body = new TextDecoder("utf-8", {{ fatal: false, ignoreBOM: true }}).decode(bytes.subarray(0, 65536));
  }}
  return {{
    status: resp.status,
    statusText: resp.statusText,
    responseType: resp.responseType,
    url: resp.url,
    headers: resp.headers,
    body,
    bodyBase64,
    elapsedMs: Math.round(performance.now() - t0),
  }};
}})()"#
        ),
    };

    // IMPORTANT: `replMode = false`, `returnByValue = true`, `generatePreview = false` so
    // Chromium V8 awaits the returned Promise and serializes the plain JSON result in a single
    // RPC without `Runtime.callFunctionOn` or multi-MB `value_text` pretty-printing.
    let eval_res = cdp_eval_json_direct(ws_url, &expr, true, timeout).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if !eval_res.ok {
        return CdpHttpFetchResult {
            ok: false,
            status: 0,
            status_text: String::new(),
            url: spec.url.clone(),
            headers: Vec::new(),
            body: String::new(),
            body_base64: None,
            skipped_headers,
            console_logs: eval_res.console_logs,
            elapsed_ms,
            error: eval_res
                .exception
                .or_else(|| Some("Browser Console fetch 执行失败".to_owned())),
        };
    }

    let Some(val) = eval_res.value_json else {
        return CdpHttpFetchResult {
            ok: false,
            status: 0,
            status_text: String::new(),
            url: spec.url.clone(),
            headers: Vec::new(),
            body: String::new(),
            body_base64: None,
            skipped_headers,
            console_logs: eval_res.console_logs,
            elapsed_ms,
            error: Some("Browser Console fetch 返回空结果".to_owned()),
        };
    };

    let status = val
        .get("status")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0) as u16;
    if status == 0 {
        let resp_type = val
            .get("responseType")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let reason = if resp_type == "opaque" || resp_type == "opaqueredirect" {
            format!("浏览器 fetch 返回受限响应 ({resp_type})：请确保浏览器当前标签页与目标站点同源，或目标接口允许 CORS")
        } else {
            "Browser Console fetch 未返回有效 HTTP 状态码（可能被浏览器跨域/混合内容拦截）".to_owned()
        };
        return CdpHttpFetchResult {
            ok: false,
            status: 0,
            status_text: String::new(),
            url: spec.url.clone(),
            headers: Vec::new(),
            body: String::new(),
            body_base64: None,
            skipped_headers,
            console_logs: eval_res.console_logs,
            elapsed_ms,
            error: Some(reason),
        };
    }
    let status_text = val
        .get("statusText")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let final_url = val
        .get("url")
        .and_then(JsonValue::as_str)
        .unwrap_or(&spec.url)
        .to_owned();
    let mut headers = Vec::new();
    if let Some(arr) = val.get("headers").and_then(JsonValue::as_array) {
        for pair in arr {
            if let Some(p) = pair.as_array()
                && p.len() >= 2
                && let (Some(k), Some(v)) = (p[0].as_str(), p[1].as_str())
            {
                headers.push((k.to_owned(), v.to_owned()));
            }
        }
    }
    let body = val
        .get("body")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let body_base64 = val
        .get("bodyBase64")
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned);

    CdpHttpFetchResult {
        ok: true,
        status,
        status_text,
        url: final_url,
        headers,
        body,
        body_base64,
        skipped_headers,
        console_logs: eval_res.console_logs,
        elapsed_ms,
        error: None,
    }
}

/// Probes `url` inside a fresh temporary CDP tab to detect DOM-XSS dialogs (`alert`/`confirm`/`prompt`),
/// uncaught runtime exceptions, and rendered document text, then closes the temporary tab.
pub async fn cdp_dom_xss_probe(
    http_endpoint: &str,
    url: &str,
    settle_ms: u64,
    timeout: Duration,
) -> CdpDomProbeResult {
    let started = Instant::now();
    let deadline = started + timeout;
    let target = match cdp_create_target(http_endpoint, "about:blank", timeout.min(Duration::from_secs(5))).await {
        Ok(t) => t,
        Err(err) => {
            return CdpDomProbeResult {
                ok: false,
                final_url: url.to_owned(),
                title: String::new(),
                dialogs: Vec::new(),
                exceptions: Vec::new(),
                console_logs: Vec::new(),
                html_len: 0,
                text_preview: String::new(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(err),
            };
        }
    };

    let mut console_logs = Vec::new();
    let mut dialogs = Vec::new();
    let mut exceptions = Vec::new();

    let probe_res = async {
        let mut conn =
            CdpWsConn::connect(&target.ws_debugger_url, timeout.min(Duration::from_secs(5)))
                .await?;
        let _ = conn
            .send_command_with_events("Page.enable", json!({}), deadline, |m, p| {
                collect_cdp_event(m, p, &mut console_logs, &mut dialogs, Some(&mut exceptions));
            })
            .await;
        let _ = conn
            .send_command_with_events("Runtime.enable", json!({}), deadline, |m, p| {
                collect_cdp_event(m, p, &mut console_logs, &mut dialogs, Some(&mut exceptions));
            })
            .await;
        let _ = conn
            .send_command_with_events(
                "Page.navigate",
                json!({ "url": url }),
                deadline,
                |m, p| {
                    collect_cdp_event(m, p, &mut console_logs, &mut dialogs, Some(&mut exceptions));
                },
            )
            .await?;

        let settle_deadline =
            (Instant::now() + Duration::from_millis(settle_ms.clamp(150, 5_000))).min(deadline);
        while Instant::now() < settle_deadline {
            match conn.read_text_message(settle_deadline).await {
                Ok(text) => {
                    if let Ok(doc) = serde_json::from_str::<JsonValue>(&text)
                        && let Some(m) = doc.get("method").and_then(JsonValue::as_str)
                    {
                        let p = doc.get("params").unwrap_or(&JsonValue::Null);
                        if m == "Page.javascriptDialogOpening" {
                            conn.dismiss_js_dialog().await;
                        }
                        collect_cdp_event(
                            m,
                            p,
                            &mut console_logs,
                            &mut dialogs,
                            Some(&mut exceptions),
                        );
                    }
                }
                Err(_) => break,
            }
        }

        let snap = conn
            .send_command_with_events(
                "Runtime.evaluate",
                json!({
                    "expression": "({ url: String(location.href || ''), title: String(document.title || ''), htmlLen: (document.documentElement ? document.documentElement.outerHTML.length : 0), preview: String((document.body && document.body.innerText) || '').slice(0, 600) })",
                    "returnByValue": true,
                }),
                deadline,
                |m, p| {
                    collect_cdp_event(m, p, &mut console_logs, &mut dialogs, Some(&mut exceptions));
                },
            )
            .await
            .ok();

        Ok::<Option<JsonValue>, String>(snap)
    }
    .await;

    cdp_close_target(http_endpoint, &target.id, Duration::from_secs(2)).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match probe_res {
        Ok(snap) => {
            let final_url = snap
                .as_ref()
                .and_then(|d| d.pointer("/result/value/url").and_then(JsonValue::as_str))
                .filter(|s| !s.is_empty())
                .unwrap_or(url)
                .to_owned();
            let title = snap
                .as_ref()
                .and_then(|d| d.pointer("/result/value/title").and_then(JsonValue::as_str))
                .unwrap_or("")
                .to_owned();
            let html_len = snap
                .as_ref()
                .and_then(|d| d.pointer("/result/value/htmlLen").and_then(JsonValue::as_u64))
                .unwrap_or(0) as usize;
            let text_preview = snap
                .as_ref()
                .and_then(|d| d.pointer("/result/value/preview").and_then(JsonValue::as_str))
                .unwrap_or("")
                .to_owned();
            CdpDomProbeResult {
                ok: true,
                final_url,
                title,
                dialogs,
                exceptions,
                console_logs,
                html_len,
                text_preview,
                elapsed_ms,
                error: None,
            }
        }
        Err(err) => CdpDomProbeResult {
            ok: false,
            final_url: url.to_owned(),
            title: String::new(),
            dialogs,
            exceptions,
            console_logs,
            html_len: 0,
            text_preview: String::new(),
            elapsed_ms,
            error: Some(err),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener as AsyncTcpListener;

    async fn write_server_ws_text(stream: &mut TcpStream, text: &str) {
        let bytes = text.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 10);
        frame.push(0x81); // FIN + Text
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        stream.write_all(&frame).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn read_client_ws_text(stream: &mut TcpStream) -> Option<String> {
        let mut hdr = [0u8; 2];
        if stream.read_exact(&mut hdr).await.is_err() {
            return None;
        }
        let mut len = (hdr[1] & 0x7F) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.ok()?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.ok()?;
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).await.ok()?;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.ok()?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        Some(String::from_utf8_lossy(&payload).into_owned())
    }

    #[tokio::test]
    async fn cdp_client_discovers_targets_evaluates_js_and_runs_in_page_fetch() {
        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/devtools/page/T1");
        let ws_url_srv = ws_url.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ws_url_clone = ws_url_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.contains(" /json/list ") {
                        let body = json!([{
                            "id": "T1",
                            "type": "page",
                            "title": "Admin Portal",
                            "url": "https://admin.test/home",
                            "webSocketDebuggerUrl": ws_url_clone,
                        }])
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if first.contains(" /devtools/page/T1 ") {
                        let key = req
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("sec-websocket-key")
                                    .then(|| v.trim().to_owned())
                            })
                            .unwrap_or_default();
                        let mut h = Sha1::new();
                        h.update(key.as_bytes());
                        h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                        let accept = B64_STD.encode(h.finalize());
                        let hs = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        let _ = stream.write_all(hs.as_bytes()).await;
                        while let Some(txt) = read_client_ws_text(&mut stream).await {
                            let Ok(cmd) = serde_json::from_str::<JsonValue>(&txt) else {
                                break;
                            };
                            let id = cmd["id"].as_u64().unwrap_or(0);
                            let method = cmd["method"].as_str().unwrap_or("");
                            if method == "Runtime.evaluate" {
                                let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                                // Emit a console log event before the eval response
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "method": "Runtime.consoleAPICalled",
                                        "params": { "type": "log", "args": [{ "type": "string", "value": "console-hello" }] }
                                    })
                                    .to_string(),
                                )
                                .await;
                                let result_val = if expr.contains("fetch(req.url") {
                                    // Verify replMode is false so Chromium V8 awaits the async IIFE
                                    // directly instead of returning an empty `{}` Promise object,
                                    // and pre_script is isolated inside `__preFn`.
                                    assert_eq!(cmd["params"]["replMode"], false);
                                    assert!(expr.contains("__preFn"));
                                    json!({
                                        "status": 200,
                                        "statusText": "OK",
                                        "url": "https://admin.test/api/secret",
                                        "headers": [["content-type", "application/json"]],
                                        "body": "{\"role\":\"superadmin\"}",
                                        "bodyBase64": null,
                                        "elapsedMs": 12
                                    })
                                } else {
                                    json!({ "sum": 42 })
                                };
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "id": id,
                                        "result": { "result": { "type": "object", "value": result_val } }
                                    })
                                    .to_string(),
                                )
                                .await;
                            } else {
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({ "id": id, "result": {} }).to_string(),
                                )
                                .await;
                            }
                        }
                    }
                });
            }
        });

        let endpoint = format!("http://{addr}");
        let targets = cdp_list_targets(&endpoint, Duration::from_secs(3))
            .await
            .expect("list targets");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].title, "Admin Portal");

        let eval = cdp_eval_js(&targets[0].ws_debugger_url, "({sum: 42})", true, Duration::from_secs(3))
            .await;
        assert!(eval.ok, "eval must succeed: {eval:?}");
        assert_eq!(eval.value_json.unwrap()["sum"], 42);
        assert_eq!(eval.console_logs.len(), 1);
        assert_eq!(eval.console_logs[0].text, "console-hello");

        let fetched = cdp_fetch_in_page(
            &targets[0].ws_debugger_url,
            &CdpHttpFetchSpec {
                method: "POST".to_owned(),
                url: "https://admin.test/api/secret".to_owned(),
                headers: vec![
                    ("Host".to_owned(), "admin.test".to_owned()),
                    ("Cookie".to_owned(), "sid=1".to_owned()),
                    ("X-Custom".to_owned(), "ok".to_owned()),
                ],
                body: Some("{\"x\":1}".to_owned()),
                body_base64: None,
                transport: CdpHttpTransport::Fetch,
            },
            Some("req.headers['X-Sign'] = 'signed'; return req;"),
            Duration::from_secs(3),
        )
        .await;
        assert!(fetched.ok, "fetch must succeed: {fetched:?}");
        assert_eq!(fetched.status, 200);
        assert!(fetched.body.contains("superadmin"));
        assert!(fetched.skipped_headers.iter().any(|h| h == "Host"));
        assert!(fetched.skipped_headers.iter().any(|h| h == "Cookie"));
    }

    #[tokio::test]
    async fn cdp_http_request_completes_immediately_on_keep_alive_chromium_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");

        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf).await;
            let body = r#"{"Browser":"Chrome/136.0.0.0","Protocol-Version":"1.3"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
            // Mimic Chromium's DevTools net::HttpServer: keep TCP socket open past client timeout!
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let started = Instant::now();
        let ver = cdp_get_version(&format!("http://{addr}"), Duration::from_millis(800))
            .await
            .expect("must not wait for EOF when Content-Length is present");
        assert_eq!(ver["Browser"], "Chrome/136.0.0.0");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "keep-alive response should return immediately, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn parse_cdp_get_properties_deduplicates_classifies_and_sorts() {
        let payload = json!({
            "result": [
                { "name": "0", "isOwn": true, "value": { "type": "string" } },
                { "name": "__proto__", "isOwn": false, "value": { "type": "object", "className": "Object" } },
                { "name": "querySelector", "isOwn": false, "value": { "type": "function" } },
                { "name": "cookie", "isOwn": true, "get": { "type": "function" } },
                { "name": "cookie", "isOwn": false, "value": { "type": "string" } },
                { "name": "body", "isOwn": true, "value": { "type": "object", "className": "HTMLBodyElement" } },
                { "name": "bad name", "isOwn": true, "value": { "type": "string" } }
            ]
        });
        let items = parse_cdp_get_properties_response(&payload);
        let names: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(names, vec!["body", "cookie", "querySelector", "__proto__"]);
        assert_eq!(items[0].kind, CdpCompletionKind::Object);
        assert_eq!(items[0].detail, "HTMLBodyElement");
        assert_eq!(items[1].kind, CdpCompletionKind::Property);
        assert_eq!(items[1].detail, "getter");
        assert!(items[1].is_own);
        assert_eq!(items[2].kind, CdpCompletionKind::Function);
    }

    async fn accept_ws_handshake(stream: &mut TcpStream) {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let key = req
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_owned())
            })
            .unwrap_or_default();
        let mut h = Sha1::new();
        h.update(key.as_bytes());
        h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = B64_STD.encode(h.finalize());
        let hs = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(hs.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn cdp_navigate_auto_dismisses_js_dialog_without_hanging() {
        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/devtools/page/NAV1");

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            accept_ws_handshake(&mut stream).await;
            let mut dialog_dismissed = false;
            while let Some(txt) = read_client_ws_text(&mut stream).await {
                let Ok(cmd) = serde_json::from_str::<JsonValue>(&txt) else {
                    break;
                };
                let id = cmd["id"].as_u64().unwrap_or(0);
                let method = cmd["method"].as_str().unwrap_or("");
                match method {
                    "Page.navigate" => {
                        write_server_ws_text(
                            &mut stream,
                            &json!({ "id": id, "result": { "frameId": "F1" } }).to_string(),
                        )
                        .await;
                        // Emit a modal alert() before Page.loadEventFired; browser blocks load
                        // until Page.handleJavaScriptDialog arrives.
                        write_server_ws_text(
                            &mut stream,
                            &json!({
                                "method": "Page.javascriptDialogOpening",
                                "params": { "type": "alert", "message": "xss-alert" }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "Page.handleJavaScriptDialog" => {
                        dialog_dismissed = true;
                        write_server_ws_text(
                            &mut stream,
                            &json!({ "id": id, "result": {} }).to_string(),
                        )
                        .await;
                        write_server_ws_text(
                            &mut stream,
                            &json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } })
                                .to_string(),
                        )
                        .await;
                    }
                    "Runtime.evaluate" => {
                        assert!(
                            dialog_dismissed,
                            "dialog must be dismissed before post-load Runtime.evaluate"
                        );
                        write_server_ws_text(
                            &mut stream,
                            &json!({
                                "id": id,
                                "result": {
                                    "result": {
                                        "type": "object",
                                        "value": { "url": "https://modal.test/page", "title": "Loaded" }
                                    }
                                }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    _ => {
                        write_server_ws_text(
                            &mut stream,
                            &json!({ "id": id, "result": {} }).to_string(),
                        )
                        .await;
                    }
                }
            }
            dialog_dismissed
        });

        let started = Instant::now();
        let nav = cdp_navigate(&ws_url, "https://modal.test/page", Duration::from_secs(5)).await;
        let dismissed = srv.await.unwrap();
        assert!(dismissed, "cdp_navigate must send Page.handleJavaScriptDialog");
        assert!(nav.ok, "nav must succeed: {nav:?}");
        assert_eq!(nav.title, "Loaded");
        assert_eq!(nav.dialogs.len(), 1);
        assert_eq!(nav.dialogs[0].message, "xss-alert");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cdp_navigate must not hang waiting for loadEventFired: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn cdp_eval_js_executes_once_for_cyclic_and_plain_objects_via_call_function_on() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/devtools/page/EV1");
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let call_fn_calls = Arc::new(AtomicUsize::new(0));
        let eval_calls_srv = Arc::clone(&eval_calls);
        let call_fn_calls_srv = Arc::clone(&call_fn_calls);

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                accept_ws_handshake(&mut stream).await;
                while let Some(txt) = read_client_ws_text(&mut stream).await {
                    let Ok(cmd) = serde_json::from_str::<JsonValue>(&txt) else {
                        break;
                    };
                    let id = cmd["id"].as_u64().unwrap_or(0);
                    let method = cmd["method"].as_str().unwrap_or("");
                    match method {
                        "Runtime.evaluate" => {
                            eval_calls_srv.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(
                                cmd["params"]["returnByValue"], false,
                                "Runtime.evaluate must use returnByValue: false to avoid double execution"
                            );
                            let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                            if expr.contains("cyclic") {
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "id": id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "className": "HTMLDocument",
                                                "objectId": "obj-cyclic",
                                                "preview": {
                                                    "type": "object",
                                                    "description": "HTMLDocument",
                                                    "properties": [
                                                        { "name": "title", "type": "string", "value": "CyclicDoc" }
                                                    ]
                                                }
                                            }
                                        }
                                    })
                                    .to_string(),
                                )
                                .await;
                            } else {
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "id": id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "className": "Object",
                                                "objectId": "obj-plain",
                                                "preview": {
                                                    "type": "object",
                                                    "description": "Object",
                                                    "properties": [
                                                        { "name": "n", "type": "number", "value": "7" }
                                                    ]
                                                }
                                            }
                                        }
                                    })
                                    .to_string(),
                                )
                                .await;
                            }
                        }
                        "Runtime.callFunctionOn" => {
                            call_fn_calls_srv.fetch_add(1, Ordering::SeqCst);
                            let oid = cmd["params"]["objectId"].as_str().unwrap_or("");
                            if oid == "obj-cyclic" {
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "id": id,
                                        "error": { "code": -32000, "message": "Object reference chain is too long" }
                                    })
                                    .to_string(),
                                )
                                .await;
                            } else {
                                write_server_ws_text(
                                    &mut stream,
                                    &json!({
                                        "id": id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": { "n": 7 }
                                            }
                                        }
                                    })
                                    .to_string(),
                                )
                                .await;
                            }
                        }
                        _ => {
                            write_server_ws_text(
                                &mut stream,
                                &json!({ "id": id, "result": {} }).to_string(),
                            )
                            .await;
                        }
                    }
                }
            }
        });

        // 1) Cyclic object: only 1 Runtime.evaluate, falls back to preview cleanly.
        let cyclic = cdp_eval_js(&ws_url, "(() => { n++; return cyclic; })()", true, Duration::from_secs(3)).await;
        assert!(cyclic.ok, "cyclic eval must succeed: {cyclic:?}");
        assert!(cyclic.value_json.is_none());
        assert!(
            cyclic.value_text.contains("HTMLDocument") && cyclic.value_text.contains("CyclicDoc"),
            "expected preview text, got: {}",
            cyclic.value_text
        );
        assert_eq!(eval_calls.load(Ordering::SeqCst), 1, "must evaluate expression only once");
        assert_eq!(call_fn_calls.load(Ordering::SeqCst), 1);

        // 2) Plain object: only 1 Runtime.evaluate + 1 callFunctionOn -> serialized value_json.
        let plain = cdp_eval_js(&ws_url, "({ n: 7 })", true, Duration::from_secs(3)).await;
        assert!(plain.ok, "plain eval must succeed: {plain:?}");
        assert_eq!(plain.value_json, Some(json!({ "n": 7 })));
        assert_eq!(eval_calls.load(Ordering::SeqCst), 2);
        assert_eq!(call_fn_calls.load(Ordering::SeqCst), 2);

        let _ = srv.await;
    }

    #[test]
    fn parse_local_http_or_ws_url_enforces_loopback_only() {
        for ok in [
            "http://127.0.0.1:9222",
            "http://127.0.0.1:9222/json/list",
            "ws://127.1.2.3:9333/devtools/page/1",
            "http://localhost:9222",
            "ws://LOCALHOST:9222/devtools/browser/abc",
            "http://[::1]:9222/json/version",
            "ws://[::1]/devtools/page/1",
        ] {
            assert!(
                parse_local_http_or_ws_url(ok).is_ok(),
                "loopback URL must be allowed: {ok}"
            );
            assert!(validate_local_cdp_url(ok).is_ok());
        }

        for bad in [
            "http://169.254.169.254:80/latest/meta-data/",
            "http://192.168.1.10:9222/json/list",
            "http://10.0.0.1:9222",
            "http://0.0.0.0:9222",
            "http://[::]:9222",
            "http://evil.example:9222",
            "http://localhost.evil.example:9222",
            "http://127.0.0.1@evil.example:9222",
            "https://127.0.0.1:9222",
            "http://127.0.0.1:9222/json\r\nX-Injected: 1",
        ] {
            assert!(
                parse_local_http_or_ws_url(bad).is_err(),
                "non-loopback or invalid URL must be rejected: {bad}"
            );
            assert!(validate_local_cdp_url(bad).is_err());
        }
    }

    #[test]
    fn truncate_chars_handles_ascii_and_multibyte_utf8() {
        assert_eq!(truncate_chars("", 0), "");
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("abc", 0), "\n...[truncated]");
        assert_eq!(truncate_chars("abcdef", 3), "abc\n...[truncated]");
        assert_eq!(truncate_chars("你好世界", 4), "你好世界");
        assert_eq!(truncate_chars("你好世界", 2), "你好\n...[truncated]");
        assert_eq!(truncate_chars("a😀b😀c", 3), "a😀b\n...[truncated]");
    }

    async fn write_server_ws_fragmented_text(stream: &mut TcpStream, text: &str) {
        let bytes = text.as_bytes();
        let mid = bytes.len() / 2;
        for (chunk, head_byte) in [(&bytes[..mid], 0x01u8), (&bytes[mid..], 0x80u8)] {
            let mut frame = Vec::with_capacity(chunk.len() + 10);
            frame.push(head_byte); // frame 1: FIN=0 opcode=Text; frame 2: FIN=1 opcode=Continuation
            if chunk.len() < 126 {
                frame.push(chunk.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(chunk);
            stream.write_all(&frame).await.unwrap();
        }
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn cdp_fetch_in_page_direct_eval_merges_headers_ci_preserves_bom_and_reads_fragmented_ws() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/devtools/page/DIRECT1");
        let call_fn_calls = Arc::new(AtomicUsize::new(0));
        let call_fn_calls_srv = Arc::clone(&call_fn_calls);

        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                accept_ws_handshake(&mut stream).await;
                while let Some(txt) = read_client_ws_text(&mut stream).await {
                    let Ok(cmd) = serde_json::from_str::<JsonValue>(&txt) else {
                        break;
                    };
                    let id = cmd["id"].as_u64().unwrap_or(0);
                    let method = cmd["method"].as_str().unwrap_or("");
                    match method {
                        "Runtime.evaluate" => {
                            assert_eq!(cmd["params"]["returnByValue"], true);
                            assert_eq!(cmd["params"]["generatePreview"], false);
                            assert_eq!(cmd["params"]["replMode"], false);
                            let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                            assert!(
                                expr.contains("\"X-Forwarded-For\":\"1.1.1.1, 2.2.2.2\""),
                                "duplicate headers must be merged case-insensitively with ', ': {expr}"
                            );
                            assert!(
                                !expr.contains("\"x-forwarded-for\""),
                                "mixed-case duplicate header key must not remain: {expr}"
                            );
                            assert!(
                                expr.contains("ignoreBOM: true"),
                                "TextDecoder must set ignoreBOM: true in transport #{idx}: {expr}"
                            );
                            let resp = json!({
                                "id": id,
                                "result": {
                                    "result": {
                                        "type": "object",
                                        "value": {
                                            "status": 200,
                                            "statusText": "OK",
                                            "responseType": "basic",
                                            "url": "https://bom.test/data",
                                            "headers": [["content-type", "application/json"]],
                                            "body": "\u{feff}{\"ok\":true}",
                                            "bodyBase64": null,
                                            "elapsedMs": 3
                                        }
                                    }
                                }
                            })
                            .to_string();
                            if idx == 0 {
                                write_server_ws_text(&mut stream, &resp).await;
                            } else {
                                write_server_ws_fragmented_text(&mut stream, &resp).await;
                            }
                        }
                        "Runtime.callFunctionOn" => {
                            call_fn_calls_srv.fetch_add(1, Ordering::SeqCst);
                            write_server_ws_text(
                                &mut stream,
                                &json!({ "id": id, "result": {} }).to_string(),
                            )
                            .await;
                        }
                        _ => {
                            write_server_ws_text(
                                &mut stream,
                                &json!({ "id": id, "result": {} }).to_string(),
                            )
                            .await;
                        }
                    }
                }
            }
        });

        for transport in [CdpHttpTransport::Fetch, CdpHttpTransport::Xhr] {
            let res = cdp_fetch_in_page(
                &ws_url,
                &CdpHttpFetchSpec {
                    method: "POST".to_owned(),
                    url: "https://bom.test/data".to_owned(),
                    headers: vec![
                        ("X-Forwarded-For".to_owned(), "1.1.1.1".to_owned()),
                        ("x-forwarded-for".to_owned(), "2.2.2.2".to_owned()),
                        ("content-type".to_owned(), "application/json".to_owned()),
                    ],
                    body: Some("{}".to_owned()),
                    body_base64: None,
                    transport,
                },
                None,
                Duration::from_secs(3),
            )
            .await;
            assert!(res.ok, "transport {transport:?} must succeed: {res:?}");
            assert_eq!(res.status, 200);
            assert!(
                res.body.starts_with('\u{feff}'),
                "UTF-8 BOM must be preserved in body"
            );
        }

        assert_eq!(
            call_fn_calls.load(Ordering::SeqCst),
            0,
            "cdp_fetch_in_page must skip Runtime.callFunctionOn via direct returnByValue"
        );
        let _ = srv.await;
    }

    #[tokio::test]
    async fn cdp_http_request_rejects_truncated_chunked_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n{\"a\":\r\n",
                )
                .await;
            let _ = sock.flush().await;
        });

        let err = cdp_get_version(&format!("http://127.0.0.1:{port}"), Duration::from_secs(3))
            .await
            .expect_err("truncated chunked CDP response must error");
        assert!(
            err.contains("chunked") || err.contains("EOF") || err.contains("长度"),
            "unexpected error: {err}"
        );
        let _ = srv.await;

        // Oversized chunked trailer must also propagate as an error instead of returning Ok.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n{}\r\n0\r\nX-Pad: ".to_vec();
            resp.resize(resp.len() + MAX_HEADER_BYTES + 64, b'a');
            resp.extend_from_slice(b"\r\n\r\n");
            let _ = sock.write_all(&resp).await;
            let _ = sock.flush().await;
        });
        let err2 = cdp_get_version(&format!("http://127.0.0.1:{port2}"), Duration::from_secs(3))
            .await
            .expect_err("oversized chunked trailer must error");
        assert!(err2.contains("尾部响应头过大"), "unexpected err2: {err2}");
        let _ = srv2.await;
    }
}
