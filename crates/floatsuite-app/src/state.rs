//! Application state, tab management, workspace operations, and `cpui::App` impl.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cpui::{App, AppControl, BaseColor, Color, Theme, Ui};
use floatsuite_core::http_file::{HttpFileDoc, parse_http_file, serialize_http_file};
use floatsuite_core::http_wire::{
    MAX_INLINE_EDIT_BYTES, RawHttpRequest, RawHttpResponse, RequestBody, TargetEndpoint,
    decompress_body_prefix, format_pretty_message, parse_request_head, split_head_and_body,
    to_curl_command,
};
use floatsuite_core::repeater::SendOptions;
use floatsuite_core::storage::{HistoryDetail, HistoryFilter, HistorySummary};
use floatsuite_core::workspace::{FileTreeNode, RecentWorkspaces, Workspace};
use floatsuite_proxy::{InterceptDecision, InterceptedRequest, ProxyConfig, ProxyEvent};
use floatsuite_terminal::TerminalSession;

use crate::actions::Cmd;
use crate::backend::{BackendBridge, BackendEvent};
use crate::clipboard::Clipboard;
use crate::views;

/// Active mode of the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    Files,
    Modules,
}

/// Active theme variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
}

/// Certificate format requested for export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaExportFormat {
    Pem,
    Der,
}

/// Display format for HTTP request/response bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadViewMode {
    Raw,
    Pretty,
    Headers,
}

/// Identifies the view type owned by a tab in the right-hand tab bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    History,
    Proxy,
    Repeater(u64),
    File(u64),
    Terminal(u64),
}

/// Metadata for a single tab displayed in the unified tab bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntry {
    pub id: u64,
    pub kind: TabKind,
    pub title: String,
    pub dirty: bool,
}

/// State for an open plain-text file tab.
#[derive(Debug, Clone)]
pub struct FileTabState {
    pub path: PathBuf,
    pub content: String,
    pub saved_content: String,
    pub error: Option<String>,
    pub load_failed: bool,
}

/// Recorded response entry in a Repeater tab's session history.
#[derive(Debug, Clone)]
pub struct RepeaterHistoryItem {
    pub status_code: u16,
    pub duration_ms: u64,
    pub response_len: usize,
    pub raw_response: Option<RawHttpResponse>,
    pub error: Option<String>,
}

/// State for an open `.http` Repeater tab.
#[derive(Debug, Clone)]
pub struct RepeaterTabState {
    pub path: Option<PathBuf>,
    pub scheme: String,
    pub host: String,
    pub port: String,
    pub head_text: String,
    pub body: RequestBody,
    pub raw_editor: String,
    pub auto_content_length: bool,
    pub dirty: bool,
    pub saved_snapshot: String,
    pub saved_target: TargetEndpoint,
    pub saved_auto_content_length: bool,
    pub saved_head_text: String,
    pub sending: bool,
    pub active_send_id: u64,
    pub view_mode: PayloadViewMode,
    pub history: Vec<RepeaterHistoryItem>,
    pub history_index: Option<usize>,
    pub split_size: f32,
    pub error: Option<String>,
    pub parse_failed: bool,
    pub body_preview_text: String,
    pub body_preview_notice: Option<String>,
    pub resp_view_text: String,
    pub resp_view_notice: Option<String>,
}

impl RepeaterTabState {
    /// Builds a Repeater tab state from a parsed [`HttpFileDoc`].
    pub fn from_doc(path: Option<PathBuf>, doc: HttpFileDoc) -> Self {
        let inline_editable = doc.is_inline_editable();
        let raw_editor = match &doc.body {
            RequestBody::Utf8(body) if inline_editable && body.is_empty() => doc.head_text.clone(),
            RequestBody::Utf8(body) if inline_editable => format!("{}\n\n{body}", doc.head_text),
            _ => doc.head_text.clone(),
        };
        let (body_preview_text, body_preview_notice) = if inline_editable {
            (String::new(), None)
        } else {
            format_body_protection_preview(&doc.body)
        };
        let saved_snapshot = serialize_http_file(&doc);
        Self {
            path,
            scheme: doc.target.scheme.clone(),
            host: doc.target.host.clone(),
            port: doc.target.port.to_string(),
            head_text: doc.head_text.clone(),
            body: doc.body,
            raw_editor,
            auto_content_length: doc.auto_content_length,
            dirty: false,
            saved_snapshot,
            saved_target: doc.target,
            saved_auto_content_length: doc.auto_content_length,
            saved_head_text: doc.head_text,
            sending: false,
            active_send_id: 0,
            view_mode: PayloadViewMode::Pretty,
            history: Vec::new(),
            history_index: None,
            split_size: 460.0,
            error: None,
            parse_failed: false,
            body_preview_text,
            body_preview_notice,
            resp_view_text: String::new(),
            resp_view_notice: None,
        }
    }

    /// Preserves raw contents of a malformed `.http` file without substituting a writable target.
    pub fn from_parse_error(path: PathBuf, raw_content: String, error_msg: String) -> Self {
        Self {
            path: Some(path),
            scheme: String::new(),
            host: String::new(),
            port: String::new(),
            head_text: raw_content.clone(),
            body: RequestBody::Utf8(String::new()),
            raw_editor: raw_content.clone(),
            auto_content_length: true,
            dirty: false,
            saved_snapshot: raw_content.clone(),
            saved_target: TargetEndpoint {
                scheme: String::new(),
                host: String::new(),
                port: 0,
            },
            saved_auto_content_length: true,
            saved_head_text: raw_content,
            sending: false,
            active_send_id: 0,
            view_mode: PayloadViewMode::Pretty,
            history: Vec::new(),
            history_index: None,
            split_size: 460.0,
            error: Some(error_msg),
            parse_failed: true,
            body_preview_text: String::new(),
            body_preview_notice: None,
            resp_view_text: String::new(),
            resp_view_notice: None,
        }
    }

    /// Returns `true` iff the request body is UTF-8 and within `MAX_INLINE_EDIT_BYTES`.
    pub fn is_inline_editable(&self) -> bool {
        is_inline_editable_body(&self.body)
    }

    /// Recomputes cached response preview text from the active history entry and `view_mode`.
    pub fn sync_response_view(&mut self) {
        let Some(item) = self.history_index.and_then(|idx| self.history.get(idx)) else {
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            return;
        };
        let Some(resp) = &item.raw_response else {
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            return;
        };
        let (text, notice) = format_raw_response_preview(resp, self.view_mode);
        self.resp_view_text = text;
        self.resp_view_notice = notice;
    }

    /// Moves the session history cursor by `delta` and refreshes the cached response view.
    pub fn step_history(&mut self, delta: isize) {
        if self.history.is_empty() {
            self.history_index = None;
            self.sync_response_view();
            return;
        }
        let cur = self.history_index.unwrap_or(self.history.len() - 1) as isize;
        let max_idx = (self.history.len() - 1) as isize;
        let next = (cur + delta).clamp(0, max_idx) as usize;
        if self.history_index != Some(next) {
            self.history_index = Some(next);
            self.error = self.history[next].error.clone();
            self.sync_response_view();
        }
    }

    /// Parses and validates `self.port` against `self.scheme`.
    ///
    /// Empty input defaults to `80` for `http` and `443` for `https`; non-empty invalid
    /// values (`"0"`, non-digits, `> 65535`) return an error instead of falling back.
    pub fn parse_port(&self) -> Result<u16, String> {
        let trimmed = self.port.trim();
        if trimmed.is_empty() {
            return Ok(if self.scheme.eq_ignore_ascii_case("http") {
                80
            } else {
                443
            });
        }
        let port = trimmed
            .parse::<u16>()
            .map_err(|_| format!("无效端口号: {trimmed}（请输入 1-65535）"))?;
        if port == 0 {
            return Err("无效端口号: 0（请输入 1-65535）".to_owned());
        }
        Ok(port)
    }

    /// Validates scheme, host, and port editor fields and returns the target endpoint.
    pub fn validated_target(&self) -> Result<TargetEndpoint, String> {
        let scheme = self.scheme.trim().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!("不支持的协议: {scheme}"));
        }
        let host = self.host.trim();
        if host.is_empty() {
            return Err("目标 Host 不能为空".to_owned());
        }
        let port = self.parse_port()?;
        Ok(TargetEndpoint {
            scheme,
            host: host.to_owned(),
            port,
        })
    }

    /// Returns the normalized target endpoint from current editor fields.
    pub fn current_target(&self) -> TargetEndpoint {
        let port = self.parse_port().unwrap_or_else(|_| {
            if self.scheme.eq_ignore_ascii_case("http") {
                80
            } else {
                443
            }
        });
        TargetEndpoint {
            scheme: self.scheme.trim().to_ascii_lowercase(),
            host: self.host.trim().to_owned(),
            port,
        }
    }

    /// Computes whether the Repeater tab has unsaved edits without cloning or base64-encoding
    /// binary or oversized bodies.
    pub fn compute_dirty(&self) -> bool {
        if self.is_inline_editable() {
            serialize_http_file(&self.to_doc()) != self.saved_snapshot
        } else {
            self.current_target() != self.saved_target
                || self.auto_content_length != self.saved_auto_content_length
                || self.head_text != self.saved_head_text
        }
    }

    /// Updates saved metadata snapshots after writing the `.http` file to disk.
    pub fn mark_saved(&mut self, doc: &HttpFileDoc, serialized: String) {
        self.saved_snapshot = serialized;
        self.saved_target = doc.target.clone();
        self.saved_auto_content_length = doc.auto_content_length;
        self.saved_head_text = doc.head_text.clone();
        self.dirty = false;
        self.error = None;
    }

    /// Converts the current editor fields into an [`HttpFileDoc`].
    pub fn to_doc(&self) -> HttpFileDoc {
        let target = self.current_target();
        let (head_text, body) = match &self.body {
            RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES => {
                let (h, b) = split_head_and_body_str(&self.raw_editor);
                (h, RequestBody::Utf8(b))
            }
            RequestBody::RawBytes(bytes) => {
                (self.head_text.clone(), RequestBody::RawBytes(bytes.clone()))
            }
            RequestBody::Utf8(s) => (self.head_text.clone(), RequestBody::Utf8(s.clone())),
        };
        HttpFileDoc {
            target,
            auto_content_length: self.auto_content_length,
            head_text,
            body,
        }
    }
}

/// State for an interactive PTY terminal instance (Tab or bottom drawer).
pub struct TerminalTabState {
    pub id: u64,
    pub title: String,
    pub cwd: PathBuf,
    pub session: Option<TerminalSession>,
    pub error: Option<String>,
    pub scrollback_offset: usize,
    pub last_grid_size: (u16, u16),
}

/// State for the Proxy view and bottom sidebar summary card.
#[derive(Debug, Clone)]
pub struct ProxyState {
    pub running: bool,
    pub bound_addr: Option<String>,
    pub listen_addr_input: String,
    pub intercept_enabled: bool,
    pub auto_content_length: bool,
    pub strict_upstream_tls: bool,
    pub queue: Vec<InterceptedRequest>,
    pub editor_req_id: Option<u64>,
    pub editor_head: String,
    pub editor_body: RequestBody,
    pub editor_unified: String,
    pub editor_body_preview: String,
    pub editor_body_notice: Option<String>,
    pub editor_split_size: f32,
    pub editor_dirty: bool,
    pub last_error: Option<String>,
    pub summary_expanded: bool,
}

impl ProxyState {
    /// Returns `true` iff the intercepted request body is inline editable as UTF-8.
    pub fn is_inline_editable(&self) -> bool {
        is_inline_editable_body(&self.editor_body)
    }

    fn clear_editor(&mut self) {
        self.editor_req_id = None;
        self.editor_head.clear();
        self.editor_body = RequestBody::Utf8(String::new());
        self.editor_unified.clear();
        self.editor_body_preview.clear();
        self.editor_body_notice = None;
        self.editor_dirty = false;
    }
}

impl Default for ProxyState {
    fn default() -> Self {
        Self {
            running: false,
            bound_addr: None,
            listen_addr_input: "127.0.0.1:8080".to_owned(),
            intercept_enabled: false,
            auto_content_length: true,
            strict_upstream_tls: false,
            queue: Vec::new(),
            editor_req_id: None,
            editor_head: String::new(),
            editor_body: RequestBody::Utf8(String::new()),
            editor_unified: String::new(),
            editor_body_preview: String::new(),
            editor_body_notice: None,
            editor_split_size: 200.0,
            editor_dirty: false,
            last_error: None,
            summary_expanded: true,
        }
    }
}

/// State for the History view.
#[derive(Debug, Clone)]
pub struct HistoryState {
    pub filter: HistoryFilter,
    pub method_filter: String,
    pub status_filter: String,
    pub rows: Vec<HistorySummary>,
    pub total_count: usize,
    pub selected_id: Option<i64>,
    pub selected_detail: Option<HistoryDetail>,
    pub req_view: PayloadViewMode,
    pub resp_view: PayloadViewMode,
    pub req_inspector_text: String,
    pub req_inspector_notice: Option<String>,
    pub resp_inspector_text: String,
    pub resp_inspector_notice: Option<String>,
    pub search_due_at: Option<Duration>,
    pub pending_send_repeater_id: Option<i64>,
    pub split_size: f32,
    pub last_error: Option<String>,
}

impl Default for HistoryState {
    fn default() -> Self {
        Self {
            filter: HistoryFilter::default(),
            method_filter: "ALL".to_owned(),
            status_filter: "ALL".to_owned(),
            rows: Vec::new(),
            total_count: 0,
            selected_id: None,
            selected_detail: None,
            req_view: PayloadViewMode::Pretty,
            resp_view: PayloadViewMode::Pretty,
            req_inspector_text: String::new(),
            req_inspector_notice: None,
            resp_inspector_text: String::new(),
            resp_inspector_notice: None,
            search_due_at: None,
            pending_send_repeater_id: None,
            split_size: 260.0,
            last_error: None,
        }
    }
}

/// Builds the Winc-inspired light or dark theme for FloatSuite.
pub fn build_theme(mode: ThemeMode) -> Theme {
    match mode {
        ThemeMode::Light => Theme::light()
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(0x2563eb))
            .with_font_size(14.0)
            .with_radius(6.0),
        ThemeMode::Dark => Theme::dark()
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(0x3b82f6))
            .with_font_size(14.0)
            .with_radius(6.0),
    }
}

/// Root `cpui::App` hosting the Winc-style FloatSuite workbench.
pub struct FloatSuiteApp {
    pub workspace: Option<Workspace>,
    pub file_tree: Vec<FileTreeNode>,
    pub tree_selected: Option<PathBuf>,
    pub tree_expanded: BTreeSet<PathBuf>,
    pub recent_workspaces: Vec<PathBuf>,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    pub sidebar_mode: SidebarMode,
    pub tabs: Vec<TabEntry>,
    pub active_tab_id: Option<u64>,
    next_tab_id: u64,
    pub files: HashMap<u64, FileTabState>,
    pub repeaters: HashMap<u64, RepeaterTabState>,
    pub terminals: HashMap<u64, TerminalTabState>,
    pub bottom_terminal_open: bool,
    pub bottom_terminal_height: f32,
    pub bottom_terminal: Option<TerminalTabState>,
    pub proxy: ProxyState,
    pub history: HistoryState,
    pub active_history_req_id: u64,
    pub theme_mode: ThemeMode,
    pub status_message: Option<String>,
    pub pending_ca_export_format: Option<CaExportFormat>,
    pub backend: BackendBridge,
    pub clipboard: Clipboard,
    temp_config_dir: Option<PathBuf>,
}

impl Default for FloatSuiteApp {
    fn default() -> Self {
        Self::new()
    }
}

impl FloatSuiteApp {
    /// Creates the production app using the user's OS config directory (`floatsuite/`).
    ///
    /// If `recent.json` references an existing directory, it is reopened automatically.
    pub fn new() -> Self {
        let config_dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("floatsuite");
        let recent = RecentWorkspaces::load(&config_dir);
        let mut app = Self::with_config_dir(config_dir, Clipboard::new(), None);
        app.recent_workspaces = recent.paths;
        if let Some(last) = app.recent_workspaces.iter().find(|p| p.is_dir()).cloned() {
            let _ = app.open_workspace(last);
        }
        app
    }

    /// Creates an isolated app instance for `cpui-test::Harness` without touching `~/.config/floatsuite`.
    pub fn new_headless_for_test(workspace_dir: Option<PathBuf>) -> Self {
        static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let temp_config = std::env::temp_dir().join(format!(
            "floatsuite-test-cfg-{}-{id}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&temp_config);

        let mut app = Self::with_config_dir(
            temp_config.clone(),
            Clipboard::new_headless(),
            Some(temp_config),
        );
        if let Some(dir) = workspace_dir {
            app.open_workspace(dir).expect("open test workspace");
        }
        app
    }

    fn with_config_dir(
        config_dir: PathBuf,
        clipboard: Clipboard,
        temp_config_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            workspace: None,
            file_tree: Vec::new(),
            tree_selected: None,
            tree_expanded: BTreeSet::new(),
            recent_workspaces: Vec::new(),
            sidebar_visible: true,
            sidebar_width: 240.0,
            sidebar_mode: SidebarMode::Files,
            tabs: Vec::new(),
            active_tab_id: None,
            next_tab_id: 1,
            files: HashMap::new(),
            repeaters: HashMap::new(),
            terminals: HashMap::new(),
            bottom_terminal_open: false,
            bottom_terminal_height: 220.0,
            bottom_terminal: None,
            proxy: ProxyState::default(),
            history: HistoryState::default(),
            active_history_req_id: 0,
            theme_mode: ThemeMode::Light,
            status_message: None,
            pending_ca_export_format: None,
            backend: BackendBridge::new(config_dir),
            clipboard,
            temp_config_dir,
        }
    }

    /// Drains any pending backend events (also invoked automatically in `App::update`).
    pub fn poll_backend(&mut self) {
        self.process_backend_events();
    }

    /// Opens a workspace directory, initializes its SQLite `HistoryStore`, scans the file tree,
    /// and ensures the default `History` tab exists.
    pub fn open_workspace(&mut self, root: PathBuf) -> Result<(), String> {
        let ws = Workspace::open(root.clone()).map_err(|err| format!("打开工作区失败: {err}"))?;
        let tree = ws
            .scan_tree()
            .map_err(|err| format!("扫描文件树失败: {err}"))?;
        self.backend.open_workspace_store(&ws)?;
        let mut expanded = BTreeSet::new();
        for node in &tree {
            if node.is_dir && node.name.eq_ignore_ascii_case("repeater") {
                expanded.insert(node.path.clone());
            }
        }

        if let Ok(recent) = RecentWorkspaces::record_and_save(self.backend.config_dir(), root) {
            self.recent_workspaces = recent.paths;
        }

        self.proxy.running = false;
        self.proxy.bound_addr = None;
        self.proxy.listen_addr_input = ws.config.listen_addr.clone();
        self.proxy.intercept_enabled = ws.config.intercept_on_start;
        self.backend
            .set_intercept_enabled(self.proxy.intercept_enabled);
        self.proxy.strict_upstream_tls = ws.config.strict_upstream_tls;
        self.proxy.queue.clear();
        self.proxy.clear_editor();
        self.proxy.last_error = None;

        self.history = HistoryState::default();
        self.active_history_req_id = 0;
        self.files.clear();
        self.repeaters.clear();
        self.terminals.clear();
        self.tabs.clear();
        self.active_tab_id = None;
        self.bottom_terminal = None;
        self.bottom_terminal_open = false;

        self.workspace = Some(ws);
        self.file_tree = tree;
        self.tree_selected = None;
        self.tree_expanded = expanded;

        self.open_history_tab();
        self.active_history_req_id = self.backend.query_history(self.history.filter.clone());
        self.backend.refresh_history_count();
        self.status_message = Some("工作区已打开".to_owned());
        Ok(())
    }

    /// Rescans the workspace directory tree on demand.
    pub fn refresh_file_tree(&mut self) {
        let Some(ws) = &self.workspace else {
            return;
        };
        match ws.scan_tree() {
            Ok(tree) => {
                self.file_tree = tree;
            }
            Err(err) => {
                self.status_message = Some(format!("刷新文件树失败: {err}"));
            }
        }
    }

    /// Returns the working directory for newly spawned terminals.
    pub fn terminal_cwd(&self) -> PathBuf {
        self.workspace
            .as_ref()
            .map(|ws| ws.root.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn alloc_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        id
    }

    /// Focuses or creates the singleton History tab.
    pub fn open_history_tab(&mut self) {
        if let Some(tab) = self.tabs.iter().find(|t| t.kind == TabKind::History) {
            self.active_tab_id = Some(tab.id);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::History,
            title: "History".to_owned(),
            dirty: false,
        });
        self.active_tab_id = Some(id);
    }

    /// Focuses or creates the singleton Proxy tab.
    pub fn open_proxy_tab(&mut self) {
        if let Some(tab) = self.tabs.iter().find(|t| t.kind == TabKind::Proxy) {
            self.active_tab_id = Some(tab.id);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::Proxy,
            title: "Proxy".to_owned(),
            dirty: false,
        });
        self.active_tab_id = Some(id);
    }

    /// Opens a workspace file: `.http` files open as Repeater tabs, all others as File tabs.
    pub fn open_path(&mut self, path: PathBuf) {
        let is_http = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
        if is_http {
            self.open_repeater_file(path);
        } else {
            self.open_file_tab(path);
        }
    }

    /// Opens a plain-text file tab (or focuses it if already open).
    pub fn open_file_tab(&mut self, path: PathBuf) {
        if let Some((&tab_id, _)) = self.files.iter().find(|(_, st)| st.path == path) {
            self.active_tab_id = Some(tab_id);
            return;
        }
        let title = file_label(&path);
        let (content, error, load_failed) = match fs::read_to_string(&path) {
            Ok(text) => (text, None, false),
            Err(err) => (String::new(), Some(format!("读取文件失败: {err}")), true),
        };
        let id = self.alloc_tab_id();
        self.files.insert(
            id,
            FileTabState {
                path,
                saved_content: content.clone(),
                content,
                error,
                load_failed,
            },
        );
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::File(id),
            title,
            dirty: false,
        });
        self.active_tab_id = Some(id);
    }

    /// Opens a `.http` file as a Repeater tab (or focuses it if already open).
    pub fn open_repeater_file(&mut self, path: PathBuf) {
        if let Some((&tab_id, _)) = self.repeaters.iter().find(|(_, st)| st.path.as_ref() == Some(&path))
        {
            self.active_tab_id = Some(tab_id);
            return;
        }
        let title = file_label(&path);
        let state = match fs::read_to_string(&path) {
            Ok(content) => match parse_http_file(&content) {
                Ok(doc) => RepeaterTabState::from_doc(Some(path), doc),
                Err(err) => {
                    let msg = format!(".http 文件解析失败（已阻止保存覆盖）: {err}");
                    self.status_message = Some(msg.clone());
                    RepeaterTabState::from_parse_error(path, content, msg)
                }
            },
            Err(err) => {
                self.status_message = Some(format!("读取 .http 文件失败: {err}"));
                return;
            }
        };
        let id = self.alloc_tab_id();
        self.repeaters.insert(id, state);
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::Repeater(id),
            title,
            dirty: false,
        });
        self.active_tab_id = Some(id);
    }

    /// Creates a new `.http` Repeater request inside `<workspace>/repeater/` and opens it.
    pub fn new_repeater_tab(&mut self) {
        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "example.com".to_owned(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "GET / HTTP/1.1\nHost: example.com".to_owned(),
            body: RequestBody::Utf8(String::new()),
        };
        if let Some(ws) = &self.workspace
            && let Ok(path) = ws.create_repeater_file("request", &doc)
        {
            let repeater_dir = ws.root.join("repeater");
            self.refresh_file_tree();
            self.tree_expanded.insert(repeater_dir);
            self.open_repeater_file(path);
            return;
        }
        let id = self.alloc_tab_id();
        self.repeaters
            .insert(id, RepeaterTabState::from_doc(None, doc));
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::Repeater(id),
            title: "untitled.http".to_owned(),
            dirty: true,
        });
        self.active_tab_id = Some(id);
    }

    /// Opens a new Terminal tab running a shell in the workspace directory.
    pub fn open_terminal_tab(&mut self) {
        let cwd = self.terminal_cwd();
        let id = self.alloc_tab_id();
        let term = self.create_terminal_state(id, "Terminal".to_owned(), cwd);
        self.terminals.insert(id, term);
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::Terminal(id),
            title: "Terminal".to_owned(),
            dirty: false,
        });
        self.active_tab_id = Some(id);
    }

    /// Toggles the bottom terminal drawer, spawning its PTY on first open.
    pub fn toggle_bottom_terminal(&mut self) {
        self.bottom_terminal_open = !self.bottom_terminal_open;
        if self.bottom_terminal_open && self.bottom_terminal.is_none() {
            let cwd = self.terminal_cwd();
            self.bottom_terminal = Some(self.create_terminal_state(0, "Terminal".to_owned(), cwd));
        }
    }

    /// Respawns the bottom terminal or a terminal tab session.
    pub fn respawn_terminal(&mut self, term: &mut TerminalTabState) {
        let cwd = term.cwd.clone();
        match self.backend.spawn_terminal(cwd, 24, 80) {
            Ok(session) => {
                term.session = Some(session);
                term.error = None;
                term.scrollback_offset = 0;
                term.last_grid_size = (24, 80);
            }
            Err(err) => {
                term.session = None;
                term.error = Some(err);
            }
        }
    }

    fn create_terminal_state(&self, id: u64, title: String, cwd: PathBuf) -> TerminalTabState {
        let (session, error) = match self.backend.spawn_terminal(cwd.clone(), 24, 80) {
            Ok(s) => (Some(s), None),
            Err(err) => (None, Some(err)),
        };
        TerminalTabState {
            id,
            title,
            cwd,
            session,
            error,
            scrollback_offset: 0,
            last_grid_size: (24, 80),
        }
    }

    /// Saves the currently active File or Repeater tab to disk.
    pub fn save_active_tab(&mut self) {
        let Some(active_id) = self.active_tab_id else {
            return;
        };
        let Some(kind) = self.tabs.iter().find(|t| t.id == active_id).map(|t| t.kind) else {
            return;
        };
        match kind {
            TabKind::File(id) => {
                let mut saved_label = None;
                let mut blocked_msg = None;
                if let Some(file) = self.files.get_mut(&id) {
                    if file.load_failed {
                        let msg = "当前文件读取失败，已阻止保存以避免覆盖原文件".to_owned();
                        file.error = Some(msg.clone());
                        blocked_msg = Some(msg);
                    } else {
                        match fs::write(&file.path, &file.content) {
                            Ok(()) => {
                                file.saved_content = file.content.clone();
                                file.error = None;
                                saved_label = Some(file_label(&file.path));
                            }
                            Err(err) => {
                                file.error = Some(format!("保存失败: {err}"));
                            }
                        }
                    }
                }
                if let Some(msg) = blocked_msg {
                    self.status_message = Some(msg);
                } else if let Some(label) = saved_label {
                    self.set_tab_dirty(active_id, false);
                    self.status_message = Some(format!("已保存 {label}"));
                }
            }
            TabKind::Repeater(id) => {
                let mut saved_existing: Option<String> = None;
                let mut saved_new: Option<String> = None;
                let mut blocked_msg: Option<String> = None;
                let workspace_opt = self.workspace.as_ref();
                if let Some(rep) = self.repeaters.get_mut(&id) {
                    if rep.parse_failed {
                        let msg =
                            "当前 .http 文件解析失败，已阻止保存以避免覆盖原文件".to_owned();
                        rep.error = Some(msg.clone());
                        blocked_msg = Some(msg);
                    } else {
                        let doc = rep.to_doc();
                        let serialized = serialize_http_file(&doc);
                        if let Some(path) = rep.path.clone() {
                            match fs::write(&path, &serialized) {
                                Ok(()) => {
                                    rep.mark_saved(&doc, serialized);
                                    saved_existing = Some(file_label(&path));
                                }
                                Err(err) => {
                                    rep.error = Some(format!("保存失败: {err}"));
                                }
                            }
                        } else if let Some(ws) = workspace_opt {
                            match ws.create_repeater_file("request", &doc) {
                                Ok(path) => {
                                    let label = file_label(&path);
                                    rep.path = Some(path);
                                    rep.mark_saved(&doc, serialized);
                                    saved_new = Some(label);
                                }
                                Err(err) => {
                                    rep.error = Some(format!("保存失败: {err}"));
                                }
                            }
                        }
                    }
                }
                if let Some(msg) = blocked_msg {
                    self.status_message = Some(msg);
                } else if let Some(label) = saved_existing {
                    self.set_tab_dirty(active_id, false);
                    self.status_message = Some(format!("已保存 {label}"));
                } else if let Some(label) = saved_new {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active_id) {
                        tab.title = label.clone();
                        tab.dirty = false;
                    }
                    self.refresh_file_tree();
                    self.status_message = Some(format!("已保存 {label}"));
                }
            }
            TabKind::History | TabKind::Proxy | TabKind::Terminal(_) => {}
        }
    }

    /// Closes a tab by ID and updates `active_tab_id` cleanly.
    pub fn close_tab(&mut self, tab_id: u64) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let removed = self.tabs.remove(pos);
        match removed.kind {
            TabKind::File(id) => {
                self.files.remove(&id);
            }
            TabKind::Repeater(id) => {
                self.backend.cancel_repeater(id);
                self.repeaters.remove(&id);
            }
            TabKind::Terminal(id) => {
                self.terminals.remove(&id);
            }
            TabKind::History | TabKind::Proxy => {}
        }
        if self.active_tab_id == Some(tab_id) {
            self.active_tab_id = self
                .tabs
                .get(pos)
                .or_else(|| pos.checked_sub(1).and_then(|i| self.tabs.get(i)))
                .map(|t| t.id);
        }
    }

    /// Updates a tab's dirty indicator.
    pub fn set_tab_dirty(&mut self, tab_id: u64, dirty: bool) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.dirty = dirty;
        }
    }

    /// Starts or stops the proxy listener using current `ProxyState` settings.
    pub fn toggle_proxy(&mut self) {
        if self.proxy.running || self.backend.is_proxy_active() {
            self.backend.stop_proxy();
            self.proxy.running = false;
            self.proxy.bound_addr = None;
            self.proxy.queue.clear();
            self.proxy.clear_editor();
            return;
        }
        let cfg = ProxyConfig {
            listen_addr: self.proxy.listen_addr_input.trim().to_owned(),
            strict_upstream_tls: self.proxy.strict_upstream_tls,
        };
        if let Err(err) = self.backend.start_proxy(cfg) {
            self.proxy.last_error = Some(err.clone());
            self.status_message = Some(err);
        } else {
            self.proxy.last_error = None;
        }
    }

    /// Toggles Intercept ON/OFF and propagates to the running proxy controller.
    pub fn toggle_intercept(&mut self) {
        self.proxy.intercept_enabled = !self.proxy.intercept_enabled;
        self.backend.set_intercept_enabled(self.proxy.intercept_enabled);
        if !self.proxy.intercept_enabled {
            self.proxy.queue.clear();
            self.proxy.clear_editor();
        }
    }

    /// Synchronizes the Proxy intercept editor buffers with the front item in `proxy.queue`.
    pub fn sync_proxy_editor(&mut self) {
        let Some(front) = self.proxy.queue.first() else {
            self.proxy.clear_editor();
            return;
        };
        if self.proxy.editor_req_id == Some(front.id) {
            return;
        }
        let req_id = front.id;
        let head_text = front.head_text.clone();
        let body = front.body.clone();
        let inline_editable = is_inline_editable_body(&body);
        let unified = match &body {
            RequestBody::Utf8(s) if inline_editable && s.is_empty() => head_text.clone(),
            RequestBody::Utf8(s) if inline_editable => format!("{head_text}\n\n{s}"),
            _ => head_text.clone(),
        };
        let (preview, notice) = if inline_editable {
            (String::new(), None)
        } else {
            format_body_protection_preview(&body)
        };
        self.proxy.editor_req_id = Some(req_id);
        self.proxy.editor_head = head_text;
        self.proxy.editor_body = body;
        self.proxy.editor_unified = unified;
        self.proxy.editor_body_preview = preview;
        self.proxy.editor_body_notice = notice;
        self.proxy.editor_dirty = false;
    }

    fn current_intercept_head_and_body(&self) -> Option<(TargetEndpoint, String, RequestBody)> {
        let front = self.proxy.queue.first()?;
        if !self.proxy.editor_dirty {
            return Some((front.target.clone(), front.head_text.clone(), front.body.clone()));
        }
        if self.proxy.is_inline_editable() {
            let (head, body_text) = split_head_and_body_str(&self.proxy.editor_unified);
            Some((front.target.clone(), head, RequestBody::Utf8(body_text)))
        } else {
            Some((
                front.target.clone(),
                self.proxy.editor_head.clone(),
                self.proxy.editor_body.clone(),
            ))
        }
    }

    /// Forwards the front queued intercepted request (preserving binary bodies intact).
    pub fn forward_front_intercept(&mut self) {
        let Some(front_id) = self.proxy.queue.first().map(|r| r.id) else {
            return;
        };
        let decision = if !self.proxy.editor_dirty {
            InterceptDecision::ForwardOriginal
        } else if let Some((_, head_text, body)) = self.current_intercept_head_and_body() {
            InterceptDecision::ForwardModified {
                head_text,
                body,
                auto_content_length: self.proxy.auto_content_length,
            }
        } else {
            InterceptDecision::ForwardOriginal
        };
        if self.backend.intercept_decide(front_id, decision) {
            self.proxy.queue.retain(|r| r.id != front_id);
            self.proxy.clear_editor();
            self.sync_proxy_editor();
            self.status_message = Some("已放行拦截请求".to_owned());
        } else {
            self.status_message = Some("放行失败：未找到待处理请求".to_owned());
        }
    }

    /// Drops the front queued intercepted request and aborts its connection.
    pub fn drop_front_intercept(&mut self) {
        let Some(front_id) = self.proxy.queue.first().map(|r| r.id) else {
            return;
        };
        if self.backend.intercept_decide(front_id, InterceptDecision::Drop) {
            self.proxy.queue.retain(|r| r.id != front_id);
            self.proxy.clear_editor();
            self.sync_proxy_editor();
            self.status_message = Some("已丢弃拦截请求".to_owned());
        } else {
            self.status_message = Some("丢弃失败：未找到待处理请求".to_owned());
        }
    }

    /// Forwards all queued intercepted requests in FIFO order.
    pub fn forward_all_intercept(&mut self) {
        if self.proxy.queue.is_empty() {
            return;
        }
        self.backend.intercept_forward_all();
        self.proxy.queue.clear();
        self.proxy.clear_editor();
        self.status_message = Some("已放行全部拦截请求".to_owned());
    }

    /// Sends the front intercepted request (reflecting unsaved header/body edits) to a new Repeater `.http` file.
    pub fn send_intercept_to_repeater(&mut self) {
        let Some((target, head_text, body)) = self.current_intercept_head_and_body() else {
            return;
        };
        let doc = HttpFileDoc {
            target,
            auto_content_length: self.proxy.auto_content_length,
            head_text,
            body,
        };
        self.create_and_open_repeater_doc(doc);
    }

    /// Refreshes the History query from current filter controls (`method_filter`, `status_filter`, etc.).
    pub fn refresh_history_query(&mut self) {
        self.history.search_due_at = None;
        self.history.filter.method = if self.history.method_filter == "ALL" {
            None
        } else {
            Some(self.history.method_filter.clone())
        };
        self.history.filter.status_class = match self.history.status_filter.as_str() {
            "2xx" => Some(2),
            "3xx" => Some(3),
            "4xx" => Some(4),
            "5xx" => Some(5),
            _ => None,
        };
        self.active_history_req_id = self.backend.query_history(self.history.filter.clone());
    }

    /// Selects a History row and lazily loads its raw request/response payload.
    pub fn select_history_row(&mut self, id: i64) {
        let changed = self.history.selected_id != Some(id);
        self.history.selected_id = Some(id);
        if changed {
            self.history.selected_detail = None;
            self.history.req_inspector_text.clear();
            self.history.req_inspector_notice = None;
            self.history.resp_inspector_text.clear();
            self.history.resp_inspector_notice = None;
        }
        self.backend.load_history_detail(id);
    }

    /// Recomputes cached inspector strings for the currently selected History detail.
    pub fn sync_history_inspector(&mut self) {
        let Some(detail) = &self.history.selected_detail else {
            self.history.req_inspector_text.clear();
            self.history.req_inspector_notice = None;
            self.history.resp_inspector_text.clear();
            self.history.resp_inspector_notice = None;
            return;
        };
        let req_ct = extract_header_value_from_raw(&detail.request_raw, "content-type");
        let req_ce = extract_header_value_from_raw(&detail.request_raw, "content-encoding");
        let (req_text, req_notice) = format_http_message_preview(
            &detail.request_raw,
            req_ct.as_deref(),
            req_ce.as_deref(),
            self.history.req_view,
        );
        self.history.req_inspector_text = req_text;
        self.history.req_inspector_notice = req_notice;

        let resp_ct = if detail.summary.mime_type.is_empty() {
            extract_header_value_from_raw(&detail.response_raw, "content-type")
        } else {
            Some(detail.summary.mime_type.clone())
        };
        let resp_ce = detail
            .response_content_encoding
            .clone()
            .or_else(|| extract_header_value_from_raw(&detail.response_raw, "content-encoding"));
        let (resp_text, resp_notice) = format_http_message_preview(
            &detail.response_raw,
            resp_ct.as_deref(),
            resp_ce.as_deref(),
            self.history.resp_view,
        );
        self.history.resp_inspector_text = resp_text;
        self.history.resp_inspector_notice = resp_notice;
    }

    /// Creates a new `.http` file in `<workspace>/repeater/` from a History row and focuses it.
    pub fn send_history_to_repeater(&mut self, id: i64) {
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == id)
            .cloned()
        {
            self.create_repeater_from_history_detail(&detail);
            return;
        }
        self.history.pending_send_repeater_id = Some(id);
        self.backend.load_history_detail(id);
    }

    /// Converts a loaded [`HistoryDetail`] into a `.http` Repeater tab on disk and activates it.
    pub fn create_repeater_from_history_detail(&mut self, detail: &HistoryDetail) {
        let (head_bytes, body_bytes) = split_head_and_body(&detail.request_raw)
            .unwrap_or((detail.request_raw.as_slice(), &[]));
        let head_text = String::from_utf8_lossy(head_bytes)
            .replace("\r\n", "\n")
            .trim_end_matches('\n')
            .to_owned();
        let body = match std::str::from_utf8(body_bytes) {
            Ok(s) if !body_bytes.contains(&0) => RequestBody::Utf8(s.to_owned()),
            _ => RequestBody::RawBytes(body_bytes.to_vec()),
        };
        let target = TargetEndpoint {
            scheme: detail.summary.scheme.clone(),
            host: detail.summary.host.clone(),
            port: detail.summary.port,
        };
        let doc = HttpFileDoc {
            target,
            auto_content_length: true,
            head_text,
            body,
        };
        self.create_and_open_repeater_doc(doc);
    }

    fn create_and_open_repeater_doc(&mut self, doc: HttpFileDoc) {
        let method = extract_request_method(&doc.head_text);
        let path = extract_request_path(&doc.head_text);
        let slug = format!("{method}-{path}");
        if let Some(ws) = &self.workspace {
            match ws.create_repeater_file(&slug, &doc) {
                Ok(created_path) => {
                    let repeater_dir = ws.root.join("repeater");
                    self.refresh_file_tree();
                    self.tree_expanded.insert(repeater_dir);
                    self.open_repeater_file(created_path);
                    self.status_message = Some("已发送到 Repeater".to_owned());
                    return;
                }
                Err(err) => {
                    self.status_message = Some(format!("创建 Repeater 文件失败: {err}"));
                }
            }
        }
        let id = self.alloc_tab_id();
        self.repeaters
            .insert(id, RepeaterTabState::from_doc(None, doc));
        self.tabs.push(TabEntry {
            id,
            kind: TabKind::Repeater(id),
            title: format!("{method}.http"),
            dirty: true,
        });
        self.active_tab_id = Some(id);
    }

    /// Deletes a single History row and updates local state immediately.
    pub fn delete_history_row(&mut self, id: i64) {
        self.backend.delete_history(id);
        self.history.rows.retain(|r| r.id != id);
        self.history.total_count = self.history.total_count.saturating_sub(1);
        if self.history.selected_id == Some(id) {
            self.history.selected_id = None;
            self.history.selected_detail = None;
            self.sync_history_inspector();
        }
        self.status_message = Some(format!("已删除记录 #{id}"));
    }

    /// Clears all persisted History records asynchronously.
    pub fn clear_all_history(&mut self) {
        self.backend.clear_history();
        self.history.rows.clear();
        self.history.selected_id = None;
        self.history.selected_detail = None;
        self.history.total_count = 0;
        self.sync_history_inspector();
        self.status_message = Some("正在清空历史记录...".to_owned());
    }

    /// Dispatches the currently active Repeater tab request.
    pub fn send_active_repeater(&mut self) {
        let Some(active_id) = self.active_tab_id else {
            return;
        };
        let Some(TabKind::Repeater(rep_id)) = self
            .tabs
            .iter()
            .find(|t| t.id == active_id)
            .map(|t| t.kind)
        else {
            return;
        };
        self.send_repeater_tab(rep_id);
    }

    /// Dispatches the HTTP/HTTPS request for Repeater tab `rep_id`.
    pub fn send_repeater_tab(&mut self, rep_id: u64) {
        let strict_tls = self.proxy.strict_upstream_tls;
        let (target, raw_wire, method) = {
            let Some(rep) = self.repeaters.get_mut(&rep_id) else {
                return;
            };
            if rep.parse_failed {
                rep.error = Some("当前 .http 文件解析失败，请先修复后再发送".to_owned());
                return;
            }
            let target = match rep.validated_target() {
                Ok(t) => t,
                Err(msg) => {
                    rep.error = Some(msg);
                    return;
                }
            };
            let mut doc = rep.to_doc();
            doc.target = target.clone();
            let method = extract_request_method(&doc.head_text);
            let raw_wire = doc.to_wire_bytes();
            rep.error = None;
            (target, raw_wire, method)
        };
        let send_id = self.backend.send_repeater(
            rep_id,
            target,
            raw_wire,
            method,
            SendOptions {
                timeout: Duration::from_secs(30),
                strict_tls,
            },
        );
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.sending = true;
            rep.active_send_id = send_id;
        }
    }

    /// Cancels an in-flight request for Repeater tab `rep_id`.
    pub fn cancel_repeater_tab(&mut self, rep_id: u64) {
        self.backend.cancel_repeater(rep_id);
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.sending = false;
            rep.active_send_id = 0;
            rep.error = Some("请求已取消".to_owned());
        }
    }

    /// Saves workspace config settings (`listen_addr`, `strict_upstream_tls`).
    pub fn persist_workspace_config(&mut self) {
        if let Some(ws) = &mut self.workspace {
            ws.config.listen_addr = self.proxy.listen_addr_input.trim().to_owned();
            ws.config.strict_upstream_tls = self.proxy.strict_upstream_tls;
            if let Err(err) = ws.save_config() {
                self.status_message = Some(format!("保存配置失败: {err}"));
            }
        }
    }

    /// Handles global `Cmd` actions dispatched by shortcuts, menus, or buttons.
    pub fn handle_command(&mut self, cmd: Cmd, ui: &mut Ui<'_>) {
        match cmd {
            Cmd::ToggleSidebar => self.sidebar_visible = !self.sidebar_visible,
            Cmd::ToggleBottomTerminal => self.toggle_bottom_terminal(),
            Cmd::SaveActiveTab => self.save_active_tab(),
            Cmd::CloseActiveTab => {
                if let Some(id) = self.active_tab_id {
                    self.close_tab(id);
                }
            }
            Cmd::SendRepeater => self.send_active_repeater(),
            Cmd::ToggleIntercept => self.toggle_intercept(),
            Cmd::OpenFolder => {
                ui.show_file_dialog(
                    "open_folder",
                    cpui::FileDialog::open_folder().title("打开项目文件夹"),
                );
            }
            Cmd::NewRepeater => self.new_repeater_tab(),
            Cmd::NewTerminal => self.open_terminal_tab(),
            Cmd::ExportCa => {
                self.pending_ca_export_format = Some(CaExportFormat::Pem);
                ui.show_file_dialog(
                    "export_ca",
                    cpui::FileDialog::save_file()
                        .title("导出 Root CA 证书 (PEM)")
                        .file_name("floatsuite-ca.crt")
                        .filter("PEM Certificate", &["crt", "pem"]),
                );
            }
        }
    }

    fn process_backend_events(&mut self) {
        let events = self.backend.drain_events();
        for ev in events {
            match ev {
                BackendEvent::Proxy(proxy_ev) => self.apply_proxy_event(proxy_ev),
                BackendEvent::HistorySummaries { request_id, rows } => {
                    if request_id == self.active_history_req_id {
                        self.history.rows = rows;
                    }
                }
                BackendEvent::HistoryCount(count) => {
                    self.history.total_count = count;
                }
                BackendEvent::HistoryDetailLoaded { id, detail } => {
                    if self.history.selected_id == Some(id) {
                        self.history.selected_detail = detail.clone();
                        self.sync_history_inspector();
                    }
                    if self.history.pending_send_repeater_id == Some(id) {
                        self.history.pending_send_repeater_id = None;
                        if let Some(loaded) = detail {
                            self.create_repeater_from_history_detail(&loaded);
                        }
                    }
                }
                BackendEvent::HistoryCleared => {
                    self.history.rows.clear();
                    self.history.selected_id = None;
                    self.history.selected_detail = None;
                    self.history.total_count = 0;
                    self.sync_history_inspector();
                }
                BackendEvent::HistoryError(err) => {
                    self.history.last_error = Some(err);
                }
                BackendEvent::RepeaterFinished {
                    tab_id,
                    send_id,
                    result,
                } => {
                    if let Some(rep) = self.repeaters.get_mut(&tab_id)
                        && rep.active_send_id == send_id
                    {
                        rep.sending = false;
                        match result {
                            Ok(outcome) => {
                                rep.error = None;
                                rep.history.push(RepeaterHistoryItem {
                                    status_code: outcome.response.status_code,
                                    duration_ms: outcome.duration_ms,
                                    response_len: outcome.response.raw_head.len()
                                        + outcome.response.body.len(),
                                    raw_response: Some(outcome.response),
                                    error: None,
                                });
                                rep.history_index = Some(rep.history.len() - 1);
                            }
                            Err(err) => {
                                rep.error = Some(err.clone());
                                rep.history.push(RepeaterHistoryItem {
                                    status_code: 0,
                                    duration_ms: 0,
                                    response_len: 0,
                                    raw_response: None,
                                    error: Some(err),
                                });
                                rep.history_index = Some(rep.history.len() - 1);
                            }
                        }
                        rep.sync_response_view();
                    }
                }
                BackendEvent::TerminalOutput => {
                    // Terminal canvases read directly from `TerminalSession::snapshot()`.
                }
                BackendEvent::Error(err) => {
                    self.status_message = Some(err);
                }
            }
        }
    }

    fn apply_proxy_event(&mut self, ev: ProxyEvent) {
        match ev {
            ProxyEvent::Started(addr) => {
                self.proxy.running = true;
                self.proxy.bound_addr = Some(addr.to_string());
                self.proxy.last_error = None;
                self.backend
                    .set_intercept_enabled(self.proxy.intercept_enabled);
                self.status_message = Some(format!("代理已启动: {addr}"));
            }
            ProxyEvent::Stopped => {
                self.proxy.running = false;
                self.proxy.bound_addr = None;
                self.proxy.queue.clear();
                self.proxy.clear_editor();
                self.status_message = Some("代理已停止".to_owned());
            }
            ProxyEvent::Error(err) => {
                self.proxy.last_error = Some(err.clone());
                self.status_message = Some(format!("代理错误: {err}"));
            }
            ProxyEvent::HistoryAdded(summary) => {
                self.history.total_count = self.history.total_count.saturating_add(1);
                if self.history.filter == HistoryFilter::default() {
                    self.history.rows.insert(0, summary);
                } else {
                    self.active_history_req_id =
                        self.backend.query_history(self.history.filter.clone());
                }
            }
            ProxyEvent::InterceptQueued(req) => {
                self.proxy.queue.push(req);
                self.sync_proxy_editor();
            }
            ProxyEvent::InterceptResolved(id) => {
                self.proxy.queue.retain(|r| r.id != id);
                if self.proxy.editor_req_id == Some(id) {
                    self.proxy.clear_editor();
                    self.sync_proxy_editor();
                }
            }
        }
    }
}

impl Drop for FloatSuiteApp {
    fn drop(&mut self) {
        self.terminals.clear();
        self.bottom_terminal = None;
        self.backend.close_workspace();
        if let Some(dir) = self.temp_config_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl App for FloatSuiteApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        self.backend.set_waker(app.waker());
        self.process_backend_events();
        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.backend.set_waker(ui.waker());
        if ui.keymap().keys(Cmd::ToggleSidebar).next().is_none() {
            ui.set_keymap(crate::actions::build_keymap());
        }
        views::show_workbench(self, ui);
    }
}

/// Formats a display file name from a path.
pub fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

const HEX_PREVIEW_MAX_BYTES: usize = 1024;
const TEXT_PREVIEW_MAX_BYTES: usize = 16 * 1024;

/// Returns `true` iff a request body is UTF-8 and fits inside [`MAX_INLINE_EDIT_BYTES`].
pub fn is_inline_editable_body(body: &RequestBody) -> bool {
    matches!(body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)
}

/// Splits a UTF-8 HTTP request editor string using earliest CRLFCRLF or LFLF boundary.
pub fn split_head_and_body_str(text: &str) -> (String, String) {
    if let Some((head, body)) = split_head_and_body(text.as_bytes()) {
        let h = std::str::from_utf8(head).unwrap_or(text);
        let b = std::str::from_utf8(body).unwrap_or("");
        (h.to_owned(), b.to_owned())
    } else {
        (text.to_owned(), String::new())
    }
}

/// Extracts the HTTP method token from the first line of `head_text`.
pub fn extract_request_method(head_text: &str) -> String {
    head_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_owned()
}

/// Extracts the request target path (without query string) from the first line of `head_text`.
pub fn extract_request_path(head_text: &str) -> String {
    head_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .map(|target| {
            let trimmed = target
                .split_once("://")
                .and_then(|(_, rest)| rest.find('/').map(|idx| &rest[idx..]))
                .unwrap_or(target);
            trimmed.split(['?', '#']).next().unwrap_or(trimmed)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_owned()
}

/// Formats up to `max_bytes` bytes as a classic offset + hex + ASCII preview.
pub fn format_hex_preview(bytes: &[u8], max_bytes: usize) -> String {
    use std::fmt::Write as _;

    let shown = &bytes[..bytes.len().min(max_bytes)];
    let mut out = String::new();
    for (row_idx, chunk) in shown.chunks(16).enumerate() {
        let _ = write!(out, "{:04x}  ", row_idx * 16);
        for i in 0..16 {
            if let Some(b) = chunk.get(i) {
                let _ = write!(out, "{b:02x} ");
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push(' ');
        for &b in chunk {
            let ch = if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push('\n');
    }
    if bytes.len() > max_bytes {
        let _ = writeln!(out, "... ({} more bytes omitted)", bytes.len() - max_bytes);
    }
    out
}

/// Produces a safe read-only preview + warning notice for binary or oversized request bodies.
pub fn format_body_protection_preview(body: &RequestBody) -> (String, Option<String>) {
    match body {
        RequestBody::RawBytes(bytes) => {
            let notice = format!(
                "不可变二进制 Body（共 {} 字节）— 仅允许编辑请求头，原始字节将无损保留",
                bytes.len()
            );
            (format_hex_preview(bytes, HEX_PREVIEW_MAX_BYTES), Some(notice))
        }
        RequestBody::Utf8(s) => {
            let notice = format!(
                "不可变超大 Body（共 {} 字节，超过 512 KiB 上限）— 仅允许编辑请求头，原始内容将无损保留",
                s.len()
            );
            let mut end = s.len().min(TEXT_PREVIEW_MAX_BYTES);
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            let preview = if s.len() > end {
                format!("{}\n... (已截断预览，共 {} 字节)", &s[..end], s.len())
            } else {
                s.clone()
            };
            (preview, Some(notice))
        }
    }
}

fn extract_header_value_from_raw(raw: &[u8], header_name: &str) -> Option<String> {
    let (head, _) = split_head_and_body(raw).unwrap_or((raw, &[]));
    let head_str = std::str::from_utf8(head).ok()?;
    for raw_line in head_str.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case(header_name)
        {
            return Some(val.trim().to_owned());
        }
    }
    None
}

/// Formats a [`RawHttpResponse`] safely for Repeater's `Raw`/`Pretty`/`Headers` views.
pub fn format_raw_response_preview(
    resp: &RawHttpResponse,
    mode: PayloadViewMode,
) -> (String, Option<String>) {
    format_head_and_body_preview(
        &resp.raw_head,
        &resp.body,
        resp.content_type.as_deref(),
        resp.content_encoding.as_deref(),
        mode,
    )
}

/// Formats a raw HTTP request or response safely for History inspector views.
pub fn format_http_message_preview(
    raw: &[u8],
    content_type: Option<&str>,
    content_encoding: Option<&str>,
    mode: PayloadViewMode,
) -> (String, Option<String>) {
    let (head, body) = split_head_and_body(raw).unwrap_or((raw, &[]));
    format_head_and_body_preview(head, body, content_type, content_encoding, mode)
}

fn format_head_and_body_preview(
    raw_head: &[u8],
    body: &[u8],
    content_type: Option<&str>,
    content_encoding: Option<&str>,
    mode: PayloadViewMode,
) -> (String, Option<String>) {
    let head_str = String::from_utf8_lossy(raw_head)
        .replace("\r\n", "\n")
        .trim_end_matches('\n')
        .to_owned();

    if matches!(mode, PayloadViewMode::Headers) || body.is_empty() {
        return (head_str, None);
    }

    if body.len() > MAX_INLINE_EDIT_BYTES {
        let notice = format!(
            "报文体过大（共 {} 字节，超过 512 KiB），已启用只读截断预览",
            body.len()
        );
        let prefix = if matches!(mode, PayloadViewMode::Pretty) {
            decompress_body_prefix(body, content_encoding, TEXT_PREVIEW_MAX_BYTES)
        } else {
            None
        };
        let slice = prefix
            .as_deref()
            .unwrap_or(&body[..body.len().min(TEXT_PREVIEW_MAX_BYTES)]);
        let rendered = match std::str::from_utf8(slice) {
            Ok(text) if !slice.contains(&0) => format!("{text}\n... (已截断)"),
            _ => format_hex_preview(slice, HEX_PREVIEW_MAX_BYTES),
        };
        return (format!("{head_str}\n\n{rendered}"), Some(notice));
    }

    let is_binary = std::str::from_utf8(body).is_err() || body.contains(&0);
    if matches!(mode, PayloadViewMode::Raw) {
        if is_binary {
            let notice = format!(
                "二进制报文体（共 {} 字节），已切换为十六进制安全预览",
                body.len()
            );
            return (
                format!("{head_str}\n\n{}", format_hex_preview(body, HEX_PREVIEW_MAX_BYTES)),
                Some(notice),
            );
        }
        let body_str = String::from_utf8_lossy(body);
        return (format!("{head_str}\n\n{body_str}"), None);
    }

    // Pretty mode with decompression size cap guard.
    if let Some(decompressed) =
        decompress_body_prefix(body, content_encoding, MAX_INLINE_EDIT_BYTES + 1)
    {
        if decompressed.len() > MAX_INLINE_EDIT_BYTES {
            let notice = "解压后报文体超过 512 KiB，已启用截断预览".to_owned();
            let slice = &decompressed[..TEXT_PREVIEW_MAX_BYTES.min(decompressed.len())];
            let rendered = match std::str::from_utf8(slice) {
                Ok(text) if !slice.contains(&0) => format!("{text}\n... (已截断)"),
                _ => format_hex_preview(slice, HEX_PREVIEW_MAX_BYTES),
            };
            return (format!("{head_str}\n\n{rendered}"), Some(notice));
        }
        if std::str::from_utf8(&decompressed).is_err() || decompressed.contains(&0) {
            let notice = format!(
                "二进制报文体（解压后 {} 字节），已切换为十六进制安全预览",
                decompressed.len()
            );
            return (
                format!(
                    "{head_str}\n\n{}",
                    format_hex_preview(&decompressed, HEX_PREVIEW_MAX_BYTES)
                ),
                Some(notice),
            );
        }
        return (
            format_pretty_message(raw_head, body, content_type, content_encoding),
            None,
        );
    }

    if is_binary {
        let notice = format!(
            "二进制报文体（共 {} 字节），已切换为十六进制安全预览",
            body.len()
        );
        return (
            format!("{head_str}\n\n{}", format_hex_preview(body, HEX_PREVIEW_MAX_BYTES)),
            Some(notice),
        );
    }
    (
        format_pretty_message(raw_head, body, content_type, content_encoding),
        None,
    )
}

/// Builds the full URL string for a History summary row.
pub fn format_history_url(summary: &HistorySummary) -> String {
    let default_port = (summary.scheme.eq_ignore_ascii_case("http") && summary.port == 80)
        || (summary.scheme.eq_ignore_ascii_case("https") && summary.port == 443);
    let host = if summary.host.contains(':') && !summary.host.starts_with('[') {
        format!("[{}]", summary.host)
    } else {
        summary.host.clone()
    };
    let authority = if default_port {
        host
    } else {
        format!("{host}:{}", summary.port)
    };
    let path = if summary.path.starts_with('/') {
        summary.path.as_str()
    } else {
        "/"
    };
    let query = summary.query.strip_prefix('?').unwrap_or(&summary.query);
    if query.is_empty() {
        format!("{}://{authority}{path}", summary.scheme)
    } else {
        format!("{}://{authority}{path}?{query}", summary.scheme)
    }
}

/// Converts a loaded [`HistoryDetail`] into a shell-escaped `curl` command.
pub fn build_history_curl(detail: &HistoryDetail) -> String {
    let (head_bytes, body_bytes) =
        split_head_and_body(&detail.request_raw).unwrap_or((detail.request_raw.as_slice(), &[]));
    let parsed = parse_request_head(head_bytes).ok();
    let target = TargetEndpoint {
        scheme: detail.summary.scheme.clone(),
        host: detail.summary.host.clone(),
        port: detail.summary.port,
    };
    let req = RawHttpRequest {
        raw_head: head_bytes.to_vec(),
        body: body_bytes.to_vec(),
        method: parsed
            .as_ref()
            .map(|p| p.method.clone())
            .unwrap_or_else(|| detail.summary.method.clone()),
        target: parsed
            .as_ref()
            .map(|p| p.target.clone())
            .unwrap_or_else(|| detail.summary.path.clone()),
        version: parsed
            .as_ref()
            .map(|p| format!("HTTP/1.{}", p.minor_version))
            .unwrap_or_else(|| "HTTP/1.1".to_owned()),
        host_header: parsed.as_ref().and_then(|p| p.framing.host_header.clone()),
        content_length: Some(body_bytes.len()),
        is_chunked: parsed.as_ref().is_some_and(|p| p.framing.is_chunked),
        keep_alive: parsed.as_ref().is_some_and(|p| p.keep_alive),
    };
    to_curl_command(&target, &req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use floatsuite_core::storage::HistorySummary;

    fn sample_summary(id: i64, host: &str) -> HistorySummary {
        HistorySummary {
            id,
            timestamp_ms: 0,
            scheme: "https".to_owned(),
            host: host.to_owned(),
            port: 443,
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: String::new(),
            status_code: 200,
            response_len: 0,
            mime_type: "text/plain".to_owned(),
            duration_ms: 1,
            tls: true,
            edited: false,
            truncated: false,
        }
    }

    #[test]
    fn stale_history_summaries_request_id_is_ignored() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        app.active_history_req_id = 5;
        app.backend
            .inject_event_for_test(BackendEvent::HistorySummaries {
                request_id: 4,
                rows: vec![sample_summary(1, "stale.example")],
            });
        app.poll_backend();
        assert!(app.history.rows.is_empty());

        app.backend
            .inject_event_for_test(BackendEvent::HistorySummaries {
                request_id: 5,
                rows: vec![sample_summary(2, "fresh.example")],
            });
        app.poll_backend();
        assert_eq!(app.history.rows.len(), 1);
        assert_eq!(app.history.rows[0].host, "fresh.example");
    }

    #[test]
    fn malformed_http_file_preserves_raw_content_and_blocks_overwrite() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let http_path = dir.path().join("broken.http");
        let raw = "# @target not-a-valid-url\nGET /secret HTTP/1.1\nHost: keep.internal\n\n";
        fs::write(&http_path, raw).expect("write malformed .http");

        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        app.open_repeater_file(http_path.clone());
        let active_id = app.active_tab_id.expect("active tab");
        let rep_id = match app.tabs.iter().find(|t| t.id == active_id).unwrap().kind {
            TabKind::Repeater(id) => id,
            other => panic!("expected repeater tab, got {other:?}"),
        };
        let rep = app.repeaters.get(&rep_id).expect("repeater state");
        assert!(rep.parse_failed);
        assert!(rep.error.is_some());
        assert_eq!(rep.raw_editor, raw);
        assert!(rep.host.is_empty());

        app.save_active_tab();
        assert_eq!(fs::read_to_string(&http_path).expect("read file"), raw);
    }

    #[test]
    fn format_history_url_preserves_query_string() {
        let mut s = sample_summary(1, "api.example.com");
        s.path = "/v1/search".to_owned();
        assert_eq!(format_history_url(&s), "https://api.example.com/v1/search");

        s.query = "foo=bar&page=2".to_owned();
        assert_eq!(
            format_history_url(&s),
            "https://api.example.com/v1/search?foo=bar&page=2"
        );

        s.query = "?foo=bar".to_owned();
        s.port = 8443;
        assert_eq!(
            format_history_url(&s),
            "https://api.example.com:8443/v1/search?foo=bar"
        );
    }

    #[test]
    fn non_inline_repeater_dirty_tracks_head_target_and_auto_cl_without_body_rewrite() {
        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "api.example.com".to_owned(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "POST /upload HTTP/1.1\nHost: api.example.com".to_owned(),
            body: RequestBody::RawBytes(vec![0xFF, 0x00, 0xFE]),
        };
        let mut rep = RepeaterTabState::from_doc(None, doc.clone());
        assert!(!rep.is_inline_editable());
        assert!(!rep.compute_dirty());

        rep.head_text.push_str("\nX-Test: 1");
        assert!(rep.compute_dirty());
        rep.head_text = doc.head_text.clone();
        assert!(!rep.compute_dirty());

        rep.auto_content_length = false;
        assert!(rep.compute_dirty());
        rep.auto_content_length = true;
        assert!(!rep.compute_dirty());

        rep.host = "other.example.com".to_owned();
        assert!(rep.compute_dirty());
        let updated_doc = rep.to_doc();
        let serialized = serialize_http_file(&updated_doc);
        rep.mark_saved(&updated_doc, serialized);
        assert!(!rep.compute_dirty());
    }

    #[test]
    fn unreadable_file_tab_sets_load_failed_and_blocks_overwrite() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let bin_path = dir.path().join("binary.dat");
        let original = vec![0xFF, 0xFE, 0x00, 0x80];
        fs::write(&bin_path, &original).expect("write non-utf8 file");

        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        app.open_file_tab(bin_path.clone());
        let active_id = app.active_tab_id.expect("active tab");
        let file_id = match app.tabs.iter().find(|t| t.id == active_id).unwrap().kind {
            TabKind::File(id) => id,
            other => panic!("expected file tab, got {other:?}"),
        };
        let file = app.files.get_mut(&file_id).expect("file tab state");
        assert!(file.load_failed);
        assert!(file.error.is_some());
        file.content = "corrupted overwrite".to_owned();

        app.save_active_tab();
        assert_eq!(fs::read(&bin_path).expect("read original"), original);
        assert!(app.files.get(&file_id).expect("file state").error.is_some());
    }

    #[test]
    fn repeater_rejects_invalid_ports_and_defaults_empty_port() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        app.new_repeater_tab();
        let rep_id = *app.repeaters.keys().next().expect("repeater id");

        for bad_port in ["0", "abc", "99999"] {
            let rep = app.repeaters.get_mut(&rep_id).expect("rep");
            rep.port = bad_port.to_owned();
            rep.error = None;
            app.send_repeater_tab(rep_id);
            let rep = app.repeaters.get(&rep_id).expect("rep");
            assert!(!rep.sending, "invalid port {bad_port:?} must not send");
            assert_eq!(rep.active_send_id, 0);
            assert!(
                rep.error.as_deref().is_some_and(|e| e.contains("无效端口号")),
                "expected clear error for port {bad_port:?}, got {:?}",
                rep.error
            );
        }

        let rep = app.repeaters.get_mut(&rep_id).expect("rep");
        rep.port = "   ".to_owned();
        rep.scheme = "http".to_owned();
        assert_eq!(rep.validated_target().expect("http default").port, 80);
        rep.scheme = "https".to_owned();
        assert_eq!(rep.validated_target().expect("https default").port, 443);
    }

    #[cfg(unix)]
    #[test]
    fn open_workspace_scan_failure_preserves_existing_workspace_and_store() {
        use std::os::unix::fs::PermissionsExt;

        let good_dir = tempfile::tempdir().expect("good workspace");
        let bad_dir = tempfile::tempdir().expect("bad workspace");
        let unreadable = bad_dir.path().join("locked");
        fs::create_dir(&unreadable).expect("create locked dir");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))
            .expect("chmod 000");

        let is_unreadable = fs::read_dir(&unreadable).is_err();
        if !is_unreadable {
            let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755));
            return;
        }

        let mut app = FloatSuiteApp::new_headless_for_test(Some(good_dir.path().to_path_buf()));
        let orig_root = app.workspace.as_ref().expect("orig ws").root.clone();
        let orig_store = app.backend.history_store().expect("orig store");
        app.backend.set_intercept_enabled(true);

        let err = app
            .open_workspace(bad_dir.path().to_path_buf())
            .expect_err("open_workspace should fail when scan_tree fails");
        assert!(err.contains("扫描文件树失败"), "unexpected error: {err}");
        assert_eq!(
            app.workspace.as_ref().expect("ws preserved").root,
            orig_root
        );
        let after_store = app.backend.history_store().expect("store preserved");
        assert!(std::sync::Arc::ptr_eq(&orig_store, &after_store));

        let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755));
    }
}
