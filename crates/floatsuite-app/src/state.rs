//! Application state, tab management, workspace operations, and `cpui::App` impl.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cpui::{App, AppControl, BaseColor, Color, Theme, Ui};
use floatsuite_core::http_file::{HttpFileDoc, parse_http_file, serialize_http_file};
use floatsuite_core::http_wire::{RawHttpResponse, RequestBody, TargetEndpoint};
use floatsuite_core::storage::{HistoryDetail, HistoryFilter, HistorySummary};
use floatsuite_core::workspace::{FileTreeNode, RecentWorkspaces, Workspace};
use floatsuite_proxy::{InterceptedRequest, ProxyConfig, ProxyEvent};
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
    pub sending: bool,
    pub active_send_id: u64,
    pub view_mode: PayloadViewMode,
    pub history: Vec<RepeaterHistoryItem>,
    pub history_index: Option<usize>,
    pub split_size: f32,
    pub error: Option<String>,
    pub parse_failed: bool,
}

impl RepeaterTabState {
    /// Builds a Repeater tab state from a parsed [`HttpFileDoc`].
    pub fn from_doc(path: Option<PathBuf>, doc: HttpFileDoc) -> Self {
        let raw_editor = match &doc.body {
            RequestBody::Utf8(body) if body.is_empty() => doc.head_text.clone(),
            RequestBody::Utf8(body) => format!("{}\n\n{body}", doc.head_text),
            RequestBody::RawBytes(_) => doc.head_text.clone(),
        };
        let saved_snapshot = serialize_http_file(&doc);
        Self {
            path,
            scheme: doc.target.scheme,
            host: doc.target.host,
            port: doc.target.port.to_string(),
            head_text: doc.head_text,
            body: doc.body,
            raw_editor,
            auto_content_length: doc.auto_content_length,
            dirty: false,
            saved_snapshot,
            sending: false,
            active_send_id: 0,
            view_mode: PayloadViewMode::Pretty,
            history: Vec::new(),
            history_index: None,
            split_size: 420.0,
            error: None,
            parse_failed: false,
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
            saved_snapshot: raw_content,
            sending: false,
            active_send_id: 0,
            view_mode: PayloadViewMode::Pretty,
            history: Vec::new(),
            history_index: None,
            split_size: 420.0,
            error: Some(error_msg),
            parse_failed: true,
        }
    }

    /// Converts the current editor fields into an [`HttpFileDoc`].
    pub fn to_doc(&self) -> HttpFileDoc {
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .unwrap_or_else(|| {
                if self.scheme.eq_ignore_ascii_case("http") {
                    80
                } else {
                    443
                }
            });
        let target = TargetEndpoint {
            scheme: self.scheme.trim().to_ascii_lowercase(),
            host: self.host.trim().to_owned(),
            port,
        };
        let (head_text, body) = match &self.body {
            RequestBody::Utf8(s) if s.len() <= floatsuite_core::http_wire::MAX_INLINE_EDIT_BYTES => {
                if let Some((h, b)) = self.raw_editor.split_once("\r\n\r\n") {
                    (h.to_owned(), RequestBody::Utf8(b.to_owned()))
                } else if let Some((h, b)) = self.raw_editor.split_once("\n\n") {
                    (h.to_owned(), RequestBody::Utf8(b.to_owned()))
                } else {
                    (self.raw_editor.clone(), RequestBody::Utf8(String::new()))
                }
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
    pub editor_dirty: bool,
    pub last_error: Option<String>,
    pub summary_expanded: bool,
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
            split_size: 240.0,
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
        self.backend.open_workspace_store(&ws)?;

        let tree = ws
            .scan_tree()
            .map_err(|err| format!("扫描文件树失败: {err}"))?;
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
        self.proxy.strict_upstream_tls = ws.config.strict_upstream_tls;
        self.proxy.queue.clear();
        self.proxy.editor_req_id = None;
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
        let (content, error) = match fs::read_to_string(&path) {
            Ok(text) => (text, None),
            Err(err) => (String::new(), Some(format!("读取文件失败: {err}"))),
        };
        let id = self.alloc_tab_id();
        self.files.insert(
            id,
            FileTabState {
                path,
                saved_content: content.clone(),
                content,
                error,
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
                if let Some(file) = self.files.get_mut(&id) {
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
                if let Some(label) = saved_label {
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
                                    rep.saved_snapshot = serialized;
                                    rep.dirty = false;
                                    rep.error = None;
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
                                    rep.saved_snapshot = serialized;
                                    rep.dirty = false;
                                    rep.error = None;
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
            self.proxy.editor_req_id = None;
            self.proxy.editor_dirty = false;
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
            Cmd::SendRepeater => {
                // Full Repeater send UX is completed in Task 8.
                self.status_message = Some("请在 Repeater 视图中发送请求".to_owned());
            }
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
                        self.history.selected_detail = detail;
                    }
                }
                BackendEvent::HistoryCleared => {
                    self.history.rows.clear();
                    self.history.selected_id = None;
                    self.history.selected_detail = None;
                    self.history.total_count = 0;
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
                self.proxy.editor_req_id = None;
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
            }
            ProxyEvent::InterceptResolved(id) => {
                self.proxy.queue.retain(|r| r.id != id);
                if self.proxy.editor_req_id == Some(id) {
                    self.proxy.editor_req_id = None;
                    self.proxy.editor_dirty = false;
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
}
