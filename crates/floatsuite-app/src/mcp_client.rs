//! Native Rust MCP (Model Context Protocol) client supporting Stdio and Streamable HTTP
//! transports, configured via `~/.floatsuite/agents/mcp.json` (and optional trusted
//! `<workspace>/.floatsuite/mcp.json`) in Pi-compatible format.
//!
//! Each discovered tool is exposed to the LLM as `mcp__<server>__<tool>` (matching Pi's
//! `mcp-servers.js` naming convention) with its JSON Schema `inputSchema` and `description`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use floatsuite_core::agent_resources::{
    McpServerConfig, McpTransportConfig, load_mcp_configs,
};
use floatsuite_core::http_wire::TargetEndpoint;
use floatsuite_core::proxy_rules::ProxyRuntimeRules;
use floatsuite_core::repeater::{SendOptions, send_raw_request};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, watch};

use crate::ai_tools::AiToolOutcome;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_MCP_TOOL_RESULT_BYTES: usize = 64 * 1024;

/// Discovered tool advertised by a connected MCP server.
#[derive(Debug, Clone)]
pub struct McpDiscoveredTool {
    /// OpenAI-safe qualified name: `mcp__<server>__<tool>`.
    pub qualified_name: String,
    pub server_name: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: Value,
}

impl McpDiscoveredTool {
    /// Converts this MCP tool into an OpenAI Function Calling tool definition.
    pub fn to_openai_tool_json(&self) -> Value {
        let params = if self.input_schema.is_object() {
            self.input_schema.clone()
        } else {
            json!({
                "type": "object",
                "properties": {},
            })
        };
        json!({
            "type": "function",
            "function": {
                "name": self.qualified_name,
                "description": if self.description.is_empty() {
                    format!("MCP tool '{}' from server '{}'", self.tool_name, self.server_name)
                } else {
                    format!("[MCP:{}] {}", self.server_name, self.description)
                },
                "parameters": params,
            }
        })
    }
}

/// Live UI status snapshot for one configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub enabled: bool,
    pub connected: bool,
    pub tool_count: usize,
    pub description: String,
    pub error: Option<String>,
}

/// Returns `true` when `name` refers to an MCP server tool (`mcp__<server>__<tool>`).
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// Sanitizes server/tool segment to OpenAI function-name-safe characters (`[A-Za-z0-9_-]`).
fn sanitize_tool_segment(seg: &str) -> String {
    seg.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn make_qualified_mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_tool_segment(server),
        sanitize_tool_segment(tool)
    )
}

enum StdioRequestError {
    /// Valid JSON-RPC response received with an `"error"` object; framing remains synchronized.
    Protocol(String),
    /// Pipe I/O failure, EOF, timeout, or cancellation; framing may be desynced.
    Transport(String),
}

impl StdioRequestError {
    fn into_message(self) -> String {
        match self {
            Self::Protocol(msg) | Self::Transport(msg) => msg,
        }
    }
}

struct StdioConnection {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioConnection {
    async fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: Option<&Path>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn MCP server '{command}': {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "MCP child stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "MCP child stdout unavailable".to_owned())?;
        Ok(Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    async fn send_message(&mut self, msg: &Value) -> Result<(), String> {
        let mut line =
            serde_json::to_string(msg).map_err(|e| format!("serialize JSON-RPC failed: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("write to MCP stdin failed: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("flush MCP stdin failed: {e}"))?;
        Ok(())
    }

    async fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, StdioRequestError> {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send_message(&req)
            .await
            .map_err(StdioRequestError::Transport)?;

        let read_fut = async {
            let mut line = String::new();
            loop {
                line.clear();
                let n = self
                    .stdout
                    .read_line(&mut line)
                    .await
                    .map_err(|e| {
                        StdioRequestError::Transport(format!("read from MCP stdout failed: {e}"))
                    })?;
                if n == 0 {
                    return Err(StdioRequestError::Transport(
                        "MCP server closed stdout unexpectedly".to_owned(),
                    ));
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    // Ignore non-JSON log noise on stdout if a noisy server emits any.
                    continue;
                };
                // Skip server-to-client notifications (no matching `id`).
                let resp_id = val.get("id").and_then(Value::as_u64);
                if resp_id != Some(id) {
                    continue;
                }
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP error");
                    return Err(StdioRequestError::Protocol(format!(
                        "MCP {method} error: {msg}"
                    )));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        };

        tokio::time::timeout(timeout, read_fut)
            .await
            .map_err(|_| {
                StdioRequestError::Transport(format!(
                    "MCP {method} timed out after {}s",
                    timeout.as_secs()
                ))
            })?
    }
}

struct HttpConnection {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
}

impl HttpConnection {
    async fn send_raw(
        &mut self,
        payload: &Value,
        expect_id: Option<u64>,
        timeout: Duration,
        upstream_rules: Option<ProxyRuntimeRules>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Value, String> {
        let (target, path_query, host_hdr) = parse_http_url(&self.url)?;
        let body = serde_json::to_string(payload)
            .map_err(|e| format!("serialize MCP HTTP request failed: {e}"))?;
        let mut wire = format!(
            "POST {path_query} HTTP/1.1\r\nHost: {host_hdr}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nConnection: close\r\n"
        );
        if let Some(sid) = self.session_id.as_deref() {
            wire.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        for (k, v) in &self.headers {
            if k.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                continue;
            }
            wire.push_str(&format!("{k}: {v}\r\n"));
        }
        wire.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));

        let outcome = send_raw_request(
            &target,
            wire.as_bytes(),
            "POST",
            SendOptions {
                timeout,
                strict_tls: false,
                upstream_rules,
            },
            cancel_rx,
        )
        .await
        .map_err(|e| format!("MCP HTTP request failed: {e}"))?;

        let head_str = String::from_utf8_lossy(&outcome.response.raw_head);
        for line in head_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("mcp-session-id")
            {
                let sid = v.trim();
                if !sid.is_empty() {
                    self.session_id = Some(sid.to_owned());
                }
            }
        }

        let status = outcome.response.status_code;
        if !(200..=299).contains(&status) {
            let preview = String::from_utf8_lossy(&outcome.response.body);
            let short: String = preview.chars().take(240).collect();
            return Err(format!("MCP HTTP {status}: {short}"));
        }

        if expect_id.is_none() || outcome.response.body.is_empty() {
            return Ok(Value::Null);
        }

        let resp_body = String::from_utf8_lossy(&outcome.response.body);
        let parsed = parse_mcp_http_body(&resp_body, expect_id)?;
        if let Some(err) = parsed.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP error");
            return Err(format!("MCP HTTP error: {msg}"));
        }
        Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
        upstream_rules: Option<ProxyRuntimeRules>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Value, String> {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send_raw(&req, Some(id), timeout, upstream_rules, cancel_rx)
            .await
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        upstream_rules: Option<ProxyRuntimeRules>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let req = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self
            .send_raw(&req, None, timeout, upstream_rules, cancel_rx)
            .await;
        Ok(())
    }
}

fn parse_mcp_http_body(body: &str, expect_id: Option<u64>) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed)
            .map_err(|e| format!("invalid MCP JSON response: {e}"));
    }
    // Streamable HTTP SSE (`event: message\ndata: {...}\n\n`)
    let mut last_json: Option<Value> = None;
    for line in trimmed.lines() {
        let l = line.trim();
        if let Some(data) = l.strip_prefix("data:") {
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                if expect_id.is_some() && val.get("id").and_then(Value::as_u64) == expect_id {
                    return Ok(val);
                }
                last_json = Some(val);
            }
        }
    }
    last_json.ok_or_else(|| "MCP HTTP response contained no JSON-RPC payload".to_owned())
}

fn parse_http_url(raw: &str) -> Result<(TargetEndpoint, String, String), String> {
    let trimmed = raw.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https".to_owned(), r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http".to_owned(), r)
    } else {
        return Err(format!(
            "MCP HTTP url must start with http:// or https://: {trimmed}"
        ));
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_query) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'?' => (&rest[..idx], format!("/{}", &rest[idx..])),
        Some(idx) => (&rest[..idx], rest[idx..].to_owned()),
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() {
        return Err(format!("MCP HTTP url missing host: {trimmed}"));
    }
    let default_port: u16 = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(bracket_rest) = authority.strip_prefix('[') {
        let Some(end) = bracket_rest.find(']') else {
            return Err(format!("invalid IPv6 host in MCP url: {trimmed}"));
        };
        let h = bracket_rest[..end].to_owned();
        let tail = &bracket_rest[end + 1..];
        let p = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port in MCP url: {trimmed}"))?
        } else {
            default_port
        };
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in MCP url: {trimmed}"))?;
        (h.to_owned(), p)
    } else {
        (authority.to_owned(), default_port)
    };
    let host_hdr = if port == default_port {
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        }
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok((TargetEndpoint { scheme, host, port }, path_query, host_hdr))
}

enum ActiveTransport {
    Stdio(Option<Box<StdioConnection>>),
    Http(HttpConnection),
}

struct ConnectedServer {
    config: McpServerConfig,
    transport: Mutex<ActiveTransport>,
    tools: Vec<McpDiscoveredTool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct McpSyncFingerprint {
    workspace_root: Option<PathBuf>,
    configs: Vec<McpServerConfig>,
}

#[derive(Default)]
struct McpInner {
    loaded_fingerprint: Option<McpSyncFingerprint>,
    servers: HashMap<String, Arc<ConnectedServer>>,
    statuses: Vec<McpServerStatus>,
    tools_by_qualified: HashMap<String, McpDiscoveredTool>,
}

/// Manages active MCP server connections, tool discovery, and tool calls for the AI agent loop.
pub struct McpManager {
    inner: Mutex<McpInner>,
    next_rpc_id: AtomicU64,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(McpInner::default()),
            next_rpc_id: AtomicU64::new(1),
        }
    }

    fn next_id(&self) -> u64 {
        self.next_rpc_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Loads `mcp.json` (global + optional trusted workspace) and synchronizes active connections.
    /// Fast no-op when the effective server configuration list and workspace root have not changed
    /// and all enabled servers remain connected.
    pub async fn sync_from_disk(
        &self,
        global_mcp_path: &Path,
        workspace_root: Option<&Path>,
        workspace_trusted: bool,
        upstream_rules: Option<ProxyRuntimeRules>,
    ) -> Vec<McpServerStatus> {
        let loaded = load_mcp_configs(global_mcp_path, workspace_root, workspace_trusted);
        let configs = loaded.servers;
        let want_fp = McpSyncFingerprint {
            workspace_root: workspace_root.map(Path::to_path_buf),
            configs: configs.clone(),
        };

        {
            let guard = self.inner.lock().await;
            let has_disconnected_enabled = guard
                .statuses
                .iter()
                .any(|s| s.enabled && !s.connected);
            if !has_disconnected_enabled && guard.loaded_fingerprint.as_ref() == Some(&want_fp) {
                return guard.statuses.clone();
            }
        }

        self.sync_configs(configs, workspace_root, upstream_rules)
            .await
    }

    /// Synchronizes directly from an in-memory list of [`McpServerConfig`] (also used by tests).
    pub async fn sync_configs(
        &self,
        configs: Vec<McpServerConfig>,
        workspace_root: Option<&Path>,
        upstream_rules: Option<ProxyRuntimeRules>,
    ) -> Vec<McpServerStatus> {
        let mut new_servers: HashMap<String, Arc<ConnectedServer>> = HashMap::new();
        let mut new_statuses: Vec<McpServerStatus> = Vec::new();
        let mut new_tools: HashMap<String, McpDiscoveredTool> = HashMap::new();

        for cfg in &configs {
            if !cfg.enabled {
                new_statuses.push(McpServerStatus {
                    name: cfg.name.clone(),
                    enabled: false,
                    connected: false,
                    tool_count: 0,
                    description: cfg.description.clone(),
                    error: None,
                });
                continue;
            }
            match self
                .connect_and_discover(cfg, workspace_root, upstream_rules.clone())
                .await
            {
                Ok(connected) => {
                    let count = connected.tools.len();
                    for tool in &connected.tools {
                        new_tools.insert(tool.qualified_name.clone(), tool.clone());
                    }
                    new_statuses.push(McpServerStatus {
                        name: cfg.name.clone(),
                        enabled: true,
                        connected: true,
                        tool_count: count,
                        description: cfg.description.clone(),
                        error: None,
                    });
                    new_servers.insert(cfg.name.clone(), Arc::new(connected));
                }
                Err(err) => {
                    new_statuses.push(McpServerStatus {
                        name: cfg.name.clone(),
                        enabled: true,
                        connected: false,
                        tool_count: 0,
                        description: cfg.description.clone(),
                        error: Some(err),
                    });
                }
            }
        }

        let mut guard = self.inner.lock().await;
        guard.loaded_fingerprint = Some(McpSyncFingerprint {
            workspace_root: workspace_root.map(Path::to_path_buf),
            configs,
        });
        guard.servers = new_servers;
        guard.statuses = new_statuses.clone();
        guard.tools_by_qualified = new_tools;
        new_statuses
    }

    async fn connect_and_discover(
        &self,
        cfg: &McpServerConfig,
        workspace_root: Option<&Path>,
        upstream_rules: Option<ProxyRuntimeRules>,
    ) -> Result<ConnectedServer, String> {
        let timeout = Duration::from_secs(cfg.timeout_secs.min(30));
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "FloatSuite",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let (transport, tools_val) = match &cfg.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let resolved_cwd: Option<PathBuf> = match cwd.as_deref() {
                    Some(c) => {
                        let p = PathBuf::from(c);
                        if p.is_absolute() {
                            Some(p)
                        } else {
                            workspace_root.map(|ws| ws.join(p))
                        }
                    }
                    None => workspace_root.map(Path::to_path_buf),
                };
                let mut conn =
                    StdioConnection::spawn(command, args, env, resolved_cwd.as_deref()).await?;
                let _ = conn
                    .request(self.next_id(), "initialize", init_params, timeout)
                    .await
                    .map_err(StdioRequestError::into_message)?;
                conn.send_message(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized",
                    "params": {},
                }))
                .await?;
                let tools_res = conn
                    .request(self.next_id(), "tools/list", json!({}), timeout)
                    .await
                    .map_err(StdioRequestError::into_message)?;
                (ActiveTransport::Stdio(Some(Box::new(conn))), tools_res)
            }
            McpTransportConfig::Http { url, headers } => {
                let mut conn = HttpConnection {
                    url: url.clone(),
                    headers: headers.clone(),
                    session_id: None,
                };
                let _ = conn
                    .request(
                        self.next_id(),
                        "initialize",
                        init_params,
                        timeout,
                        upstream_rules.clone(),
                        cancel_rx.clone(),
                    )
                    .await?;
                conn.notify(
                    "notifications/initialized",
                    json!({}),
                    timeout,
                    upstream_rules.clone(),
                    cancel_rx.clone(),
                )
                .await?;
                let tools_res = conn
                    .request(
                        self.next_id(),
                        "tools/list",
                        json!({}),
                        timeout,
                        upstream_rules,
                        cancel_rx,
                    )
                    .await?;
                (ActiveTransport::Http(conn), tools_res)
            }
        };

        let mut tools = Vec::new();
        if let Some(arr) = tools_val.get("tools").and_then(Value::as_array) {
            for entry in arr {
                let Some(tname) = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let desc = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let schema = entry
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                tools.push(McpDiscoveredTool {
                    qualified_name: make_qualified_mcp_tool_name(&cfg.name, tname),
                    server_name: cfg.name.clone(),
                    tool_name: tname.to_owned(),
                    description: desc,
                    input_schema: schema,
                });
            }
        }

        Ok(ConnectedServer {
            config: cfg.clone(),
            transport: Mutex::new(transport),
            tools,
        })
    }

    /// Returns OpenAI Function Calling tool definitions for all currently connected MCP tools.
    pub async fn openai_tool_definitions(&self) -> Vec<Value> {
        let guard = self.inner.lock().await;
        let mut names: Vec<&String> = guard.tools_by_qualified.keys().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|k| guard.tools_by_qualified.get(k))
            .map(McpDiscoveredTool::to_openai_tool_json)
            .collect()
    }

    /// Calls a connected MCP tool (`mcp__<server>__<tool>`) and returns a standard [`AiToolOutcome`].
    pub async fn call_tool(
        &self,
        qualified_name: &str,
        raw_arguments: &str,
        upstream_rules: Option<ProxyRuntimeRules>,
        cancel_rx: watch::Receiver<bool>,
    ) -> AiToolOutcome {
        let (server, tool_meta) = {
            let guard = self.inner.lock().await;
            let Some(meta) = guard.tools_by_qualified.get(qualified_name).cloned() else {
                return AiToolOutcome {
                    ok: false,
                    summary: format!("MCP {qualified_name}"),
                    output_preview: "未找到 MCP 工具".to_owned(),
                    tool_result: format!(
                        "Error: MCP tool '{qualified_name}' is not connected or does not exist."
                    ),
                    mutated_path: None,
                };
            };
            let Some(srv) = guard.servers.get(&meta.server_name).cloned() else {
                return AiToolOutcome {
                    ok: false,
                    summary: format!("MCP {} · {}", meta.server_name, meta.tool_name),
                    output_preview: "MCP 服务未连接".to_owned(),
                    tool_result: format!(
                        "Error: MCP server '{}' is not connected.",
                        meta.server_name
                    ),
                    mutated_path: None,
                };
            };
            (srv, meta)
        };

        let summary = format!("MCP {} · {}", tool_meta.server_name, tool_meta.tool_name);
        let parsed_args: Value = if raw_arguments.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(raw_arguments) {
                Ok(v) if v.is_object() => v,
                Ok(_) => json!({}),
                Err(err) => {
                    return AiToolOutcome {
                        ok: false,
                        summary,
                        output_preview: "参数 JSON 无效".to_owned(),
                        tool_result: format!("Error: invalid JSON arguments: {err}"),
                        mutated_path: None,
                    };
                }
            }
        };

        let timeout = Duration::from_secs(server.config.timeout_secs);
        let params = json!({
            "name": tool_meta.tool_name,
            "arguments": parsed_args,
        });
        let rpc_id = self.next_id();

        let mut disconnect_reason: Option<String> = None;
        let call_res = {
            let mut transport = server.transport.lock().await;
            match &mut *transport {
                ActiveTransport::Stdio(conn_slot) => {
                    if let Some(conn) = conn_slot.as_mut() {
                        let mut c_watch = cancel_rx.clone();
                        let stdio_res = tokio::select! {
                            res = conn.request(rpc_id, "tools/call", params, timeout) => res,
                            _ = async {
                                while !*c_watch.borrow() {
                                    if c_watch.changed().await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                }
                            } => Err(StdioRequestError::Transport("MCP tool call cancelled".to_owned())),
                        };
                        match stdio_res {
                            Ok(val) => Ok(val),
                            Err(StdioRequestError::Protocol(msg)) => Err(msg),
                            Err(StdioRequestError::Transport(msg)) => {
                                // Drop the stdio child immediately so partial reads/writes can
                                // never desync JSON-RPC framing on subsequent calls.
                                let _ = conn_slot.take();
                                disconnect_reason = Some(msg.clone());
                                Err(msg)
                            }
                        }
                    } else {
                        Err(format!(
                            "MCP server '{}' stdio transport disconnected",
                            tool_meta.server_name
                        ))
                    }
                }
                ActiveTransport::Http(conn) => {
                    conn.request(
                        rpc_id,
                        "tools/call",
                        params,
                        timeout,
                        upstream_rules,
                        cancel_rx,
                    )
                    .await
                }
            }
        };

        if let Some(reason) = disconnect_reason {
            let mut guard = self.inner.lock().await;
            let same_server = guard
                .servers
                .get(&tool_meta.server_name)
                .is_some_and(|cur| Arc::ptr_eq(cur, &server));
            if same_server {
                guard.servers.remove(&tool_meta.server_name);
                guard
                    .tools_by_qualified
                    .retain(|_, t| t.server_name != tool_meta.server_name);
                if let Some(st) = guard
                    .statuses
                    .iter_mut()
                    .find(|s| s.name == tool_meta.server_name)
                {
                    st.connected = false;
                    st.tool_count = 0;
                    st.error = Some(reason);
                }
            }
        }

        match call_res {
            Ok(result) => format_mcp_tool_result(summary, &result),
            Err(err) => AiToolOutcome {
                ok: false,
                summary,
                output_preview: truncate_chars(&err, 72),
                tool_result: format!("Error: {err}"),
                mutated_path: None,
            },
        }
    }
}

fn format_mcp_tool_result(summary: String, result: &Value) -> AiToolOutcome {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for item in arr {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("text");
            match kind {
                "text" => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t.to_owned());
                    }
                }
                "image" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/*");
                    parts.push(format!("[MCP image: {mime}]"));
                }
                "resource" => {
                    if let Some(text) = item
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                    {
                        parts.push(text.to_owned());
                    } else if let Some(uri) = item
                        .get("resource")
                        .and_then(|r| r.get("uri"))
                        .and_then(Value::as_str)
                    {
                        parts.push(format!("[MCP resource: {uri}]"));
                    }
                }
                _ => {
                    parts.push(item.to_string());
                }
            }
        }
    }
    let mut text = if parts.is_empty() {
        serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
    } else {
        parts.join("\n")
    };
    if text.len() > MAX_MCP_TOOL_RESULT_BYTES {
        let mut end = MAX_MCP_TOOL_RESULT_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        let omitted = text.len().saturating_sub(end);
        text.truncate(end);
        text.push_str(&format!(
            "\n... (MCP tool output truncated at 64 KiB; {omitted} bytes omitted)"
        ));
    }
    let first_line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(if is_error { "失败" } else { "完成" });
    AiToolOutcome {
        ok: !is_error,
        summary,
        output_preview: truncate_chars(first_line.trim(), 72),
        tool_result: text,
        mutated_path: None,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn http_mcp_transport_initializes_discovers_and_calls_tool_over_json_and_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock mcp http");
        let port = listener.local_addr().expect("addr").port();

        let srv = std::thread::spawn(move || {
            for step in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let id = parsed.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");

                let resp = match method {
                    "initialize" => {
                        let b = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "mock-http", "version": "1.0" }
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        )
                    }
                    "notifications/initialized" => {
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    }
                    "tools/list" => {
                        let b = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping_host",
                                    "description": "Echo host",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": { "host": { "type": "string" } },
                                        "required": ["host"]
                                    }
                                }]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        )
                    }
                    "tools/call" => {
                        assert!(
                            req.contains("Mcp-Session-Id: sess-42"),
                            "must forward Mcp-Session-Id header on subsequent calls"
                        );
                        let host = parsed["params"]["arguments"]["host"]
                            .as_str()
                            .unwrap_or("");
                        let sse = format!(
                            "event: message\ndata: {}\n\n",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": format!("pong:{host}:{step}") }]
                                }
                            })
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                            sse.len()
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned(),
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(async {
            let mgr = McpManager::new();
            let statuses = mgr
                .sync_configs(
                    vec![McpServerConfig {
                        name: "demo-http".to_owned(),
                        transport: McpTransportConfig::Http {
                            url: format!("http://127.0.0.1:{port}/mcp"),
                            headers: BTreeMap::new(),
                        },
                        description: "Mock HTTP MCP".to_owned(),
                        enabled: true,
                        timeout_secs: 10,
                    }],
                    None,
                    None,
                )
                .await;
            assert_eq!(statuses.len(), 1);
            assert!(statuses[0].connected, "expected connected: {:?}", statuses[0]);
            assert_eq!(statuses[0].tool_count, 1);

            let defs = mgr.openai_tool_definitions().await;
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0]["function"]["name"], "mcp__demo-http__ping_host");

            let (_tx, rx) = watch::channel(false);
            let out = mgr
                .call_tool(
                    "mcp__demo-http__ping_host",
                    r#"{"host":"10.66.66.2"}"#,
                    None,
                    rx,
                )
                .await;
            assert!(out.ok, "expected ok: {out:?}");
            assert!(out.tool_result.contains("pong:10.66.66.2"));
        });
        let _ = srv.join();
    }

    #[test]
    fn parse_http_url_handles_query_without_slash_and_ipv6() {
        let (target, pq, host_hdr) =
            parse_http_url("http://127.0.0.1:8080?k=1").expect("parse query-only url");
        assert_eq!(target.scheme, "http");
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 8080);
        assert_eq!(pq, "/?k=1");
        assert_eq!(host_hdr, "127.0.0.1:8080");

        let (t6, pq6, hdr6) =
            parse_http_url("https://[::1]:8443?token=abc#frag").expect("parse ipv6 query url");
        assert_eq!(t6.scheme, "https");
        assert_eq!(t6.host, "::1");
        assert_eq!(t6.port, 8443);
        assert_eq!(pq6, "/?token=abc");
        assert_eq!(hdr6, "[::1]:8443");
    }

    #[cfg(unix)]
    #[test]
    fn sync_from_disk_resyncs_on_workspace_change_transient_failure_and_stdio_cancel() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let ws_a = dir.path().join("ws_a");
        let ws_b = dir.path().join("ws_b");
        fs::create_dir_all(&ws_a).expect("mkdir a");
        fs::create_dir_all(&ws_b).expect("mkdir b");

        // Tiny POSIX sh mock MCP stdio server:
        // - If `fail_once.flag` exists, removes it and exits 1 (simulating transient error).
        // - Reports its `pwd` on `echo_cwd`.
        // - Sleeps 2s on `slow_op` so cancellation interrupts mid-request.
        let fail_flag = dir.path().join("fail_once.flag");
        fs::write(&fail_flag, "1").expect("write flag");
        let script_path = dir.path().join("mock_mcp.sh");
        let script = format!(
            r#"#!/bin/sh
if [ -f "{flag}" ]; then
  rm -f "{flag}"
  exit 1
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}}}}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"echo_cwd","description":"cwd","inputSchema":{{"type":"object","properties":{{}}}}}},{{"name":"slow_op","description":"slow","inputSchema":{{"type":"object","properties":{{}}}}}}]}}}}\n' "$id"
      ;;
    *'"name":"echo_cwd"'*)
      cwd=$(pwd)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"cwd:%s"}}]}}}}\n' "$id" "$cwd"
      ;;
    *'"name":"slow_op"'*)
      sleep 2
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"slow-done"}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
            flag = fail_flag.display()
        );
        fs::write(&script_path, script).expect("write script");
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");

        let mcp_json = dir.path().join("mcp.json");
        fs::write(
            &mcp_json,
            json!({
                "mcpServers": {
                    "mock-stdio": {
                        "command": script_path.to_string_lossy(),
                        "args": []
                    }
                }
            })
            .to_string(),
        )
        .expect("write mcp.json");

        let rt = tokio::runtime::Runtime::new().expect("rt");
        rt.block_on(async {
            let mgr = McpManager::new();

            // 1) First sync fails transiently (flag present).
            let st1 = mgr.sync_from_disk(&mcp_json, Some(&ws_a), true, None).await;
            assert_eq!(st1.len(), 1);
            assert!(!st1[0].connected, "first sync should fail transiently");

            // 2) Second sync with identical mcp.json & ws_a retries because enabled server is disconnected.
            let st2 = mgr.sync_from_disk(&mcp_json, Some(&ws_a), true, None).await;
            assert!(st2[0].connected, "retry after transient error must connect: {st2:?}");

            let (_tx, rx) = watch::channel(false);
            let res_a = mgr
                .call_tool("mcp__mock-stdio__echo_cwd", "{}", None, rx.clone())
                .await;
            assert!(res_a.ok, "echo_cwd in ws_a failed: {res_a:?}");
            assert!(
                res_a.tool_result.contains("ws_a"),
                "expected ws_a cwd, got: {}",
                res_a.tool_result
            );

            // 3) Switching workspace_root to ws_b with identical mcp.json must re-sync in ws_b's cwd.
            let st3 = mgr.sync_from_disk(&mcp_json, Some(&ws_b), true, None).await;
            assert!(st3[0].connected);
            let res_b = mgr
                .call_tool("mcp__mock-stdio__echo_cwd", "{}", None, rx)
                .await;
            assert!(res_b.ok, "echo_cwd in ws_b failed: {res_b:?}");
            assert!(
                res_b.tool_result.contains("ws_b"),
                "expected ws_b cwd after workspace switch, got: {}",
                res_b.tool_result
            );

            // 4) Cancelling a slow stdio call must drop/mark server disconnected so subsequent
            //    sync + call respawns cleanly without JSON-RPC framing desync.
            let (cancel_tx, cancel_rx) = watch::channel(false);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = cancel_tx.send(true);
            });
            let cancelled = mgr
                .call_tool("mcp__mock-stdio__slow_op", "{}", None, cancel_rx)
                .await;
            assert!(!cancelled.ok);
            assert!(
                cancelled.tool_result.contains("cancelled"),
                "expected cancel error: {cancelled:?}"
            );

            // Server is marked disconnected, so sync_from_disk respawns it cleanly.
            let st4 = mgr.sync_from_disk(&mcp_json, Some(&ws_b), true, None).await;
            assert!(st4[0].connected, "sync after stdio cancel must respawn: {st4:?}");
            let (_tx2, rx2) = watch::channel(false);
            let after_cancel = mgr
                .call_tool("mcp__mock-stdio__echo_cwd", "{}", None, rx2)
                .await;
            assert!(
                after_cancel.ok && after_cancel.tool_result.contains("ws_b"),
                "valid call after cancelled stdio call must succeed cleanly: {after_cancel:?}"
            );
        });
    }
}
