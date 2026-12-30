//! Application state, tab management, workspace operations, and `cpui::App` impl.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpui::{App, AppControl, BaseColor, Color, Theme, Ui};
use floatsuite_core::chat_store::{
    AiSessionSummary, ChatFileDocument, ChatFileMeta, ChatFileSummary, PersistedAiImage,
    PersistedAiMessage, PersistedAiToolCall, is_chat_file, new_chat_id, now_unix_secs,
    title_from_chat_path, unique_chat_path, write_chat_file,
};
use floatsuite_core::fuzzer::{
    AttackMode, BuiltInPreset, DEFAULT_FUZZ_MAX_CAPTURE_BYTES, FuzzControl, FuzzResultItem,
    FuzzRunConfig, FuzzTemplate, PayloadSetConfig, PayloadSourceKind, PayloadTransform,
};
use floatsuite_core::http_file::{HttpFileDoc, parse_http_file, serialize_http_file};
use floatsuite_core::http_wire::{
    MAX_INLINE_EDIT_BYTES, RawHttpRequest, RawHttpResponse, RequestBody, TargetEndpoint,
    decompress_body_prefix, format_pretty_message, parse_request_head, split_head_and_body,
    to_curl_command, toggle_request_method,
};
use floatsuite_core::proxy_rules::{
    DownstreamProxyKind, DownstreamProxyRule, HostOverrideRule, MatchReplaceRule,
    MatchReplaceScope, ProxyRuntimeRules, UpstreamProxyKind, UpstreamProxyRule,
    extract_path_extension,
};
use floatsuite_core::repeater::SendOptions;
use floatsuite_core::search::{
    CompiledMatcher, FileSearchResult, SearchQuery, extract_first_snippet, parse_goto_target,
    resolve_goto_line,
};
use floatsuite_core::session::{
    MAX_HOT_EXIT_BUFFER_BYTES, PersistedFuzzPayloadSet, PersistedFuzzRunCache,
    PersistedHistoryState, PersistedProxyState, PersistedRepeaterFuzz, PersistedTab,
    PersistedTabKind, WorkspaceSession, decode_session_path, encode_session_path,
    load_workspace_session, remove_fuzz_results_cache, save_fuzz_results_cache,
    save_workspace_session,
};
use floatsuite_core::sqlite_viewer::{
    DEFAULT_SQLITE_PAGE_LIMIT, SqlitePageQuery, SqlitePageResult, SqliteSchemaSummary,
    SqliteSearchHit,
};
use floatsuite_core::storage::{
    HistoryDetail, HistoryFilter, HistorySearchHit, HistorySearchSection, HistorySummary,
};
use floatsuite_core::workspace::{
    AiModelProfile, FileTreeNode, GlobalConfigDir, RecentWorkspaces, SidebarPins,
    TrustedWorkspaces, Workspace, WorkspaceConfig, is_path_symlink, remove_symlink_only,
};
use floatsuite_plugin::{
    ActionContext, ActionEffects, ActionFileData, ActionFolderData, ActionHistoryData,
    ActionRequestData,
    ActionResponseData, ActionTarget, GlobalPluginCatalogItem, builtin_templates,
    extract_builtin_plugin,
    MemoryClipboardProvider, NewRepeaterSpec, OpenDatabaseSpec, OpenHistorySpec, OpenPluginSpec,
    PluginHostEvent, PluginInfo, PluginLogEntry, PluginNoticeAction, PluginNoticePatch,
    PluginNoticeSpec, PluginNoticeTarget,
    PluginSearchHit, PluginStatus, PluginUiButtonVariant, PluginUiContext, PluginUiHttpMode,
    PluginUiItemContext, PluginUiPage, PluginUiRequestRef, PluginUiTone, ResolvedPluginMenuAction,
    SendToAiSpec, SendToTerminalSpec, SystemClipboardProvider, apply_header_edit,
    bundle_dir_for_entry, combine_path_and_query, format_request_url, is_plugin_bundle_dir,
    resolve_plugin_bundle_entry, resolve_updated_target,
};
use floatsuite_proxy::{
    InterceptDecision, InterceptDirection, InterceptedRequest, ProxyConfig, ProxyEvent,
};
use floatsuite_terminal::{TerminalSession, TerminalSnapshot};

use crate::actions::{Cmd, KeymapPreset, build_keymap_for};
use crate::ai_tools::AiWorkspaceContext;
use crate::backend::{
    AiChatConfig, AiModelInfo, AiWireImage, AiWireMessage, BackendBridge, BackendEvent,
    PluginSelectionTarget, PluginSelectionTargetKind, chat_path_session_id,
};
use crate::clipboard::Clipboard;
use crate::file_dialog::{DialogPurpose, FileDialogChannel};
use crate::views;

/// Maximum size (16 MiB) allowed for synchronous `open_file_tab` text loading.
pub const MAX_OPEN_FILE_TAB_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of live History rows retained in memory for O(N) streaming ingest.
const MAX_LIVE_HISTORY_ROWS: usize = 50_000;
/// Auto-clear timeout for transient bottom status-bar messages.
pub(crate) const STATUS_MESSAGE_AUTO_CLEAR: Duration = Duration::from_secs(4);
/// Minimum interval between live-ingest filtered history requeries / plugin stats refreshes.
const LIVE_HISTORY_THROTTLE: Duration = Duration::from_millis(100);

/// Default sidebar width in logical pixels (also restored by double-clicking the splitter).
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 240.0;
/// Default width of the right-side AI assistant panel in logical pixels.
pub const DEFAULT_AI_PANEL_WIDTH: f32 = 340.0;
/// Default height of the Winc-style floating bottom terminal card.
pub const DEFAULT_BOTTOM_TERMINAL_HEIGHT: f32 = 260.0;

/// Active drag session for the Winc-style sidebar/right-pane splitter.
#[derive(Debug, Clone, Copy)]
pub struct SidebarDrag {
    pub start_x: f32,
    pub start_width: f32,
}

/// Active drag session for the Winc-style floating bottom terminal divider.
#[derive(Debug, Clone, Copy)]
pub struct BottomTerminalDrag {
    pub start_y: f32,
    pub start_height: f32,
}

/// Active text selection range in a terminal viewport (row, col).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSelection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
    pub dragging: bool,
}

impl TerminalSelection {
    /// Returns `(start, end)` ordered top-left to bottom-right.
    pub fn normalized(self) -> ((u16, u16), (u16, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Returns `true` when start and end collapse to the exact same position.
    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

/// Active mode of the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    Files,
    Search,
}

/// Pending confirmation modal before closing one or more running Terminal / Fuzz / active tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingTabCloseConfirm {
    MainTabs {
        tab_ids: Vec<u64>,
        reasons: Vec<String>,
    },
    BottomTerminal {
        idx: usize,
        reason: String,
    },
}

/// Per-editor floating Find & Replace state (embedded in every [`FileTabState`], so code tabs,
/// Markdown/TOML source panes, and Repeater/History/Proxy HTTP panes all get independent Find).
#[derive(Debug, Clone, Default)]
pub struct EditorFindState {
    pub open: bool,
    pub replace_open: bool,
    pub query: String,
    pub replacement: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub matches: Vec<std::ops::Range<usize>>,
    pub current: Option<usize>,
    pub error: Option<String>,
    pub pending_open_seed: bool,
    pub pending_focus_find: bool,
    pub pending_focus_replace: bool,
    pub pending_reveal_current: bool,
    /// `+1` for `FindNext`, `-1` for `FindPrev`, `0` for idle.
    pub pending_step: i8,
    pub cache_fp: (usize, u64),
    pub cache_query: String,
    pub cache_flags: (bool, bool, bool),
    pub cache_valid: bool,
}

/// Active scope filter for the unified Global Search panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlobalSearchScope {
    #[default]
    All,
    Files,
    History,
    Proxy,
    Data,
    Plugins,
}

impl GlobalSearchScope {
    pub const ALL_OPTIONS: [(GlobalSearchScope, &'static str); 6] = [
        (GlobalSearchScope::All, "全部"),
        (GlobalSearchScope::Files, "文件"),
        (GlobalSearchScope::History, "History"),
        (GlobalSearchScope::Proxy, "Proxy"),
        (GlobalSearchScope::Data, "数据"),
        (GlobalSearchScope::Plugins, "插件"),
    ];

    pub const fn includes_files(self) -> bool {
        matches!(self, Self::All | Self::Files)
    }

    pub const fn includes_history(self) -> bool {
        matches!(self, Self::All | Self::History)
    }

    pub const fn includes_proxy(self) -> bool {
        matches!(self, Self::All | Self::Proxy)
    }

    pub const fn includes_data(self) -> bool {
        matches!(self, Self::All | Self::Data)
    }

    pub const fn includes_plugins(self) -> bool {
        matches!(self, Self::All | Self::Plugins)
    }
}

/// Single matched item from the live in-memory Proxy intercept queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySearchHit {
    pub id: u64,
    pub is_response: bool,
    pub target_label: String,
    pub preview: String,
    pub highlight: std::ops::Range<usize>,
}

/// Global workspace Search & Replace state rendered in the sidebar `Search` tab.
#[derive(Debug, Clone, Default)]
pub struct GlobalSearchState {
    pub query: String,
    pub replace: String,
    pub include_glob: String,
    pub exclude_glob: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub include_ignored: bool,
    pub include_global: bool,
    pub scope: GlobalSearchScope,
    pub replace_open: bool,
    pub filters_open: bool,
    pub active_search_id: u64,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub debounce_deadline: Option<Instant>,
    pub running: bool,
    pub scanned_files: usize,
    /// Total matches across workspace/global text files (used for file-only Replace All).
    pub total_matches: usize,
    pub truncated: bool,
    pub error: Option<String>,
    pub results: Vec<FileSearchResult>,
    pub history_hits: Vec<HistorySearchHit>,
    pub proxy_hits: Vec<ProxySearchHit>,
    pub sqlite_hits: Vec<SqliteSearchHit>,
    pub plugin_hits: Vec<PluginSearchHit>,
    pub collapsed_files: HashSet<PathBuf>,
    pub collapsed_groups: HashSet<String>,
    pub selected_row: Option<usize>,
    pub pending_focus_query: bool,
    pub pending_focus_replace: bool,
}

impl GlobalSearchState {
    /// Total matches across all active sources (files + History + Proxy + SQLite DBs + Plugins).
    pub fn total_all_matches(&self) -> usize {
        self.total_matches
            + self.history_hits.len()
            + self.proxy_hits.len()
            + self.sqlite_hits.len()
            + self.plugin_hits.len()
    }

    /// Returns `true` when any source has at least one match.
    pub fn has_any_results(&self) -> bool {
        !self.results.is_empty()
            || !self.history_hits.is_empty()
            || !self.proxy_hits.is_empty()
            || !self.sqlite_hits.is_empty()
            || !self.plugin_hits.is_empty()
    }

    /// Clears all cached search hit lists without resetting query or options.
    pub fn clear_hits(&mut self) {
        self.results.clear();
        self.history_hits.clear();
        self.proxy_hits.clear();
        self.sqlite_hits.clear();
        self.plugin_hits.clear();
        self.collapsed_files.clear();
        self.collapsed_groups.clear();
        self.total_matches = 0;
        self.scanned_files = 0;
        self.truncated = false;
        self.error = None;
        self.selected_row = None;
    }
}

/// Built-in workbench module target exposed in Quick Open (`Mod+P`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickOpenModule {
    Proxy,
    History,
    Plugins,
    Settings,
}

/// Target opened when selecting an item in Quick Open (`Mod+P`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickOpenTarget {
    File(PathBuf),
    Module(QuickOpenModule),
    PluginBundle(PathBuf),
    DatabaseTable { db_path: PathBuf, table: String },
}

/// Single searchable entry in Quick Open (`Mod+P`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOpenEntry {
    pub target: QuickOpenTarget,
    /// Primary text matched by fuzzy search (e.g. relative path or `"history.flow History 抓包历史"`).
    pub match_key: String,
    pub title: String,
    pub subtitle: String,
    pub badge: Option<&'static str>,
    pub priority_boost: i32,
}

/// Quick Open (`Mod+P`) floating file-and-module picker overlay state.
#[derive(Debug, Clone, Default)]
pub struct QuickOpenState {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub cached_paths: Vec<(PathBuf, String)>,
    pub entries: Vec<QuickOpenEntry>,
    pub pending_focus: bool,
}

/// Go to Line (`Ctrl+G`) floating overlay state with live scroll preview and `Esc` restore.
#[derive(Debug, Clone, Default)]
pub struct GoToLineState {
    pub open: bool,
    pub input: String,
    pub origin_scroll_y: Option<f32>,
    pub origin_cursor: Option<usize>,
    pub origin_anchor: Option<usize>,
    pub total_lines: usize,
    pub pending_focus: bool,
}

/// In-app file/folder clipboard for sidebar Copy / Cut / Paste (single or multi-select).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileClipboard {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

/// Modal prompt active in the left sidebar (New File, New Folder, Rename).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarModal {
    NewFile {
        parent_dir: PathBuf,
        is_http: bool,
        in_pinned: bool,
    },
    NewFolder {
        parent_dir: PathBuf,
        in_pinned: bool,
    },
    Rename {
        target: PathBuf,
        in_pinned: bool,
    },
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PayloadViewMode {
    Raw,
    Pretty,
    Render,
}

/// Request view mode inside the Burp-style `stream.proxy` lower inspector/editor pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyRequestViewMode {
    #[default]
    Raw,
    Pretty,
    Hex,
}

/// Identifies the view type owned by a tab in the right-hand tab bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabKind {
    History,
    Proxy,
    BrowserConsole,
    Plugins,
    Settings,
    ReleaseNotes,
    Repeater(u64),
    File(u64),
    Plugin(u64),
    Database(u64),
    SiteNode(u64),
    Terminal(u64),
    AiChat(u64),
}

/// Active sub-view inside a recursive `.floatsuite/site/**` tab (`TabKind::SiteNode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SiteViewSection {
    /// Child folders & descendant endpoints table (default for parent folders).
    #[default]
    Children,
    /// This folder's own `{METHOD}.http` / `{METHOD}.resp` request/response inspector.
    Endpoint,
    /// Historical captures from `history.flow` matching this site/path.
    History,
    /// Per-node Markdown notes (`notes.md`).
    Notes,
    /// Per-node structured findings (`issues.jsonl`).
    Issues,
    /// Extra user/plugin files inside this folder.
    Files,
}

/// State owned by one open `.floatsuite/site/**` recursive render tab (`TabKind::SiteNode`).
#[derive(Debug, Clone)]
pub struct SiteNodeTabState {
    pub path: PathBuf,
    pub snapshot: Option<floatsuite_core::site::SiteNodeSnapshot>,
    pub loading: bool,
    pub req_id: u64,
    pub section: SiteViewSection,
    pub section_initialized: bool,
    pub group_by_apex: bool,
    pub filter_query: String,
    pub selected_method: String,
    pub resp_mode: PayloadViewMode,
    pub req_canvas: FileTabState,
    pub resp_canvas: FileTabState,
    pub resp_view_text: String,
    pub resp_view_notice: Option<String>,
    pub resp_rendered: Option<crate::views::response_render::RenderedResponse>,
    pub cached_sample_key: Option<(String, usize)>,
    pub split_ratio: f32,
    pub notes_draft: String,
    pub notes_dirty: bool,
    pub add_target_open: bool,
    pub add_target_input: String,
    pub add_target_error: Option<String>,
    pub add_issue_open: bool,
    pub add_issue_severity: String,
    pub add_issue_title: String,
    pub add_issue_detail: String,
}

impl SiteNodeTabState {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            snapshot: None,
            loading: true,
            req_id: 0,
            section: SiteViewSection::Children,
            section_initialized: false,
            group_by_apex: true,
            filter_query: String::new(),
            selected_method: String::new(),
            resp_mode: PayloadViewMode::Pretty,
            req_canvas: FileTabState::new(PathBuf::from("site.http"), String::new(), None, false),
            resp_canvas: FileTabState::new(PathBuf::from("site.resp"), String::new(), None, false),
            resp_view_text: String::new(),
            resp_view_notice: None,
            resp_rendered: None,
            cached_sample_key: None,
            split_ratio: 0.46,
            notes_draft: String::new(),
            notes_dirty: false,
            add_target_open: false,
            add_target_input: String::new(),
            add_target_error: None,
            add_issue_open: false,
            add_issue_severity: "medium".to_owned(),
            add_issue_title: String::new(),
            add_issue_detail: String::new(),
        }
    }

    pub fn sync_selected_method_views(&mut self) {
        let Some(snap) = self.snapshot.as_ref() else {
            return;
        };
        if snap.own_methods.is_empty() {
            self.req_canvas.content.clear();
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            self.cached_sample_key = None;
            return;
        }
        let sample = snap
            .own_methods
            .iter()
            .find(|m| m.method == self.selected_method)
            .unwrap_or(&snap.own_methods[0]);
        if self.selected_method != sample.method {
            self.selected_method = sample.method.clone();
        }
        let mode_id = match self.resp_mode {
            PayloadViewMode::Raw => 0,
            PayloadViewMode::Pretty => 1,
            PayloadViewMode::Render => 2,
        };
        let key = (
            format!("{}:{}", sample.method, sample.request_text.len()),
            sample.response_raw.len() ^ (mode_id << 28),
        );
        if self.cached_sample_key.as_ref() == Some(&key) {
            return;
        }
        self.req_canvas.content = sample.request_text.clone();
        self.req_canvas.bump_content_rev();
        let (head_bytes, body_bytes) =
            split_head_and_body(&sample.response_raw).unwrap_or((&sample.response_raw, &[]));
        let head_str = String::from_utf8_lossy(head_bytes);
        let find_hdr = |needle: &str| -> Option<String> {
            head_str.lines().skip(1).find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(needle)
                    .then(|| v.trim().to_owned())
            })
        };
        let ct = find_hdr("content-type")
            .or_else(|| (!sample.meta.mime_type.is_empty()).then(|| sample.meta.mime_type.clone()));
        let ce = find_hdr("content-encoding");
        let (text, notice) = format_http_message_preview(
            &sample.response_raw,
            ct.as_deref(),
            ce.as_deref(),
            self.resp_mode,
        );
        self.resp_view_text = text;
        self.resp_view_notice = notice;
        self.resp_rendered = if self.resp_mode == PayloadViewMode::Render {
            Some(
                crate::views::response_render::build_rendered_response_from_parts(
                    body_bytes,
                    ct.as_deref(),
                    ce.as_deref(),
                ),
            )
        } else {
            None
        };
        self.resp_canvas.scroll_y = 0.0;
        self.resp_canvas.scroll_x = 0.0;
        self.cached_sample_key = Some(key);
    }
}

/// State owned by one open `.plugin/` bundle render tab (`TabKind::Plugin`).
#[derive(Debug, Clone)]
pub struct PluginTabState {
    pub bundle_dir: PathBuf,
    pub entry_path: PathBuf,
}

/// Active view mode inside a read-only SQLite preview tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqliteViewMode {
    #[default]
    Data,
    Schema,
}

/// Built-in internal system tables inside FloatSuite's workspace `data.db`.
pub fn is_sqlite_system_table(name: &str) -> bool {
    matches!(name, "plugin_kv" | "plugin_records" | "plugin_tables")
}

/// State owned by one open read-only SQLite preview tab (`TabKind::Database`).
#[derive(Debug, Clone)]
pub struct DatabaseTabState {
    pub path: PathBuf,
    pub mode: SqliteViewMode,
    pub schema: Option<SqliteSchemaSummary>,
    pub schema_loading: bool,
    pub schema_req_id: u64,
    pub selected_table: Option<String>,
    pub show_system_tables: bool,
    pub search_input: String,
    pub page: Option<SqlitePageResult>,
    pub page_loading: bool,
    pub page_req_id: u64,
    pub page_limit: usize,
    pub page_offset: usize,
    pub selected_row: Option<usize>,
    pub split_size: f32,
    pub error: Option<String>,
}

impl DatabaseTabState {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            mode: SqliteViewMode::Data,
            schema: None,
            schema_loading: true,
            schema_req_id: 0,
            selected_table: None,
            show_system_tables: true,
            search_input: String::new(),
            page: None,
            page_loading: false,
            page_req_id: 0,
            page_limit: DEFAULT_SQLITE_PAGE_LIMIT,
            page_offset: 0,
            selected_row: None,
            split_size: 320.0,
            error: None,
        }
    }
}

/// Active left-rail section in the unified Winc Settings tab (`TabKind::Settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsSection {
    #[default]
    Ai,
    Proxy,
    Browser,
    Workbench,
    Plugins,
}

/// Metadata for a single tab displayed in the unified tab bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntry {
    pub id: u64,
    pub kind: TabKind,
    pub title: String,
    pub dirty: bool,
    pub pinned: bool,
    pub custom_title: bool,
}

impl TabEntry {
    fn new(id: u64, kind: TabKind, title: String, dirty: bool) -> Self {
        Self {
            id,
            kind,
            title,
            dirty,
            pinned: false,
            custom_title: false,
        }
    }
}

/// Undo/redo snapshot for the Winc-style code editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSnapshot {
    pub content: String,
    pub cursor: usize,
    pub anchor: usize,
}

/// Editing mode for `.toml` files (`Visual` form editor vs `Source` Winc code editor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TomlEditMode {
    /// Visual structured form editor (switches, inputs, dropdowns, arrays, tables).
    #[default]
    Visual,
    /// Raw syntax-highlighted Winc source editor.
    Source,
}

/// Per-overlay (`ui.drawer` / `ui.dialog`) lifecycle state tracked by the workbench host so
/// dismiss gestures, repeated opens with the same `id`, and tab switches stay deterministic.
#[derive(Debug, Clone, Default)]
pub struct PluginOverlayTrack {
    /// Whether the underlying `cpui` sheet/dialog is currently open.
    pub host_open: bool,
    /// `page_render_seq` at which the user or host dismissed this overlay. Prevents a stale
    /// cached `open: true` snapshot from immediately re-opening/flashing during the async
    /// `onEvent(closeEvent)` round-trip, while allowing any subsequent render with `open: true`
    /// (even with the exact same `id`) to open cleanly.
    pub dismissed_at_seq: Option<u64>,
    /// `true` for `ui.drawer` (`pdrawer:{pid}:{id}`), `false` for `ui.dialog` (`plugin_dlg_{pid}_{id}`).
    pub is_drawer: bool,
    /// The overlay's declared `id`.
    pub node_id: String,
    /// The overlay's declared `closeEvent`, dispatched automatically on tab leave / unmount too.
    pub close_event: Option<String>,
}

/// Cached asynchronous render snapshot & local interactive control values for one plugin page.
#[derive(Debug, Clone, Default)]
pub struct PluginPageState {
    pub values: HashMap<String, serde_json::Value>,
    pub split_sizes: HashMap<String, f32>,
    pub collapse_open: HashMap<String, bool>,
    pub http_modes: HashMap<String, PluginUiHttpMode>,
    pub selected_rows: HashMap<String, String>,
    pub selected_rows_multi: HashMap<String, BTreeSet<String>>,
    pub table_sorts: HashMap<String, (String, bool)>,
    pub tree_expanded: HashMap<String, bool>,
    pub overlays: HashMap<String, PluginOverlayTrack>,
    pub page: Option<PluginUiPage>,
    pub page_render_seq: u64,
    pub mount_id: u64,
    pub is_mounted: bool,
    pub pending_first_render: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub in_flight_render_id: u64,
    pub rendered_reload_gen: u64,
    pub rendered_state_rev: u64,
    pub latest_state_rev: u64,
}

/// Kind of sidebar directory that renders a dedicated rich view on click instead of expanding.
///
/// Only directories matching this registry use "click row to render, click leading chevron to
/// expand"; all other folders keep standard single-click expand/collapse behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderableDirKind {
    /// `~/.floatsuite/config` -> unified visual Settings tab (`TabKind::Settings`).
    Config,
    /// `<workspace>/.floatsuite/plugins` or `~/.floatsuite/plugins` -> Plugins management overview tab.
    PluginsRoot,
    /// Any `*.plugin/` directory bundle -> pure declarative Plugin Render tab (`TabKind::Plugin`).
    PluginBundle,
    /// `<workspace>/.floatsuite/chat` -> opens the latest / active AI Chat conversation in the main tab area.
    ChatRoot,
    /// `<workspace>/.floatsuite/site` -> opens the global Site Map overview (`TabKind::SiteNode`).
    SiteRoot,
    /// Any directory inside `<workspace>/.floatsuite/site/**` -> recursive SiteNode view (`TabKind::SiteNode`).
    SiteNode,
}

/// Resolves whether `path` is a designated renderable directory (`~/.floatsuite/config`,
/// workspace/global `plugins`, `<workspace>/.floatsuite/chat`, `<workspace>/.floatsuite/site/**`,
/// or any `*.plugin/` bundle).
pub fn resolve_renderable_dir(
    path: &Path,
    ws_plugins_dir: Option<&Path>,
    ws_chat_dir: Option<&Path>,
    ws_site_dir: Option<&Path>,
    global_config_dir: Option<&Path>,
    global_plugins_dir: Option<&Path>,
) -> Option<RenderableDirKind> {
    if global_config_dir == Some(path) {
        return Some(RenderableDirKind::Config);
    }
    if ws_plugins_dir == Some(path) || global_plugins_dir == Some(path) {
        return Some(RenderableDirKind::PluginsRoot);
    }
    if ws_chat_dir == Some(path) {
        return Some(RenderableDirKind::ChatRoot);
    }
    if let Some(site_dir) = ws_site_dir {
        if path == site_dir {
            return Some(RenderableDirKind::SiteRoot);
        }
        if path.starts_with(site_dir) {
            return Some(RenderableDirKind::SiteNode);
        }
    }
    if is_plugin_bundle_dir(path) {
        return Some(RenderableDirKind::PluginBundle);
    }
    None
}

fn site_tab_title(site_dir: &Path, dir_path: &Path) -> String {
    match floatsuite_core::site::classify_site_node(site_dir, dir_path) {
        floatsuite_core::site::SiteNodeKind::Root => "site".to_owned(),
        floatsuite_core::site::SiteNodeKind::Host { host } => host,
        floatsuite_core::site::SiteNodeKind::Port { host, port } => format!("{host}:{port}"),
        floatsuite_core::site::SiteNodeKind::Path { rel_path, .. } => {
            let short = rel_path.rsplit('/').next().unwrap_or(&rel_path);
            if short.is_empty() {
                rel_path
            } else {
                format!("/{short}")
            }
        }
    }
}

/// View mode for `.csv` / `.tsv` files (defaults to Winc Table view).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CsvViewMode {
    #[default]
    Table,
    Source,
}

/// Active view mode for a Markdown (`.md` / `.markdown`) file tab (matching Winc's top-bar
/// `Source | Split | Preview` switcher).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarkdownViewMode {
    Source,
    Split,
    #[default]
    Preview,
}

/// O(1) cache for `FileTabState::cursor_line_col()` and `line_ending_label()` so status-bar
/// rendering never rescans large buffers on every `cpui` convergence pass.
#[derive(Debug, Clone, Copy, Default)]
struct FileTextMetaCache {
    /// Content fingerprint `(ptr, len, undo_len, redo_len, sample_hash)`.
    content_key: (usize, usize, usize, usize, u64),
    has_crlf_valid: bool,
    has_crlf: bool,
    first_crlf_pos: usize,
    cursor_valid: bool,
    cursor_pos: usize,
    cursor_line: usize,
    cursor_col: usize,
}

#[inline]
fn fast_content_sample_hash(bytes: &[u8]) -> u64 {
    let n = bytes.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (n as u64);
    let mix = |h: &mut u64, slice: &[u8]| {
        for &b in slice {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    if n <= 64 {
        mix(&mut h, bytes);
    } else {
        mix(&mut h, &bytes[..16]);
        let q1 = n / 4;
        mix(&mut h, &bytes[q1..q1 + 8]);
        let mid = n / 2;
        mix(&mut h, &bytes[mid..mid + 8]);
        let q3 = (n / 4) * 3;
        mix(&mut h, &bytes[q3..q3 + 8]);
        mix(&mut h, &bytes[n - 16..]);
    }
    h
}

/// State for an open workspace code/text file tab.
#[derive(Debug, Clone)]
pub struct FileTabState {
    pub path: PathBuf,
    pub content: String,
    pub saved_content: String,
    pub dirty: bool,
    pub error: Option<String>,
    pub load_failed: bool,
    pub cursor: usize,
    pub anchor: usize,
    pub preferred_col: Option<usize>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub dragging: bool,
    pub scrollbar_drag_y: bool,
    pub last_metrics: (f32, f32),
    pub undo_stack: Vec<EditorSnapshot>,
    pub redo_stack: Vec<EditorSnapshot>,
    pub is_config_toml: bool,
    /// `true` when this tab is an untitled in-memory scratch buffer not yet backed by a disk file
    /// (e.g. opened from an AI assistant reply via "在编辑器里打开"); saving opens a Save As dialog.
    pub is_scratch: bool,
    pub toml_mode: TomlEditMode,
    pub toml_array_drafts: HashMap<String, String>,
    pub toml_add_key: String,
    pub toml_add_val: String,
    pub md_mode: MarkdownViewMode,
    pub md_folded_headings: HashSet<usize>,
    pub md_editing_block: Option<(usize, usize)>,
    pub md_editing_draft: String,
    pub md_split_ratio: f32,
    pub md_toc_open: bool,
    pub md_jump_line: Option<usize>,
    pub md_active_heading: Option<usize>,
    pub csv_mode: CsvViewMode,
    pub csv_filter: String,
    /// Optional Winc rich read-only preview for images, archives, or non-UTF-8 binary files.
    pub rich_preview: Option<crate::views::rich_preview::RichFilePreview>,
    pub find: EditorFindState,
    pub pending_scroll_to_caret: bool,
    pub pending_center_caret: bool,
    pub pending_focus_editor: bool,
    pub last_focus_tick: u64,
    /// Monotonic revision bumped whenever `content` changes (used by editor views for O(1) cache invalidation).
    pub content_rev: u64,
    text_meta_cache: Cell<FileTextMetaCache>,
}

impl FileTabState {
    /// Creates a fresh editor state positioned at the start of the document.
    pub fn new(
        path: PathBuf,
        content: String,
        error: Option<String>,
        load_failed: bool,
    ) -> Self {
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
        Self {
            path,
            saved_content: content.clone(),
            content,
            dirty: false,
            error,
            load_failed,
            cursor: 0,
            anchor: 0,
            preferred_col: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            dragging: false,
            scrollbar_drag_y: false,
            last_metrics: (7.8, 20.0),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            is_config_toml: false,
            is_scratch: false,
            toml_mode: if is_toml {
                TomlEditMode::Visual
            } else {
                TomlEditMode::Source
            },
            toml_array_drafts: HashMap::new(),
            toml_add_key: String::new(),
            toml_add_val: String::new(),
            md_mode: MarkdownViewMode::Preview,
            md_folded_headings: HashSet::new(),
            md_editing_block: None,
            md_editing_draft: String::new(),
            md_split_ratio: 0.48,
            md_toc_open: false,
            md_jump_line: None,
            md_active_heading: None,
            csv_mode: CsvViewMode::Table,
            csv_filter: String::new(),
            rich_preview: None,
            find: EditorFindState::default(),
            pending_scroll_to_caret: false,
            pending_center_caret: false,
            pending_focus_editor: false,
            last_focus_tick: 0,
            content_rev: 0,
            text_meta_cache: Cell::new(FileTextMetaCache::default()),
        }
    }

    /// Returns `true` when this file tab is an editable UTF-8 `.csv` or `.tsv` file.
    pub fn is_csv_or_tsv(&self) -> bool {
        !self.load_failed
            && self.rich_preview.is_none()
            && floatsuite_core::file_preview::csv_delimiter_for_path(&self.path).is_some()
    }

    /// Bumps the monotonic `content_rev` counter after mutating `self.content`.
    #[inline]
    pub fn bump_content_rev(&mut self) {
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    /// Returns whether this file has the `.plugin` extension.
    pub fn is_dot_plugin(&self) -> bool {
        self.path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("plugin"))
    }

    /// Returns whether this file is a `.toml` document.
    pub fn is_toml(&self) -> bool {
        self.path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
    }

    /// Returns whether this file is a Markdown (`.md` / `.markdown`) document.
    pub fn is_markdown(&self) -> bool {
        self.path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
    }

    /// Returns whether this file should render the Visual / Source dual-mode TOML editor.
    ///
    /// Every `.toml` file (including built-in `.floatsuite/config/*.toml` files carrying `[_meta]`)
    /// renders WYSIWYG via `toml_editor` with `可视化 | 源码` switching.
    pub fn uses_visual_toml_editor(&self) -> bool {
        self.is_toml()
    }

    /// Clamps `cursor` and `anchor` to valid UTF-8 char boundaries within `content`.
    pub fn clamp_offsets(&mut self) {
        self.cursor = snap_char_boundary(&self.content, self.cursor);
        self.anchor = snap_char_boundary(&self.content, self.anchor);
    }

    #[inline]
    fn current_content_key(&self) -> (usize, usize, usize, usize, u64) {
        let bytes = self.content.as_bytes();
        (
            bytes.as_ptr() as usize,
            bytes.len(),
            self.undo_stack.len(),
            self.redo_stack.len(),
            fast_content_sample_hash(bytes) ^ self.content_rev.rotate_left(17),
        )
    }

    /// Returns 1-based `(line, col)` of the active caret (matching Winc's `3:1` footer).
    ///
    /// Memoized in O(1) for unchanged content/cursor so status-bar passes avoid O(N) scans.
    pub fn cursor_line_col(&self) -> (usize, usize) {
        let pos = snap_char_boundary(&self.content, self.cursor);
        let key = self.current_content_key();
        let mut cache = self.text_meta_cache.get();
        if cache.content_key != key {
            cache.content_key = key;
            cache.has_crlf_valid = false;
            cache.cursor_valid = false;
        }
        if cache.cursor_valid {
            if cache.cursor_pos == pos {
                return (cache.cursor_line, cache.cursor_col);
            }
            // Fast incremental update when cursor moves locally within the same document.
            let dist = pos.abs_diff(cache.cursor_pos);
            if dist < pos / 2 {
                let line = if pos > cache.cursor_pos {
                    cache.cursor_line
                        + self.content.as_bytes()[cache.cursor_pos..pos]
                            .iter()
                            .filter(|&&b| b == b'\n')
                            .count()
                } else {
                    cache.cursor_line.saturating_sub(
                        self.content.as_bytes()[pos..cache.cursor_pos]
                            .iter()
                            .filter(|&&b| b == b'\n')
                            .count(),
                    )
                };
                let line_start = self.content[..pos].rfind('\n').map_or(0, |i| i + 1);
                let col = self.content[line_start..pos].chars().count() + 1;
                cache.cursor_pos = pos;
                cache.cursor_line = line;
                cache.cursor_col = col;
                self.text_meta_cache.set(cache);
                return (line, col);
            }
        }
        let prefix = &self.content[..pos];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
        let col = self.content[line_start..pos].chars().count() + 1;
        cache.cursor_valid = true;
        cache.cursor_pos = pos;
        cache.cursor_line = line;
        cache.cursor_col = col;
        self.text_meta_cache.set(cache);
        (line, col)
    }

    /// Returns `"CRLF"` if the buffer contains `\r\n`, otherwise `"LF"`.
    ///
    /// Memoized in O(1) so status-bar passes avoid O(N) full-file scans.
    pub fn line_ending_label(&self) -> &'static str {
        let key = self.current_content_key();
        let mut cache = self.text_meta_cache.get();
        if cache.content_key != key {
            cache.content_key = key;
            cache.has_crlf_valid = false;
            cache.cursor_valid = false;
        }
        if cache.has_crlf_valid {
            if !cache.has_crlf {
                return "LF";
            }
            if self
                .content
                .as_bytes()
                .get(cache.first_crlf_pos..cache.first_crlf_pos + 2)
                == Some(b"\r\n")
            {
                return "CRLF";
            }
        }
        let found = self.content.find("\r\n");
        cache.has_crlf_valid = true;
        cache.has_crlf = found.is_some();
        cache.first_crlf_pos = found.unwrap_or(0);
        self.text_meta_cache.set(cache);
        if cache.has_crlf { "CRLF" } else { "LF" }
    }
}

fn snap_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Resolves a 0-based `(line_0, col_0)` or explicit `byte_range` inside `text` into valid
/// UTF-8 `(anchor, cursor)` byte offsets.
fn resolve_range_in_text(
    text: &str,
    line_0: usize,
    col_0: Option<usize>,
    byte_range: Option<std::ops::Range<usize>>,
) -> (usize, usize) {
    if let Some(r) = byte_range {
        let s = snap_char_boundary(text, r.start);
        let e = snap_char_boundary(text, r.end.max(s));
        return (s, e);
    }
    let mut cur_line = 0usize;
    let mut line_start = 0usize;
    for (idx, b) in text.bytes().enumerate() {
        if cur_line == line_0 {
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }
    let mut line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |rel| line_start + rel);
    if line_end > line_start && text.as_bytes().get(line_end - 1) == Some(&b'\r') {
        line_end -= 1;
    }
    let line_str = &text[line_start..line_end];
    let col_bytes = match col_0 {
        Some(c) => line_str
            .char_indices()
            .nth(c)
            .map_or(line_str.len(), |(i, _)| i),
        None => 0,
    };
    let pos = snap_char_boundary(text, line_start + col_bytes);
    (pos, pos)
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

/// Operating mode of a `.http` Repeater tab (single-shot Repeater vs concurrent Fuzzer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeaterMode {
    #[default]
    Repeater,
    Fuzzer,
}

/// Lifecycle status of a Repeater tab's integrated Fuzzer run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzRunStatus {
    #[default]
    Idle,
    Running,
    Paused,
    Completed,
    Stopped,
}

/// Sortable column for the virtualized Fuzzer results table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzSortColumn {
    #[default]
    Index,
    Payload,
    Status,
    Length,
    Words,
    Lines,
    Duration,
    Flag,
    Note,
}

impl FuzzSortColumn {
    /// Maps a 0-based `cpui::Table` column index to its [`FuzzSortColumn`].
    pub const fn from_table_column(col: usize) -> Option<Self> {
        match col {
            0 => Some(Self::Index),
            1 => Some(Self::Payload),
            2 => Some(Self::Status),
            3 => Some(Self::Length),
            4 => Some(Self::Words),
            5 => Some(Self::Lines),
            6 => Some(Self::Duration),
            7 => Some(Self::Flag),
            8 => Some(Self::Note),
            _ => None,
        }
    }
}

/// Active two-stage workflow view inside Fuzzer mode (`配置` ↔ `结果`, Caido Automate style).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzViewStage {
    #[default]
    Config,
    Results,
}

/// Active sub-tab inside the Fuzzer configuration pane (`载荷` | `并发与匹配`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzConfigTab {
    #[default]
    Payloads,
    Options,
}

/// Aggregated status-code & anomaly counters for the Fuzzer results quick-filter pill bar.
#[derive(Debug, Clone, Default)]
pub struct FuzzResultsSummary {
    pub baseline_len: Option<usize>,
    pub status_counts: Vec<(u16, usize)>,
    pub error_count: usize,
    pub grep_count: usize,
    pub anomaly_count: usize,
}

/// Active inspector tab for the currently selected Fuzzer result row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FuzzInspectorTab {
    #[default]
    Response,
    Request,
}

type FuzzFilterCacheKey = (
    u64,
    u64,
    u64,
    Option<u16>,
    bool,
    bool,
    FuzzSortColumn,
    bool,
);

/// Integrated Intruder/Fuzzer state owned by a [`RepeaterTabState`].
#[derive(Debug, Clone)]
pub struct RepeaterFuzzState {
    pub stage: FuzzViewStage,
    pub config_tab: FuzzConfigTab,
    pub attack_mode: AttackMode,
    pub send_mode: crate::backend::FuzzerSendMode,
    pub payload_sets: Vec<PayloadSetConfig>,
    pub active_set_index: usize,
    pub concurrency_text: String,
    pub delay_ms_text: String,
    pub timeout_secs_text: String,
    pub grep_pattern: String,
    pub grep_regex: bool,
    pub status: FuzzRunStatus,
    pub active_run_id: u64,
    pub total_requests: usize,
    pub completed_requests: usize,
    pub started_at: Option<Instant>,
    pub elapsed_secs: f64,
    pub error: Option<String>,
    pub results: Vec<FuzzResultItem>,
    pub results_rev: u64,
    pub persisted_results_rev: u64,
    pub note_save_due_at: Option<Duration>,
    pub selected_result_index: Option<usize>,
    pub filter_search: String,
    pub filter_status: String,
    pub filter_status_code: Option<u16>,
    pub hide_404: bool,
    pub only_anomalies: bool,
    pub sort_col: FuzzSortColumn,
    pub sort_desc: bool,
    /// Native `cpui::Table` clickable column header sort state (synced to `sort_col`/`sort_desc`).
    pub table_sort: Option<cpui::Sort>,
    /// User-dragged column widths for the Fuzzer results table (negative = declared default).
    pub table_column_widths: Vec<f32>,
    pub inspector_tab: FuzzInspectorTab,
    pub inspector_view_mode: PayloadViewMode,
    pub inspector_split_ratio: f32,
    pub inspector_req_text: String,
    pub inspector_resp_text: String,
    pub inspector_resp_notice: Option<String>,
    pub inspector_rendered: Option<crate::views::response_render::RenderedResponse>,
    cached_inspector_key: Option<(usize, PayloadViewMode)>,
    cached_render_idx: Option<usize>,
    cached_summary_rev: Option<u64>,
    cached_summary: FuzzResultsSummary,
    cached_filter_key: Option<FuzzFilterCacheKey>,
    cached_filtered_indices: Vec<usize>,
    pub inspector_req_canvas: FileTabState,
    pub inspector_resp_canvas: FileTabState,
    pub left_vsplit_ratio: f32,
    pub right_vsplit_ratio: f32,
}

impl Default for RepeaterFuzzState {
    fn default() -> Self {
        Self {
            stage: FuzzViewStage::Config,
            config_tab: FuzzConfigTab::Payloads,
            attack_mode: AttackMode::Sniper,
            send_mode: crate::backend::FuzzerSendMode::Native,
            payload_sets: vec![PayloadSetConfig::default()],
            active_set_index: 0,
            concurrency_text: "10".to_owned(),
            delay_ms_text: "0".to_owned(),
            timeout_secs_text: "10".to_owned(),
            grep_pattern: String::new(),
            grep_regex: false,
            status: FuzzRunStatus::Idle,
            active_run_id: 0,
            total_requests: 0,
            completed_requests: 0,
            started_at: None,
            elapsed_secs: 0.0,
            error: None,
            results: Vec::new(),
            results_rev: 0,
            persisted_results_rev: 0,
            note_save_due_at: None,
            selected_result_index: None,
            filter_search: String::new(),
            filter_status: "ALL".to_owned(),
            filter_status_code: None,
            hide_404: false,
            only_anomalies: false,
            sort_col: FuzzSortColumn::Index,
            sort_desc: false,
            table_sort: Some(cpui::Sort::ascending(0)),
            table_column_widths: Vec::new(),
            inspector_tab: FuzzInspectorTab::Response,
            inspector_view_mode: PayloadViewMode::Pretty,
            inspector_split_ratio: 0.48,
            inspector_req_text: String::new(),
            inspector_resp_text: String::new(),
            inspector_resp_notice: None,
            inspector_rendered: None,
            cached_inspector_key: None,
            cached_render_idx: None,
            cached_summary_rev: None,
            cached_summary: FuzzResultsSummary::default(),
            cached_filter_key: None,
            cached_filtered_indices: Vec::new(),
            inspector_req_canvas: FileTabState::new(
                PathBuf::from("fuzz-request.http"),
                String::new(),
                None,
                false,
            ),
            inspector_resp_canvas: FileTabState::new(
                PathBuf::from("fuzz-response.http"),
                String::new(),
                None,
                false,
            ),
            left_vsplit_ratio: 0.46,
            right_vsplit_ratio: 0.56,
        }
    }
}

impl RepeaterFuzzState {
    /// Marks `self.results` as modified, invalidating O(1) summary and filter/sort caches.
    #[inline]
    pub fn bump_results_rev(&mut self) {
        self.results_rev = self.results_rev.wrapping_add(1);
        self.cached_summary_rev = None;
        self.cached_filter_key = None;
    }

    /// Returns cached status-code distribution & anomaly stats in O(1) on steady frames.
    pub fn cached_results_summary(&mut self) -> FuzzResultsSummary {
        if self.cached_summary_rev != Some(self.results_rev) {
            self.cached_summary = self.results_summary();
            self.cached_summary_rev = Some(self.results_rev);
        }
        self.cached_summary.clone()
    }

    /// Synchronizes `sort_col` and `sort_desc` from the clickable `cpui::Table` header state.
    pub fn sync_sort_from_table(&mut self) {
        if let Some(s) = self.table_sort {
            self.sort_col = FuzzSortColumn::from_table_column(s.column).unwrap_or_default();
            self.sort_desc = s.direction == cpui::SortDirection::Descending;
        } else {
            self.sort_col = FuzzSortColumn::Index;
            self.sort_desc = false;
        }
        self.cached_filter_key = None;
    }

    /// Returns cached filtered & sorted indices in O(1) with zero allocations on steady frames.
    pub fn ensure_filtered_sorted_indices(&mut self) -> &[usize] {
        let key: FuzzFilterCacheKey = (
            self.results_rev,
            fast_content_sample_hash(self.filter_search.as_bytes())
                ^ ((self.filter_search.len() as u64).rotate_left(13)),
            fast_content_sample_hash(self.filter_status.as_bytes()),
            self.filter_status_code,
            self.hide_404,
            self.only_anomalies,
            self.sort_col,
            self.sort_desc,
        );
        if self.cached_filter_key != Some(key) {
            let baseline = if self.only_anomalies || self.sort_col == FuzzSortColumn::Flag {
                self.cached_results_summary().baseline_len
            } else {
                None
            };
            self.cached_filtered_indices = self.compute_filtered_sorted_indices(baseline);
            self.cached_filter_key = Some(key);
        }
        &self.cached_filtered_indices
    }
    /// Ensures `payload_sets` has at least `needed` entries and clamps `active_set_index`.
    pub fn ensure_sets(&mut self, position_count: usize) -> usize {
        let needed = self.attack_mode.required_sets(position_count).max(1);
        while self.payload_sets.len() < needed {
            self.payload_sets.push(PayloadSetConfig::default());
        }
        if self.active_set_index >= needed {
            self.active_set_index = needed - 1;
        }
        needed
    }

    /// Summarizes status-code distribution, modal baseline response length, and anomaly count.
    pub fn results_summary(&self) -> FuzzResultsSummary {
        let mut status_map: std::collections::BTreeMap<u16, usize> =
            std::collections::BTreeMap::new();
        let mut len_freq: HashMap<usize, usize> = HashMap::new();
        let mut error_count = 0usize;
        let mut grep_count = 0usize;
        let mut valid_resp_count = 0usize;

        for item in &self.results {
            if item.status_code > 0 {
                *status_map.entry(item.status_code).or_insert(0) += 1;
                *len_freq.entry(item.response_len).or_insert(0) += 1;
                valid_resp_count += 1;
            } else {
                error_count += 1;
            }
            if item.grep_matched {
                grep_count += 1;
            }
        }

        let baseline_len = if valid_resp_count >= 2 {
            len_freq
                .into_iter()
                .max_by_key(|&(len, count)| (count, std::cmp::Reverse(len)))
                .and_then(|(len, count)| (count >= 2).then_some(len))
        } else {
            None
        };

        let anomaly_count = self
            .results
            .iter()
            .filter(|item| Self::is_item_anomaly(item, baseline_len))
            .count();

        FuzzResultsSummary {
            baseline_len,
            status_counts: status_map.into_iter().collect(),
            error_count,
            grep_count,
            anomaly_count,
        }
    }

    /// Returns `true` when `item` deviates from the modal response length, matched Grep, or errored.
    pub fn is_item_anomaly(item: &FuzzResultItem, baseline_len: Option<usize>) -> bool {
        item.grep_matched
            || item.error.is_some()
            || item.status_code == 0
            || baseline_len.is_some_and(|base| item.response_len != base)
    }

    /// Sort rank for the `标记` column: Grep (0) < Error (1) < Anomaly (2) < Normal position (3).
    fn flag_sort_key(item: &FuzzResultItem, baseline_len: Option<usize>) -> (u8, usize) {
        let rank = if item.grep_matched {
            0
        } else if item.error.is_some() || item.status_code == 0 {
            1
        } else if Self::is_item_anomaly(item, baseline_len) {
            2
        } else {
            3
        };
        (rank, item.position_index.unwrap_or(usize::MAX))
    }

    /// Returns indices into `self.results` matching active search/status/pill/404/anomaly filters,
    /// sorted by `self.sort_col` and `self.sort_desc`.
    pub fn filtered_sorted_indices(&self) -> Vec<usize> {
        let baseline_len = if self.only_anomalies || self.sort_col == FuzzSortColumn::Flag {
            self.results_summary().baseline_len
        } else {
            None
        };
        self.compute_filtered_sorted_indices(baseline_len)
    }

    fn compute_filtered_sorted_indices(&self, baseline_len: Option<usize>) -> Vec<usize> {
        let needle = self.filter_search.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = self
            .results
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                if self.hide_404 && item.status_code == 404 {
                    return false;
                }
                if self.only_anomalies && !Self::is_item_anomaly(item, baseline_len) {
                    return false;
                }
                if let Some(code) = self.filter_status_code {
                    if item.status_code != code {
                        return false;
                    }
                } else {
                    let status_ok = match self.filter_status.as_str() {
                        "2xx" => (200..300).contains(&item.status_code),
                        "3xx" => (300..400).contains(&item.status_code),
                        "4xx" => (400..500).contains(&item.status_code),
                        "5xx" => (500..600).contains(&item.status_code),
                        "ERR" => item.error.is_some() || item.status_code == 0,
                        "GREP" => item.grep_matched,
                        _ => true,
                    };
                    if !status_ok {
                        return false;
                    }
                }
                if needle.is_empty() {
                    return true;
                }
                item.payloads
                    .iter()
                    .any(|p| p.to_ascii_lowercase().contains(&needle))
                    || item.status_code.to_string().contains(&needle)
                    || item.note.to_ascii_lowercase().contains(&needle)
                    || item
                        .error
                        .as_deref()
                        .is_some_and(|e| e.to_ascii_lowercase().contains(&needle))
            })
            .map(|(i, _)| i)
            .collect();

        indices.sort_by(|&a, &b| {
            let ia = &self.results[a];
            let ib = &self.results[b];
            let ord = match self.sort_col {
                FuzzSortColumn::Index => ia.index.cmp(&ib.index),
                FuzzSortColumn::Payload => ia
                    .payloads
                    .cmp(&ib.payloads)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Status => ia
                    .status_code
                    .cmp(&ib.status_code)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Length => ia
                    .response_len
                    .cmp(&ib.response_len)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Words => ia
                    .word_count
                    .cmp(&ib.word_count)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Lines => ia
                    .line_count
                    .cmp(&ib.line_count)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Duration => ia
                    .duration_ms
                    .cmp(&ib.duration_ms)
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Flag => Self::flag_sort_key(ia, baseline_len)
                    .cmp(&Self::flag_sort_key(ib, baseline_len))
                    .then_with(|| ia.index.cmp(&ib.index)),
                FuzzSortColumn::Note => match (ia.note.is_empty(), ib.note.is_empty()) {
                    (true, true) => return ia.index.cmp(&ib.index),
                    (true, false) => return std::cmp::Ordering::Greater,
                    (false, true) => return std::cmp::Ordering::Less,
                    (false, false) => ia.note.cmp(&ib.note).then_with(|| ia.index.cmp(&ib.index)),
                },
            };
            if self.sort_desc { ord.reverse() } else { ord }
        });
        indices
    }

    /// Formats the selected fuzz result row's Request & Response into cached inspector buffers.
    pub fn sync_inspector(&mut self) {
        let Some(idx) = self.selected_result_index else {
            self.inspector_req_text.clear();
            self.inspector_resp_text.clear();
            self.inspector_resp_notice = None;
            self.inspector_rendered = None;
            self.cached_inspector_key = None;
            self.cached_render_idx = None;
            return;
        };
        let Some(item) = self.results.get(idx) else {
            self.selected_result_index = None;
            self.cached_inspector_key = None;
            self.cached_render_idx = None;
            return;
        };

        if self.inspector_view_mode == PayloadViewMode::Render
            && self.cached_render_idx != Some(idx)
        {
            self.inspector_rendered = item
                .response
                .as_ref()
                .map(crate::views::response_render::build_rendered_response);
            self.cached_render_idx = Some(idx);
        }

        let key = (idx, self.inspector_view_mode);
        if self.cached_inspector_key == Some(key) {
            return;
        }
        self.inspector_req_text = String::from_utf8_lossy(&item.request_raw).into_owned();
        if let Some(resp) = item.response.as_ref() {
            let mode = if self.inspector_view_mode == PayloadViewMode::Render {
                PayloadViewMode::Pretty
            } else {
                self.inspector_view_mode
            };
            let (text, notice) = format_raw_response_preview(resp, mode);
            self.inspector_resp_text = text;
            self.inspector_resp_notice = notice;
        } else if let Some(err) = item.error.as_deref() {
            self.inspector_resp_text = format!("请求失败: {err}");
            self.inspector_resp_notice = None;
        } else {
            self.inspector_resp_text.clear();
            self.inspector_resp_notice = None;
        }
        self.inspector_req_canvas.scroll_y = 0.0;
        self.inspector_req_canvas.scroll_x = 0.0;
        self.inspector_req_canvas.cursor = 0;
        self.inspector_req_canvas.anchor = 0;
        self.inspector_resp_canvas.scroll_y = 0.0;
        self.inspector_resp_canvas.scroll_x = 0.0;
        self.inspector_resp_canvas.cursor = 0;
        self.inspector_resp_canvas.anchor = 0;
        self.cached_inspector_key = Some(key);
    }

    pub fn invalidate_inspector_cache(&mut self) {
        self.cached_inspector_key = None;
        self.cached_render_idx = None;
    }
}

/// Execution transport for Repeater requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeaterSendMode {
    /// Native Rust raw HTTP/1.1 wire client.
    #[default]
    Native,
    /// Sends inside the active Browser Console tab via `fetch(..., { credentials: "include" })`
    /// plus optional workspace `pre_request_js` signing hook.
    BrowserConsole,
}

/// Which connected browser tab a Repeater / Fuzzer uses when sending via Browser Console.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BrowserTargetSelection {
    /// Automatically match a connected tab whose `scheme://host:port` matches the request target.
    #[default]
    AutoOrigin,
    /// Explicitly pinned to a specific CDP target ID (for multi-account or intentional CORS tests).
    Pinned(String),
}

/// Result of resolving which CDP browser tab will execute a request for a given origin.
#[derive(Debug, Clone)]
pub struct ResolvedBrowserTarget {
    pub connected: bool,
    pub req_origin: Option<String>,
    /// Target that will actually execute the request right now.
    pub target: Option<floatsuite_core::browser_cdp::CdpTarget>,
    /// Whether `target`'s origin matches `req_origin`.
    pub origin_matched: bool,
    /// Any connected tab matching `req_origin` (even if the user pinned a different tab).
    pub same_origin_candidate: Option<floatsuite_core::browser_cdp::CdpTarget>,
}

/// Extracts canonical lowercase `scheme://host[:port]` origin from a URL (stripping `:80`/`:443`).
pub fn normalize_url_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    // Strip optional userinfo (`user:pass@`).
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let (host_part, port_part) = if let Some(after_bracket) = hostport.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']')?;
        let port = tail.strip_prefix(':').unwrap_or("");
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_ascii_lowercase(), p)
    } else {
        (hostport.to_ascii_lowercase(), "")
    };
    if host_part.is_empty() {
        return None;
    }
    let port_num: Option<u16> = if port_part.is_empty() {
        None
    } else {
        port_part.parse::<u16>().ok()
    };
    let omit_port = matches!(
        (scheme.as_str(), port_num),
        ("http", None | Some(80)) | ("https", None | Some(443))
    );
    if omit_port {
        Some(format!("{scheme}://{host_part}"))
    } else {
        port_num.map(|p| format!("{scheme}://{host_part}:{p}"))
    }
}

/// Formats Repeater/Fuzzer `(scheme, host, port)` fields into a canonical origin string.
pub fn format_endpoint_origin(scheme: &str, host: &str, port: &str) -> Option<String> {
    let s = scheme.trim().to_ascii_lowercase();
    let h = host.trim();
    if (s != "http" && s != "https") || h.is_empty() {
        return None;
    }
    let host_fmt = if h.contains(':') && !h.starts_with('[') {
        format!("[{h}]")
    } else {
        h.to_owned()
    };
    let p = port.trim();
    let candidate = if p.is_empty() {
        format!("{s}://{host_fmt}")
    } else {
        format!("{s}://{host_fmt}:{p}")
    };
    normalize_url_origin(&candidate)
}

/// Formats a validated [`TargetEndpoint`] into a canonical origin string.
pub fn format_target_origin(target: &TargetEndpoint) -> String {
    format_endpoint_origin(&target.scheme, &target.host, &target.port.to_string())
        .unwrap_or_else(|| format!("{}://{}:{}", target.scheme, target.host, target.port))
}

/// Pure target-tab resolution shared by send execution and UI status indicators.
pub fn resolve_browser_target_in_list(
    connected: bool,
    targets: &[floatsuite_core::browser_cdp::CdpTarget],
    selected_console_id: Option<&str>,
    selection: &BrowserTargetSelection,
    req_origin: Option<&str>,
) -> ResolvedBrowserTarget {
    if !connected {
        return ResolvedBrowserTarget {
            connected: false,
            req_origin: req_origin.map(str::to_owned),
            target: None,
            origin_matched: false,
            same_origin_candidate: None,
        };
    }
    let usable = |t: &&floatsuite_core::browser_cdp::CdpTarget| !t.ws_debugger_url.trim().is_empty();
    let matches_origin = |t: &floatsuite_core::browser_cdp::CdpTarget| -> bool {
        req_origin.is_some_and(|want| normalize_url_origin(&t.url).as_deref() == Some(want))
    };

    let selected_console = selected_console_id
        .and_then(|id| targets.iter().find(|t| t.id == id && usable(t)))
        .or_else(|| targets.iter().find(|t| usable(t)));

    let same_origin_candidate = selected_console
        .filter(|t| matches_origin(t))
        .or_else(|| targets.iter().find(|t| usable(t) && matches_origin(t)))
        .cloned();

    let target = match selection {
        BrowserTargetSelection::AutoOrigin => same_origin_candidate
            .clone()
            .or_else(|| selected_console.cloned()),
        BrowserTargetSelection::Pinned(id) => targets
            .iter()
            .find(|t| t.id == *id && usable(t))
            .cloned()
            .or_else(|| same_origin_candidate.clone())
            .or_else(|| selected_console.cloned()),
    };

    let origin_matched = target.as_ref().is_some_and(matches_origin);

    ResolvedBrowserTarget {
        connected: true,
        req_origin: req_origin.map(str::to_owned),
        target,
        origin_matched,
        same_origin_candidate,
    }
}

/// State for an open `.http` Repeater tab.
#[derive(Debug, Clone)]
pub struct RepeaterTabState {
    pub path: Option<PathBuf>,
    pub mode: RepeaterMode,
    pub send_mode: RepeaterSendMode,
    pub browser_target: BrowserTargetSelection,
    pub fuzz: RepeaterFuzzState,
    pub scheme: String,
    pub host: String,
    pub port: String,
    pub head_text: String,
    pub body: RequestBody,
    pub raw_editor: String,
    pub auto_content_length: bool,
    pub dirty: bool,
    pub auto_save_due_at: Option<Duration>,
    pub saved_snapshot: String,
    pub saved_target: TargetEndpoint,
    pub saved_auto_content_length: bool,
    pub saved_head_text: String,
    pub sending: bool,
    pub active_send_id: u64,
    pub view_mode: PayloadViewMode,
    pub history: Vec<RepeaterHistoryItem>,
    pub history_index: Option<usize>,
    pub split_ratio: f32,
    pub error: Option<String>,
    pub error_is_send: bool,
    pub parse_failed: bool,
    pub body_preview_text: String,
    pub body_preview_notice: Option<String>,
    pub resp_view_text: String,
    pub resp_view_notice: Option<String>,
    pub resp_rendered: Option<crate::views::response_render::RenderedResponse>,
    cached_render_idx: Option<usize>,
    pub req_canvas: FileTabState,
    pub resp_canvas: FileTabState,
    resp_preview_cache: HashMap<(usize, PayloadViewMode), (String, Option<String>)>,
    cached_resp_key: Option<(usize, PayloadViewMode)>,
    pub preview_format_count: u64,
}

const MAX_PREVIEW_CACHE_ENTRIES: usize = 64;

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
        let req_path = path
            .clone()
            .unwrap_or_else(|| PathBuf::from("request.http"));
        Self {
            path,
            mode: RepeaterMode::Repeater,
            send_mode: RepeaterSendMode::Native,
            browser_target: BrowserTargetSelection::AutoOrigin,
            fuzz: RepeaterFuzzState::default(),
            scheme: doc.target.scheme.clone(),
            host: doc.target.host.clone(),
            port: doc.target.port.to_string(),
            head_text: doc.head_text.clone(),
            body: doc.body,
            raw_editor,
            auto_content_length: doc.auto_content_length,
            dirty: false,
            auto_save_due_at: None,
            saved_snapshot,
            saved_target: doc.target,
            saved_auto_content_length: doc.auto_content_length,
            saved_head_text: doc.head_text,
            sending: false,
            active_send_id: 0,
            view_mode: PayloadViewMode::Pretty,
            history: Vec::new(),
            history_index: None,
            split_ratio: 0.5,
            error: None,
            error_is_send: false,
            parse_failed: false,
            body_preview_text,
            body_preview_notice,
            resp_view_text: String::new(),
            resp_view_notice: None,
            resp_rendered: None,
            cached_render_idx: None,
            req_canvas: FileTabState::new(req_path, String::new(), None, false),
            resp_canvas: FileTabState::new(
                PathBuf::from("response.http"),
                String::new(),
                None,
                false,
            ),
            resp_preview_cache: HashMap::new(),
            cached_resp_key: None,
            preview_format_count: 0,
        }
    }

    /// Preserves raw contents of a malformed `.http` file without substituting a writable target.
    pub fn from_parse_error(path: PathBuf, raw_content: String, error_msg: String) -> Self {
        let req_path = path.clone();
        Self {
            path: Some(path),
            mode: RepeaterMode::Repeater,
            send_mode: RepeaterSendMode::Native,
            browser_target: BrowserTargetSelection::AutoOrigin,
            fuzz: RepeaterFuzzState::default(),
            scheme: String::new(),
            host: String::new(),
            port: String::new(),
            head_text: raw_content.clone(),
            body: RequestBody::Utf8(String::new()),
            raw_editor: raw_content.clone(),
            auto_content_length: true,
            dirty: false,
            auto_save_due_at: None,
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
            split_ratio: 0.5,
            error: Some(error_msg),
            error_is_send: false,
            parse_failed: true,
            body_preview_text: String::new(),
            body_preview_notice: None,
            resp_view_text: String::new(),
            resp_view_notice: None,
            resp_rendered: None,
            cached_render_idx: None,
            req_canvas: FileTabState::new(req_path, String::new(), None, false),
            resp_canvas: FileTabState::new(
                PathBuf::from("response.http"),
                String::new(),
                None,
                false,
            ),
            resp_preview_cache: HashMap::new(),
            cached_resp_key: None,
            preview_format_count: 0,
        }
    }

    /// Re-applies an externally reloaded [`HttpFileDoc`] to a clean `.http` tab while
    /// preserving response history and view state.
    pub fn apply_disk_doc(&mut self, doc: HttpFileDoc) {
        let inline_editable = doc.is_inline_editable();
        let serialized = serialize_http_file(&doc);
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
        self.scheme = doc.target.scheme.clone();
        self.host = doc.target.host.clone();
        self.port = doc.target.port.to_string();
        self.head_text = doc.head_text.clone();
        self.body = doc.body;
        self.raw_editor = raw_editor;
        self.auto_content_length = doc.auto_content_length;
        self.saved_snapshot = serialized;
        self.saved_target = doc.target;
        self.saved_auto_content_length = doc.auto_content_length;
        self.saved_head_text = doc.head_text;
        self.body_preview_text = body_preview_text;
        self.body_preview_notice = body_preview_notice;
        self.dirty = false;
        self.error = None;
        self.error_is_send = false;
        self.parse_failed = false;
    }

    /// Shows an externally changed but malformed `.http` file as read-only raw content without
    /// substituting a writable target, preserving response history and view state.
    pub fn apply_disk_parse_error(&mut self, raw_content: String, error_msg: String) {
        self.scheme.clear();
        self.host.clear();
        self.port.clear();
        self.head_text = raw_content.clone();
        self.body = RequestBody::Utf8(String::new());
        self.raw_editor = raw_content.clone();
        self.auto_content_length = true;
        self.saved_snapshot = raw_content.clone();
        self.saved_target = TargetEndpoint {
            scheme: String::new(),
            host: String::new(),
            port: 0,
        };
        self.saved_auto_content_length = true;
        self.saved_head_text = raw_content;
        self.dirty = false;
        self.error = Some(error_msg);
        self.error_is_send = false;
        self.parse_failed = true;
        self.body_preview_text.clear();
        self.body_preview_notice = None;
    }

    /// Returns `true` iff the request body is UTF-8 and within `MAX_INLINE_EDIT_BYTES`.
    pub fn is_inline_editable(&self) -> bool {
        is_inline_editable_body(&self.body)
    }

    /// Computes a `http(s)://host[:port]/path` base URL for native WebView subresource resolution.
    pub fn active_base_url(&self) -> Option<String> {
        let host = self.host.trim();
        if host.is_empty() {
            return None;
        }
        let scheme = if self.scheme.eq_ignore_ascii_case("http") {
            "http"
        } else {
            "https"
        };
        let default_port = if scheme == "http" { "80" } else { "443" };
        let port = self.port.trim();
        let src = if self.is_inline_editable() {
            self.raw_editor.as_str()
        } else {
            self.head_text.as_str()
        };
        let raw_target = src
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        if raw_target.starts_with("http://") || raw_target.starts_with("https://") {
            return Some(raw_target.to_owned());
        }
        let path = if raw_target.starts_with('/') {
            raw_target.to_owned()
        } else {
            format!("/{raw_target}")
        };
        if port.is_empty() || port == default_port {
            Some(format!("{scheme}://{host}{path}"))
        } else {
            Some(format!("{scheme}://{host}:{port}{path}"))
        }
    }

    /// Recomputes cached response preview text from the active history entry and `view_mode`,
    /// reusing memoized `(history_index, view_mode)` entries to avoid re-decompressing or
    /// re-formatting on repeated toggles or frames.
    pub fn sync_response_view(&mut self) {
        let Some(idx) = self.history_index else {
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            self.resp_rendered = None;
            self.cached_render_idx = None;
            self.cached_resp_key = None;
            return;
        };
        if self.view_mode == PayloadViewMode::Render {
            if self.cached_render_idx != Some(idx) {
                self.resp_rendered = self
                    .history
                    .get(idx)
                    .and_then(|item| item.raw_response.as_ref())
                    .map(crate::views::response_render::build_rendered_response);
                self.cached_render_idx = Some(idx);
            }
            return;
        }
        let key = (idx, self.view_mode);
        if self.cached_resp_key == Some(key) {
            return;
        }
        let Some(item) = self.history.get(idx) else {
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            self.cached_resp_key = None;
            return;
        };
        let Some(resp) = &item.raw_response else {
            self.resp_view_text.clear();
            self.resp_view_notice = None;
            self.cached_resp_key = Some(key);
            return;
        };
        if let Some((text, notice)) = self.resp_preview_cache.get(&key) {
            self.resp_view_text = text.clone();
            self.resp_view_notice = notice.clone();
            self.resp_canvas.scroll_y = 0.0;
            self.resp_canvas.scroll_x = 0.0;
            self.resp_canvas.cursor = 0;
            self.resp_canvas.anchor = 0;
            self.cached_resp_key = Some(key);
            return;
        }
        let (text, notice) = format_raw_response_preview(resp, self.view_mode);
        self.preview_format_count = self.preview_format_count.saturating_add(1);
        if self.resp_preview_cache.len() >= MAX_PREVIEW_CACHE_ENTRIES {
            self.resp_preview_cache.clear();
        }
        self.resp_preview_cache
            .insert(key, (text.clone(), notice.clone()));
        self.resp_view_text = text;
        self.resp_view_notice = notice;
        self.resp_canvas.scroll_y = 0.0;
        self.resp_canvas.scroll_x = 0.0;
        self.resp_canvas.cursor = 0;
        self.resp_canvas.anchor = 0;
        self.cached_resp_key = Some(key);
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
            self.error_is_send = self.error.is_some();
            self.sync_response_view();
        }
    }

    /// Parses and validates `self.port` against `self.scheme`.
    ///
    /// Empty input defaults to `80` for `http` and `443` for `https`; non-empty invalid
    /// values (`"0"`, leading `+`, non-digits, `> 65535`) return an error instead of falling back.
    pub fn parse_port(&self) -> Result<u16, String> {
        let trimmed = self.port.trim();
        if trimmed.is_empty() {
            return Ok(if self.scheme.eq_ignore_ascii_case("http") {
                80
            } else {
                443
            });
        }
        if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("无效端口号: {trimmed}（请输入 1-65535）"));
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
        if self.validated_target().is_err() {
            return true;
        }
        if self.is_inline_editable() {
            serialize_http_file(&self.to_doc()) != self.saved_snapshot
        } else {
            self.current_target() != self.saved_target
                || self.auto_content_length != self.saved_auto_content_length
                || self.head_text != self.saved_head_text
        }
    }

    /// Updates saved metadata snapshots after writing the `.http` file to disk.
    ///
    /// Keeps `head_text` and `body` in sync with the saved document, transitioning to
    /// body-protection mode if an inline-editable body grew beyond `MAX_INLINE_EDIT_BYTES`.
    pub fn mark_saved(&mut self, doc: &HttpFileDoc, serialized: String) {
        let was_inline = self.is_inline_editable();
        self.head_text = doc.head_text.clone();
        if was_inline {
            self.body = doc.body.clone();
            if !self.is_inline_editable() {
                let (preview, notice) = format_body_protection_preview(&self.body);
                self.body_preview_text = preview;
                self.body_preview_notice = notice;
                self.raw_editor = self.head_text.clone();
            }
        }
        self.saved_snapshot = serialized;
        self.saved_target = doc.target.clone();
        self.saved_auto_content_length = doc.auto_content_length;
        self.saved_head_text = doc.head_text.clone();
        self.dirty = false;
        self.error = None;
        self.error_is_send = false;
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

/// State for an interactive PTY terminal instance (Tab or floating bottom panel).
pub struct TerminalTabState {
    pub id: u64,
    pub title: String,
    pub cwd: PathBuf,
    pub cwd_display: String,
    pub session: Option<TerminalSession>,
    pub error: Option<String>,
    pub scrollback_offset: usize,
    /// Continuous scrollback distance from the live bottom in logical pixels (for silky sub-row scrolling).
    pub scroll_px: f32,
    /// Target continuous scrollback distance in logical pixels (smoothed for notched mouse wheels).
    pub scroll_target_px: f32,
    /// Timestamp (`ui.elapsed()`) of the previous smooth-scroll animation frame.
    pub scroll_last_frame: Option<Duration>,
    /// Previous frame's terminal canvas rect (used for zero-latency same-frame scroll hover detection).
    pub last_canvas_rect: Option<cpui::Rect>,
    pub scroll_accum: f32,
    pub last_grid_size: (u16, u16),
    pub last_cell_metrics: (f32, f32),
    pub selection: Option<TerminalSelection>,
    pub scrollbar_drag: bool,
    pub cached_snapshot: Option<TerminalSnapshot>,
    pub cached_revision: u64,
    pub live_title: String,
    pub live_title_rev: u64,
    pub snapshot_builds: u64,
    pub pending_focus: bool,
}

impl TerminalTabState {
    /// Refreshes `cached_snapshot` in-place via [`TerminalSession::snapshot_into`] when the PTY
    /// revision has advanced (reusing the `cells` Vec capacity across PTY bursts), and clamps
    /// `scrollback_offset` against live `scrollback_len`.
    pub fn refresh_snapshot(&mut self) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let rev = session.revision();
        if self.cached_snapshot.is_none() || self.cached_revision != rev {
            let snap = self
                .cached_snapshot
                .get_or_insert_with(TerminalSnapshot::default);
            session.snapshot_into(snap);
            self.cached_revision = rev;
            self.snapshot_builds = self.snapshot_builds.saturating_add(1);
        }

        // Clamp `scrollback_offset` against live `scrollback_len` so clearing scrollback
        // (`\x1b[3J`), resizing, or PTY reset never leaves a stale `"回到底部"` pill stuck.
        if let Some(snap) = self.cached_snapshot.as_mut() {
            let clamped = self.scrollback_offset.min(snap.scrollback_len);
            if clamped != self.scrollback_offset {
                self.scrollback_offset = clamped;
                session.set_scrollback_offset(clamped);
                let new_rev = session.revision();
                if new_rev != self.cached_revision {
                    session.snapshot_into(snap);
                    self.cached_revision = new_rev;
                    self.snapshot_builds = self.snapshot_builds.saturating_add(1);
                }
            }
        }
    }

    /// Syncs `live_title` from the session's OSC 0/1/2 callback in O(1) (single atomic check).
    pub fn sync_live_title(&mut self) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let rev = session.title_revision();
        if rev != self.live_title_rev {
            self.live_title = session.title();
            self.live_title_rev = rev;
            return true;
        }
        false
    }

    /// Returns the clean display label for a terminal tab pill (live OSC title or shell name).
    pub fn display_label(&self) -> &str {
        let live = self.live_title.trim();
        if !live.is_empty() {
            return live;
        }
        if let Some(snap) = &self.cached_snapshot {
            let t = snap.title.trim();
            if !t.is_empty() {
                return t;
            }
        }
        if let Some(session) = &self.session {
            let name = session.shell_name();
            if !name.is_empty() {
                return name;
            }
        }
        &self.title
    }
}

/// State for the Proxy view.
#[derive(Debug, Clone)]
pub struct ProxyState {
    pub running: bool,
    pub bound_addr: Option<String>,
    pub listen_addr_input: String,
    pub intercept_enabled: bool,
    pub auto_content_length: bool,
    pub strict_upstream_tls: bool,
    pub rules: ProxyRuntimeRules,
    pub queue: Vec<InterceptedRequest>,
    pub selected_id: Option<u64>,
    pub queue_split_size: f32,
    pub request_view: ProxyRequestViewMode,
    pub response_view: PayloadViewMode,
    pub assoc_req_view: PayloadViewMode,
    pub resp_split_ratio: f32,
    pub editor_req_id: Option<u64>,
    pub editor_target_display: String,
    pub editor_target_scheme: String,
    pub editor_target_host: String,
    pub editor_target_port: String,
    pub editor_target_dirty: bool,
    pub editor_head: String,
    pub editor_body: RequestBody,
    pub editor_unified: String,
    pub editor_body_preview: String,
    pub editor_body_notice: Option<String>,
    pub editor_split_size: f32,
    pub editor_dirty: bool,
    /// Syntax-highlighted editable canvas for the currently intercepted Request or Response.
    pub editor_canvas: FileTabState,
    /// Syntax-highlighted read-only canvas for `Pretty` view of the intercepted message.
    pub pretty_canvas: FileTabState,
    pub pretty_text: String,
    pub pretty_notice: Option<String>,
    pub pretty_dirty: bool,
    /// Cached hex dump for `Hex` view of the intercepted request (reflecting live edits).
    pub hex_text: String,
    pub hex_dirty: bool,
    /// Original Request sent upstream (shown read-only on the left pane when intercepting a Response).
    pub assoc_req_raw: String,
    pub assoc_req_display: String,
    pub assoc_req_canvas: FileTabState,
    /// Lazily-built Render representation for an intercepted Response.
    pub resp_rendered: Option<crate::views::response_render::RenderedResponse>,
    pub resp_rendered_dirty: bool,
    // Inline draft inputs for the `Proxy Settings` sub-tab
    pub new_include_host: String,
    pub new_exclude_host: String,
    pub new_exclude_ext: String,
    pub new_tls_passthrough: String,
    pub new_host_override_host: String,
    pub new_host_override_ip: String,
    pub new_upstream_dest: String,
    pub new_upstream_kind: UpstreamProxyKind,
    pub new_upstream_host: String,
    pub new_upstream_port: String,
    pub new_upstream_user: String,
    pub new_upstream_pass: String,
    pub new_downstream_name: String,
    pub new_downstream_kind: DownstreamProxyKind,
    pub new_downstream_host: String,
    pub new_downstream_port: String,
    pub new_downstream_user: String,
    pub new_downstream_pass: String,
    pub new_downstream_note: String,
    pub new_mr_scope: MatchReplaceScope,
    pub new_mr_match: String,
    pub new_mr_replace: String,
    pub new_mr_case_sensitive: bool,
    pub new_mr_comment: String,
    pub proxy_cmd_display: String,
    proxy_cmd_addr: String,
    /// Raw template of `.floatsuite/stream.proxy`, rendered in the idle Proxy view with
    /// placeholders substituted for the live export command and Root CA path.
    pub stream_proxy_template: String,
    rendered_stream_proxy_cache: String,
    rendered_stream_proxy_key: (String, String, String),
    pub last_error: Option<String>,
}

impl ProxyState {
    /// Returns `true` iff the intercepted request body is inline editable as UTF-8.
    pub fn is_inline_editable(&self) -> bool {
        is_inline_editable_body(&self.editor_body)
    }

    /// Keeps `proxy_cmd_display` synchronized with the active proxy address without
    /// allocating on unchanged frames.
    pub fn sync_proxy_cmd_display(&mut self) {
        let addr = self
            .bound_addr
            .as_deref()
            .unwrap_or(self.listen_addr_input.as_str());
        if self.proxy_cmd_addr != addr {
            self.proxy_cmd_addr.clear();
            self.proxy_cmd_addr.push_str(addr);
            self.proxy_cmd_display = format!(
                "export http_proxy=http://{addr} https_proxy=http://{addr} HTTP_PROXY=http://{addr} HTTPS_PROXY=http://{addr}"
            );
        }
    }

    /// Returns the rendered `.floatsuite/stream.proxy` idle guide, rebuilding only when the
    /// template, live proxy command, or CA cert path changes.
    pub fn rendered_stream_proxy(&mut self, ca_cert_display: &str) -> &str {
        if self.rendered_stream_proxy_key.0 != self.stream_proxy_template
            || self.rendered_stream_proxy_key.1 != self.proxy_cmd_display
            || self.rendered_stream_proxy_key.2 != ca_cert_display
        {
            self.rendered_stream_proxy_cache =
                floatsuite_core::workspace::render_stream_proxy_content(
                    &self.stream_proxy_template,
                    &self.proxy_cmd_display,
                    ca_cert_display,
                );
            self.rendered_stream_proxy_key.0.clear();
            self.rendered_stream_proxy_key
                .0
                .push_str(&self.stream_proxy_template);
            self.rendered_stream_proxy_key.1.clear();
            self.rendered_stream_proxy_key
                .1
                .push_str(&self.proxy_cmd_display);
            self.rendered_stream_proxy_key.2.clear();
            self.rendered_stream_proxy_key.2.push_str(ca_cert_display);
        }
        &self.rendered_stream_proxy_cache
    }

    fn clear_editor(&mut self) {
        self.selected_id = None;
        self.editor_req_id = None;
        self.editor_target_display.clear();
        self.editor_target_scheme.clear();
        self.editor_target_host.clear();
        self.editor_target_port.clear();
        self.editor_target_dirty = false;
        self.editor_head.clear();
        self.editor_body = RequestBody::Utf8(String::new());
        self.editor_unified.clear();
        self.editor_body_preview.clear();
        self.editor_body_notice = None;
        self.editor_dirty = false;
        self.editor_canvas = FileTabState::new(PathBuf::from("proxy-msg.http"), String::new(), None, false);
        self.pretty_canvas = FileTabState::new(PathBuf::from("proxy-pretty.http"), String::new(), None, false);
        self.pretty_text.clear();
        self.pretty_notice = None;
        self.pretty_dirty = true;
        self.hex_text.clear();
        self.hex_dirty = true;
        self.assoc_req_raw.clear();
        self.assoc_req_display.clear();
        self.assoc_req_canvas = FileTabState::new(PathBuf::from("proxy-assoc-req.http"), String::new(), None, false);
        self.resp_rendered = None;
        self.resp_rendered_dirty = true;
    }

    /// Recomputes `pretty_text` from the current intercepted message using the same 512 KiB &
    /// binary-safe HTTP/HTML/JSON/CSS/JS/Form formatter used by Repeater & History.
    pub fn sync_pretty_preview(&mut self) {
        if !self.pretty_dirty {
            return;
        }
        let inline_editable = self.is_inline_editable();
        let (head_str, body_bytes): (String, Vec<u8>) = if inline_editable {
            let (h, b) = split_head_and_body_str(&self.editor_unified);
            (h, b.into_bytes())
        } else {
            let bytes = match &self.editor_body {
                RequestBody::Utf8(s) => s.as_bytes().to_vec(),
                RequestBody::RawBytes(b) => b.clone(),
            };
            (self.editor_head.clone(), bytes)
        };
        let ct = extract_header_value_ci(&head_str, "content-type");
        let ce = extract_header_value_ci(&head_str, "content-encoding");
        let body_decompressed = self
            .selected_request()
            .is_some_and(|r| r.body_decompressed);
        let eff_ce = if body_decompressed { None } else { ce.as_deref() };
        let (text, notice) = format_head_and_body_preview(
            head_str.as_bytes(),
            &body_bytes,
            ct.as_deref(),
            eff_ce,
            PayloadViewMode::Pretty,
        );
        self.pretty_text = text;
        self.pretty_notice = notice;
        self.pretty_dirty = false;
    }

    /// Recomputes `hex_text` lazily from live edited wire bytes (when modified) or `original_wire`
    /// (capped at 16 KiB) so `Hex` view never reformats every frame and reflects live edits.
    pub fn sync_hex_preview(&mut self) {
        const HEX_CAP: usize = 16 * 1024;
        if !self.hex_dirty {
            return;
        }
        if !self.editor_dirty
            && let Some(req) = self.selected_request()
        {
            self.hex_text = format_hex_dump(&req.original_wire, HEX_CAP);
            self.hex_dirty = false;
            return;
        }
        let (head_str, body_bytes): (String, Vec<u8>) = if self.is_inline_editable() {
            let (h, b) = split_head_and_body_str(&self.editor_unified);
            (h, b.into_bytes())
        } else {
            let bytes = match &self.editor_body {
                RequestBody::Utf8(s) => s.as_bytes().to_vec(),
                RequestBody::RawBytes(b) => b.clone(),
            };
            (self.editor_head.clone(), bytes)
        };
        let head_crlf = head_str.replace("\r\n", "\n").replace('\n', "\r\n");
        let mut wire = Vec::with_capacity(head_crlf.len() + 4 + body_bytes.len().min(HEX_CAP));
        wire.extend_from_slice(head_crlf.as_bytes());
        wire.extend_from_slice(b"\r\n\r\n");
        wire.extend_from_slice(&body_bytes);
        self.hex_text = format_hex_dump(&wire, HEX_CAP);
        self.hex_dirty = false;
    }

    /// Recomputes `assoc_req_display` for the left read-only Request pane during Response interception.
    pub fn sync_assoc_req_display(&mut self) {
        if self.assoc_req_raw.is_empty() {
            self.assoc_req_display.clear();
            return;
        }
        if self.assoc_req_view == PayloadViewMode::Pretty {
            let (h, b) = split_head_and_body_str(&self.assoc_req_raw);
            let ct = extract_header_value_ci(&h, "content-type");
            let ce = extract_header_value_ci(&h, "content-encoding");
            self.assoc_req_display = format_head_and_body_preview(
                h.as_bytes(),
                b.as_bytes(),
                ct.as_deref(),
                ce.as_deref(),
                PayloadViewMode::Pretty,
            )
            .0;
        } else {
            self.assoc_req_display = self.assoc_req_raw.clone();
        }
    }

    /// Lazily builds `resp_rendered` for an intercepted Response when `Render` mode is active.
    pub fn sync_resp_rendered(&mut self) {
        if !self.resp_rendered_dirty && self.resp_rendered.is_some() {
            return;
        }
        let inline_editable = self.is_inline_editable();
        let (head_str, body_bytes): (String, Vec<u8>) = if inline_editable {
            let (h, b) = split_head_and_body_str(&self.editor_unified);
            (h, b.into_bytes())
        } else {
            let bytes = match &self.editor_body {
                RequestBody::Utf8(s) => s.as_bytes().to_vec(),
                RequestBody::RawBytes(b) => b.clone(),
            };
            (self.editor_head.clone(), bytes)
        };
        let ct = extract_header_value_ci(&head_str, "content-type");
        let ce = extract_header_value_ci(&head_str, "content-encoding");
        let body_decompressed = self
            .selected_request()
            .is_some_and(|r| r.body_decompressed);
        let eff_ce = if body_decompressed { None } else { ce.as_deref() };
        self.resp_rendered = Some(
            crate::views::response_render::build_rendered_response_from_parts(
                &body_bytes,
                ct.as_deref(),
                eff_ce,
            ),
        );
        self.resp_rendered_dirty = false;
    }

    /// Computes a `http(s)://host[:port]/path` base URL for the currently selected intercepted item.
    pub fn response_base_url(&self) -> Option<String> {
        let req = self.selected_request()?;
        let default_port = if req.target.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let path = req
            .request_summary
            .as_deref()
            .and_then(|s| s.split_whitespace().nth(1))
            .unwrap_or("/");
        if path.starts_with("http://") || path.starts_with("https://") {
            return Some(path.to_owned());
        }
        let norm_path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        if req.target.port == default_port {
            Some(format!("{}://{}{}", req.target.scheme, req.target.host, norm_path))
        } else {
            Some(format!(
                "{}://{}:{}{}",
                req.target.scheme, req.target.host, req.target.port, norm_path
            ))
        }
    }

    /// Returns the currently selected intercepted request (falling back to the queue head).
    pub fn selected_request(&self) -> Option<&InterceptedRequest> {
        if let Some(id) = self.selected_id
            && let Some(req) = self.queue.iter().find(|r| r.id == id)
        {
            return Some(req);
        }
        self.queue.first()
    }
}

impl Default for ProxyState {
    fn default() -> Self {
        let default_addr = "127.0.0.1:8080".to_owned();
        let proxy_cmd_display = format!(
            "export http_proxy=http://{default_addr} https_proxy=http://{default_addr} HTTP_PROXY=http://{default_addr} HTTPS_PROXY=http://{default_addr}"
        );
        Self {
            running: false,
            bound_addr: None,
            listen_addr_input: default_addr.clone(),
            intercept_enabled: false,
            auto_content_length: true,
            strict_upstream_tls: false,
            rules: ProxyRuntimeRules::default(),
            queue: Vec::new(),
            selected_id: None,
            queue_split_size: 230.0,
            request_view: ProxyRequestViewMode::Raw,
            response_view: PayloadViewMode::Raw,
            assoc_req_view: PayloadViewMode::Raw,
            resp_split_ratio: 0.5,
            editor_req_id: None,
            editor_target_display: String::new(),
            editor_target_scheme: String::new(),
            editor_target_host: String::new(),
            editor_target_port: String::new(),
            editor_target_dirty: false,
            editor_head: String::new(),
            editor_body: RequestBody::Utf8(String::new()),
            editor_unified: String::new(),
            editor_body_preview: String::new(),
            editor_body_notice: None,
            editor_split_size: 200.0,
            editor_dirty: false,
            editor_canvas: FileTabState::new(PathBuf::from("proxy-msg.http"), String::new(), None, false),
            pretty_canvas: FileTabState::new(PathBuf::from("proxy-pretty.http"), String::new(), None, false),
            pretty_text: String::new(),
            pretty_notice: None,
            pretty_dirty: true,
            hex_text: String::new(),
            hex_dirty: true,
            assoc_req_raw: String::new(),
            assoc_req_display: String::new(),
            assoc_req_canvas: FileTabState::new(PathBuf::from("proxy-assoc-req.http"), String::new(), None, false),
            resp_rendered: None,
            resp_rendered_dirty: true,
            new_include_host: String::new(),
            new_exclude_host: String::new(),
            new_exclude_ext: String::new(),
            new_tls_passthrough: String::new(),
            new_host_override_host: String::new(),
            new_host_override_ip: "127.0.0.1".to_owned(),
            new_upstream_dest: "*".to_owned(),
            new_upstream_kind: UpstreamProxyKind::Http,
            new_upstream_host: "127.0.0.1".to_owned(),
            new_upstream_port: "7890".to_owned(),
            new_upstream_user: String::new(),
            new_upstream_pass: String::new(),
            new_downstream_name: String::new(),
            new_downstream_kind: DownstreamProxyKind::Http,
            new_downstream_host: "127.0.0.1".to_owned(),
            new_downstream_port: "7777".to_owned(),
            new_downstream_user: String::new(),
            new_downstream_pass: String::new(),
            new_downstream_note: String::new(),
            new_mr_scope: MatchReplaceScope::RequestHeader,
            new_mr_match: String::new(),
            new_mr_replace: String::new(),
            new_mr_case_sensitive: false,
            new_mr_comment: String::new(),
            proxy_cmd_display,
            proxy_cmd_addr: default_addr,
            stream_proxy_template: String::new(),
            rendered_stream_proxy_cache: String::new(),
            rendered_stream_proxy_key: (String::new(), String::new(), String::new()),
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct HistoryRowIndexCache {
    len: usize,
    first_id: Option<i64>,
    last_id: Option<i64>,
    map: HashMap<i64, usize>,
}

/// State for the History view.
#[derive(Debug, Clone)]
pub struct HistoryState {
    pub filter: HistoryFilter,
    pub method_filter: String,
    pub status_filter: String,
    pub rows: Vec<HistorySummary>,
    row_index_cache: RefCell<HistoryRowIndexCache>,
    pub total_count: usize,
    pub selected_id: Option<i64>,
    pub selected_ids: BTreeSet<i64>,
    pub selected_detail: Option<HistoryDetail>,
    pub selected_url_display: String,
    pub req_view: PayloadViewMode,
    pub resp_view: PayloadViewMode,
    pub req_inspector_text: String,
    pub req_inspector_notice: Option<String>,
    pub resp_inspector_text: String,
    pub resp_inspector_notice: Option<String>,
    pub req_canvas: FileTabState,
    pub resp_canvas: FileTabState,
    pub resp_rendered: Option<crate::views::response_render::RenderedResponse>,
    cached_render_id: Option<i64>,
    pub inspector_split_ratio: f32,
    req_preview_cache: HashMap<(i64, PayloadViewMode), (String, Option<String>)>,
    resp_preview_cache: HashMap<(i64, PayloadViewMode), (String, Option<String>)>,
    cached_req_key: Option<(i64, PayloadViewMode)>,
    cached_resp_key: Option<(i64, PayloadViewMode)>,
    pub preview_format_count: u64,
    pub search_due_at: Option<Duration>,
    /// Debounced async save `(row_id, note, due_at)` for inline History note edits.
    pub pending_note_save: Option<(i64, String, Duration)>,
    /// User-dragged column widths for the History table (negative = declared default).
    pub table_column_widths: Vec<f32>,
    pub pending_send_repeater_id: Option<i64>,
    pub pending_send_browser_console_id: Option<i64>,
    pub pending_forward_downstream: Option<(i64, Option<String>)>,
    pub pending_copy_curl_id: Option<i64>,
    pub pending_curl_clipboard: Option<String>,
    pub pending_ai_history_action: Option<(i64, crate::views::file_editor::AiContextAction)>,
    pub split_size: f32,
    pub last_error: Option<String>,
}

impl HistoryState {
    /// Returns the O(1) index of row `id` inside `self.rows`, lazily refreshing the cached
    /// lookup map whenever `self.rows` changes.
    pub fn row_index_for_id(&self, id: i64) -> Option<usize> {
        let len = self.rows.len();
        let first = self.rows.first().map(|r| r.id);
        let last = self.rows.last().map(|r| r.id);
        let mut cache = self.row_index_cache.borrow_mut();
        if cache.len != len || cache.first_id != first || cache.last_id != last {
            cache.map.clear();
            cache.map.reserve(len);
            for (idx, row) in self.rows.iter().enumerate() {
                cache.map.insert(row.id, idx);
            }
            cache.len = len;
            cache.first_id = first;
            cache.last_id = last;
        }
        cache.map.get(&id).copied()
    }

    /// Clears all memoized inspector previews (called on workspace switch or History clear).
    pub fn clear_preview_cache(&mut self) {
        self.req_preview_cache.clear();
        self.resp_preview_cache.clear();
        self.cached_req_key = None;
        self.cached_resp_key = None;
        self.resp_rendered = None;
        self.cached_render_id = None;
        let mut cache = self.row_index_cache.borrow_mut();
        cache.len = usize::MAX;
        cache.map.clear();
    }

    /// Invalidates cached previews for a single deleted row.
    pub fn evict_preview_cache(&mut self, id: i64) {
        self.req_preview_cache.retain(|(row_id, _), _| *row_id != id);
        self.resp_preview_cache.retain(|(row_id, _), _| *row_id != id);
        if self.cached_req_key.is_some_and(|(row_id, _)| row_id == id) {
            self.cached_req_key = None;
        }
        if self.cached_resp_key.is_some_and(|(row_id, _)| row_id == id) {
            self.cached_resp_key = None;
        }
        if self.cached_render_id == Some(id) {
            self.resp_rendered = None;
            self.cached_render_id = None;
        }
        self.row_index_cache.borrow_mut().len = usize::MAX;
    }
}

impl Default for HistoryState {
    fn default() -> Self {
        Self {
            filter: HistoryFilter::default(),
            method_filter: "ALL".to_owned(),
            status_filter: "ALL".to_owned(),
            rows: Vec::new(),
            row_index_cache: RefCell::new(HistoryRowIndexCache::default()),
            total_count: 0,
            selected_id: None,
            selected_ids: BTreeSet::new(),
            selected_detail: None,
            selected_url_display: String::new(),
            req_view: PayloadViewMode::Pretty,
            resp_view: PayloadViewMode::Pretty,
            req_inspector_text: String::new(),
            req_inspector_notice: None,
            resp_inspector_text: String::new(),
            resp_inspector_notice: None,
            req_canvas: FileTabState::new(PathBuf::from("history-req.http"), String::new(), None, false),
            resp_canvas: FileTabState::new(PathBuf::from("history-resp.http"), String::new(), None, false),
            resp_rendered: None,
            cached_render_id: None,
            inspector_split_ratio: 0.5,
            req_preview_cache: HashMap::new(),
            resp_preview_cache: HashMap::new(),
            cached_req_key: None,
            cached_resp_key: None,
            preview_format_count: 0,
            search_due_at: None,
            pending_note_save: None,
            table_column_widths: Vec::new(),
            pending_send_repeater_id: None,
            pending_send_browser_console_id: None,
            pending_forward_downstream: None,
            pending_copy_curl_id: None,
            pending_curl_clipboard: None,
            pending_ai_history_action: None,
            split_size: 260.0,
            last_error: None,
        }
    }
}

/// Builds the Winc-inspired light or dark theme for FloatSuite.
pub fn build_theme(mode: ThemeMode) -> Theme {
    match mode {
        ThemeMode::Light => {
            let mut t = Theme::light()
                .with_base_color(BaseColor::Slate)
                .with_accent(Color::hex(0x3b63f6))
                .with_font_size(13.0)
                .with_radius(6.0);
            t.background = Color::hex(0xffffff);
            t.foreground = Color::hex(0x1f2329);
            t.surface = Color::hex(0xf5f6f9);
            t.muted = Color::hex(0xeff1f5);
            t.muted_foreground = Color::hex(0x646d7a);
            t.border = Color::hex(0xeceff4);
            t.border_strong = Color::hex(0xdce1ea);
            t.secondary = Color::hex(0xeff1f5);
            t.font_size = 13.0;
            t.font_size_sm = 12.0;
            t.font_size_heading = 14.5;
            t.font_size_title = 18.0;
            t.control_height = 28.0;
            t.control_height_sm = 26.0;
            t.control_height_lg = 34.0;
            t.row_height = 26.0;
            t.spacing = 6.0;
            t.radius_sm = 4.0;
            t.radius = 6.0;
            t.radius_lg = 10.0;
            t
        }
        ThemeMode::Dark => {
            let mut t = Theme::dark()
                .with_base_color(BaseColor::Slate)
                .with_accent(Color::hex(0x4c74ff))
                .with_font_size(13.0)
                .with_radius(6.0);
            t.background = Color::hex(0x181c23);
            t.surface = Color::hex(0x1e232d);
            t.muted = Color::hex(0x252c38);
            t.border = Color::hex(0x2c3342);
            t.border_strong = Color::hex(0x384152);
            t.secondary = Color::hex(0x252c38);
            t.font_size = 13.0;
            t.font_size_sm = 12.0;
            t.font_size_heading = 14.5;
            t.font_size_title = 18.0;
            t.control_height = 28.0;
            t.control_height_sm = 26.0;
            t.control_height_lg = 34.0;
            t.row_height = 26.0;
            t.spacing = 6.0;
            t.radius_sm = 4.0;
            t.radius = 6.0;
            t.radius_lg = 10.0;
            t
        }
    }
}

/// Pending History plugin action waiting for `HistoryDetail` to finish loading.
#[derive(Debug, Clone)]
pub struct PendingHistoryPluginAction {
    pub history_id: i64,
    pub target: ActionTarget,
    pub selection: Option<String>,
    pub plugin_id: String,
    pub plugin_name: String,
    pub action_id: String,
    pub action_title: String,
}

/// Role of one AI sidebar chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiRole {
    User,
    Assistant,
    Compact,
}

/// Optional HTTP flow or Repeater snapshot attached to the next AI prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiAttachedContext {
    /// Short chip label shown in the composer and user bubble (e.g. `GET example.com/api · 200`).
    pub label: String,
    /// Structured text payload prepended to the prompt sent to the model.
    pub payload: String,
}

/// Maximum number of images attached to a single AI message.
pub const MAX_AI_MESSAGE_IMAGES: usize = 4;
/// Maximum byte size of a single attached AI image (4 MiB).
pub const MAX_AI_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Approximate token estimate per attached image for the context progress ring.
const ESTIMATED_TOKENS_PER_IMAGE: u64 = 1_000;

/// One pasted or chosen image attached to the AI composer or a sent user message.
#[derive(Clone)]
pub struct AiImageAttachment {
    pub id: u64,
    pub label: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: usize,
    pub data_url: String,
    /// Decoded preview thumbnail bitmap (populated for PNG/clipboard images; reused across frames).
    pub bitmap: Option<cpui::Bitmap>,
}

impl std::fmt::Debug for AiImageAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiImageAttachment")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("mime", &self.mime)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("size_bytes", &self.size_bytes)
            .field("has_bitmap", &self.bitmap.is_some())
            .finish()
    }
}

impl PartialEq for AiImageAttachment {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.label == other.label
            && self.mime == other.mime
            && self.width == other.width
            && self.height == other.height
            && self.size_bytes == other.size_bytes
            && self.data_url == other.data_url
    }
}

/// One follow-up message queued while the AI assistant is still streaming a reply.
#[derive(Debug, Clone, PartialEq)]
pub struct AiQueuedPrompt {
    pub id: u64,
    pub prompt: String,
    pub attached_context: Option<AiAttachedContext>,
    pub attached_mentions: Vec<String>,
    pub images: Vec<AiImageAttachment>,
}

/// One workspace tool call executed inside an AI assistant turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiToolCallStep {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub output_preview: String,
    pub output_detail: String,
    pub ok: bool,
    pub done: bool,
}

/// One message in the AI sidebar conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct AiChatMessage {
    pub id: u64,
    pub role: AiRole,
    pub content: String,
    pub reasoning: String,
    pub thinking_secs: Option<f32>,
    pub reasoning_expanded: bool,
    pub context_label: Option<String>,
    /// Full text sent to the model (may include attached HTTP context prefix).
    pub wire_content: String,
    /// Images attached to this user message (rendered as thumbnails and sent via `image_url`).
    pub images: Vec<AiImageAttachment>,
    /// Workspace tool calls executed while producing this assistant reply.
    pub tool_calls: Vec<AiToolCallStep>,
    /// Whether this assistant reply was manually stopped or interrupted by a steer message.
    pub interrupted: bool,
    /// Number of earlier user/assistant messages summarized when `role == AiRole::Compact`.
    pub compacted_count: usize,
    /// Whether an `AiRole::Compact` summary card is expanded in the conversation UI.
    pub compact_expanded: bool,
    /// Optional creation timestamp (UNIX ms) for an `AiRole::Compact` checkpoint.
    pub created_at: Option<i64>,
}

/// Pending user turn stashed while automatic pre-send context compaction runs.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingAiTurnAfterCompact {
    pub prompt: String,
    pub attached_context: Option<AiAttachedContext>,
    pub attached_mentions: Vec<String>,
    pub images: Vec<AiImageAttachment>,
}

/// A ready-to-save single-file plugin extracted from an AI assistant reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPluginDraft {
    pub file_name: String,
    pub source: String,
}

/// Live status of the Settings page's explicit `测试连接并拉取模型` action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AiConnectionTestStatus {
    #[default]
    Idle,
    Testing,
    Ok {
        model_count: usize,
        latency_ms: u64,
    },
    Err(String),
}

/// Uncommitted connection draft for the AI Settings section (prevents sending an existing
/// API key to a newly-clicked provider preset before the user explicitly tests or saves).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AiSettingsDraft {
    pub synced_workspace: Option<PathBuf>,
    pub target_ai_path: Option<PathBuf>,
    pub base_url: String,
    pub api_key: String,
    pub models_dev_url: String,
    pub max_tokens_text: String,
    pub show_api_key: bool,
    pub advanced_open: bool,
    pub dirty_connection: bool,
    pub host_changed_since_save: bool,
    pub test_request_id: u64,
    pub test_status: AiConnectionTestStatus,
    pub save_notice: Option<String>,
}

/// Cached per-message / draft token estimates for O(1) `ai_context_usage()`.
#[derive(Debug, Clone, Default)]
struct AiTokenCache {
    /// `msg_id -> (text_ptr, text_len, est_tokens)`
    msg_tokens: HashMap<u64, (usize, usize, u64)>,
    attached_key: (usize, usize),
    attached_tokens: u64,
    draft_key: (usize, usize),
    draft_tokens: u64,
}

/// Interval between incremental disk checkpoints while an AI agent is actively streaming text.
const AI_LIVE_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(2_500);
/// Maximum number of already-finished idle sessions retained in `background_sessions` so
/// switching back shortly after completion preserves banners without unbounded memory growth.
const MAX_IDLE_BACKGROUND_AI_SESSIONS: usize = 8;

/// Snapshot of a background AI conversation session that was parked when the user switched to
/// another `.chat` file or opened a fresh chat, allowing its in-flight agent loop (and pending
/// disk saves) to keep running uninterrupted without losing tool calls or streaming replies.
#[derive(Debug, Clone)]
pub struct ParkedAiSession {
    pub session_gen: u64,
    pub request_id: u64,
    pub compact_request_id: u64,
    pub active_session_id: Option<i64>,
    pub active_chat_path: Option<PathBuf>,
    pub messages: Vec<AiChatMessage>,
    pub sending: bool,
    pub compacting: bool,
    pub thinking_started_at: Option<std::time::Instant>,
    pub last_usage_tokens: Option<u64>,
    pub last_usage_msg_count: usize,
    pub queued_prompts: Vec<AiQueuedPrompt>,
    pub last_error: Option<String>,
    pub plugin_draft: Option<AiPluginDraft>,
    pub global_write_approved_for_session: bool,
    pub external_read_approved_for_session: bool,
    pub compact_earlier_expanded: bool,
    pub compact_notice: Option<String>,
    pub hit_tool_round_limit: bool,
    pub last_rounds_used: usize,
    pub truncated_by_length: bool,
    pub pending_after_compact: Option<PendingAiTurnAfterCompact>,
    pub save_in_flight: bool,
    pub save_pending: bool,
    pub last_checkpoint_at: Option<std::time::Instant>,
}

impl ParkedAiSession {
    pub fn is_busy(&self) -> bool {
        self.sending || self.compacting
    }

    pub fn has_pending_io(&self) -> bool {
        self.save_in_flight || self.save_pending
    }
}

/// State for the AI assistant (persisted per workspace as JSONL files in `.floatsuite/chat/*.chat`).
#[derive(Debug, Clone, Default)]
pub struct AiState {
    pub input: String,
    pub messages: Vec<AiChatMessage>,
    pub sessions: Vec<AiSessionSummary>,
    pub chat_files: Vec<ChatFileSummary>,
    pub session_paths: HashMap<i64, PathBuf>,
    pub active_session_id: Option<i64>,
    pub active_chat_path: Option<PathBuf>,
    /// Background AI sessions parked when switching away while an agent turn is in flight.
    pub background_sessions: Vec<ParkedAiSession>,
    /// Timestamp of the last incremental `.chat` checkpoint written while streaming.
    pub last_checkpoint_at: Option<std::time::Instant>,
    /// `.chat` files observed with `corrupt_lines > 0` on load; guarded against silent overwrite.
    pub corrupt_chat_paths: HashSet<PathBuf>,
    pub cached_system_tokens: u64,
    /// Monotonic session generation bumped on `new_ai_session`, `select_ai_session`, and
    /// `open_workspace` so stale async `AiSessionSaved` events never hijack a newer session.
    pub session_gen: u64,
    pub save_in_flight: bool,
    pub save_pending: bool,
    pub next_msg_id: u64,
    pub sending: bool,
    pub thinking_started_at: Option<std::time::Instant>,
    pub attached_context: Option<AiAttachedContext>,
    pub attached_mentions: Vec<String>,
    pub pending_images: Vec<AiImageAttachment>,
    pub queued_prompts: Vec<AiQueuedPrompt>,
    pub next_attachment_id: u64,
    pub focus_input_requested: bool,
    pub scroll_to_bottom_requested: bool,
    pub input_focused: bool,
    pub model_filter: String,
    pub last_error: Option<String>,
    pub plugin_draft: Option<AiPluginDraft>,
    pub request_id: u64,
    /// Model ids returned by `GET {base_url}/models`.
    pub models: Vec<String>,
    pub models_loading: bool,
    pub models_error: Option<String>,
    pub models_request_id: u64,
    /// Cache key (`base_url|api_key`) for the last `/models` fetch.
    pub models_key: Option<String>,
    /// models.dev metadata for the currently selected model.
    pub model_info: Option<AiModelInfo>,
    pub model_info_loading: bool,
    pub model_info_error: Option<String>,
    pub model_info_not_found: bool,
    pub model_info_request_id: u64,
    /// Cache key (`base_url|model|models_dev_url`) for the last models.dev lookup.
    pub model_info_key: Option<String>,
    /// Last `max_tokens` value auto-filled from models.dev (so switching models re-fills it
    /// without clobbering a manually customized value).
    pub auto_max_tokens: Option<u64>,
    /// Last token count reported by the API (`usage.total_tokens`) and the message count it covered.
    pub last_usage_tokens: Option<u64>,
    pub last_usage_msg_count: usize,
    /// Uncommitted AI Settings form draft state.
    pub settings_draft: AiSettingsDraft,
    /// Pending confirmation dialog when AI tries to mutate `~/.floatsuite/plugins/`.
    pub pending_write_approval: Option<PendingAiWriteApproval>,
    /// One-shot trigger telling `views/mod.rs` to open the global-write confirmation modal.
    pub write_approval_dialog_open_pending: bool,
    /// Whether the user approved global plugin writes for the rest of the current chat session.
    pub global_write_approved_for_session: bool,
    /// Whether the user approved external read-only path access for the rest of the current session.
    pub external_read_approved_for_session: bool,
    /// Whether an async context compaction call (`/compact`, button, or auto-compact) is running.
    pub compacting: bool,
    /// Correlation ID for the active async context compaction request.
    pub compact_request_id: u64,
    /// Whether messages strictly before the latest compact checkpoint are expanded in the UI.
    pub compact_earlier_expanded: bool,
    /// Subtle status pill shown after context compaction (e.g. freed tokens summary).
    pub compact_notice: Option<String>,
    /// True when the latest assistant turn stopped because it exhausted `max_tool_rounds`.
    pub hit_tool_round_limit: bool,
    /// Number of tool rounds executed in the latest turn that hit the limit.
    pub last_rounds_used: usize,
    /// True when the latest assistant turn ended with `finish_reason == "length"`.
    pub truncated_by_length: bool,
    /// Pending user turn waiting for auto-compaction to finish before dispatching.
    pub pending_after_compact: Option<PendingAiTurnAfterCompact>,
    /// Live status of configured MCP servers (`~/.floatsuite/agents/mcp.json` + trusted project).
    pub mcp_servers: Vec<crate::mcp_client::McpServerStatus>,
    /// Discovered Agent Skills (`~/.floatsuite/agents/skills/` + trusted project skills).
    pub loaded_skills: Vec<floatsuite_core::agent_resources::AgentSkill>,
    /// Active AI tool permission mode (`仅可查看` / `工作区内修改` [default] / `完全权限`).
    pub permission_mode: crate::ai_tools::AiPermissionMode,
    /// Shared atomic mirror of `permission_mode` read live by in-flight AI tool executions.
    pub live_permission_mode: Arc<std::sync::atomic::AtomicU8>,
    token_cache: RefCell<AiTokenCache>,
}

/// Pending interactive confirmation modal when AI attempts to write to `~/.floatsuite/plugins/`.
#[derive(Debug, Clone)]
pub struct PendingAiWriteApproval {
    pub request_id: u64,
    pub request: crate::ai_tools::AiWriteApprovalRequest,
    pub reply_tx: crossbeam_channel::Sender<crate::ai_tools::AiWriteApprovalDecision>,
}

/// Breakdown of current AI conversation context token consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiContextUsage {
    pub system_tokens: u64,
    pub history_tokens: u64,
    /// Tool schema definitions + mid-turn tool call/result & wire overhead so the popover
    /// breakdown reconciles accurately with API-reported `prompt_tokens`.
    pub tools_overhead_tokens: u64,
    pub attached_tokens: u64,
    pub draft_tokens: u64,
    pub total_tokens: u64,
    pub limit_tokens: Option<u64>,
    pub from_api: bool,
}

/// Fast, dependency-free token estimator tuned for mixed Chinese / ASCII code prompts.
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii = 0u64;
    let mut non_ascii = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    let est = ascii.div_ceil(4) + (non_ascii * 2).div_ceil(3);
    est.max(1)
}

fn format_compact_tokens_short(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{}K", tokens / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Embedded `smif`-maintained changelog bundled into the app binary for the read-only
/// Release Notes ("更新日志") Markdown tab.
pub const EMBEDDED_APP_CHANGELOG_MD: &str = include_str!("../CHANGELOG.md");

/// Built-in default AI assistant rules (seeded to `~/.floatsuite/agents/AGENTS.md` on first launch;
/// runtime prompts dynamically read `~/.floatsuite/agents/AGENTS.md` so user customizations take effect).
pub const AI_SYSTEM_PROMPT: &str = floatsuite_core::workspace::DEFAULT_AGENTS_MD;

/// State for the embedded QuickJS plugin system and Plugins management tab.
#[derive(Debug, Clone, Default)]
pub struct PluginsState {
    pub list: Vec<PluginInfo>,
    /// Read-only catalog of `.plugin/` bundles inside `~/.floatsuite/plugins/` (never auto-executed).
    pub global_catalog: Vec<GlobalPluginCatalogItem>,
    pub selected_id: Option<String>,
    pub logs: Vec<PluginLogEntry>,
    pub pending_history_action: Option<PendingHistoryPluginAction>,
    pub pending_clipboard_text: Option<String>,
    pub last_reload_summary: Option<String>,
    pub last_reload_id: u64,
    pub was_window_focused: bool,
}

/// Maximum number of retained notices in the bottom-right Notice Center history.
pub const MAX_NOTICES: usize = 80;
/// Maximum number of simultaneous floating notice popups stacked at bottom-right.
pub const MAX_VISIBLE_NOTICE_POPUPS: usize = 3;
/// Default auto-hide timeout for non-sticky floating notice popups.
pub const DEFAULT_NOTICE_DURATION_MS: u64 = 5_000;

/// Compact trailing badge shown on a sidebar tree row (built-in counters or `floatsuite.badge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarBadge {
    pub text: String,
    pub tone: NoticeTone,
}

/// Visual severity tone of a notice card / badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoticeTone {
    #[default]
    Info,
    Success,
    Warning,
    Danger,
    Neutral,
}

impl From<PluginUiTone> for NoticeTone {
    fn from(tone: PluginUiTone) -> Self {
        match tone {
            PluginUiTone::Success => Self::Success,
            PluginUiTone::Warning => Self::Warning,
            PluginUiTone::Danger => Self::Danger,
            PluginUiTone::Accent | PluginUiTone::Info => Self::Info,
            PluginUiTone::Default | PluginUiTone::Neutral => Self::Neutral,
        }
    }
}

struct AiNoticeRoute {
    session_gen: u64,
    tab_id: Option<u64>,
    chat_path: Option<PathBuf>,
    title: String,
    is_visible: bool,
}

/// Action target executed when the user clicks a notice card or a button inside a notice.
#[derive(Debug, Clone, PartialEq)]
pub enum NoticeActionTarget {
    /// Dispatches `onEvent("notice:<action_id>", { noticeId, key, actionId, payload }, ctx)`.
    PluginEvent {
        plugin_id: String,
        action_id: String,
        payload: serde_json::Value,
        open_page: bool,
    },
    /// Opens a plugin's `.plugin/` UI page (or Plugins manager when it has no render page) and
    /// optionally dispatches `onEvent(event_id, payload, ctx)`.
    OpenPluginPage {
        plugin_id: String,
        event_id: Option<String>,
        payload: serde_json::Value,
    },
    /// Opens `history.flow`, optionally filtering rows and/or selecting a specific flow `id`.
    OpenHistory {
        flow_id: Option<i64>,
        search: Option<String>,
        method: Option<String>,
        status_class: Option<String>,
    },
    /// Opens the Plugins manager tab (optionally focusing `plugin_id`).
    OpenPlugins {
        plugin_id: Option<String>,
    },
    OpenProxy,
    /// Opens `.floatsuite/site` (or a safe workspace-relative path inside it).
    OpenSite {
        rel_path: Option<String>,
    },
    /// Opens a safe workspace-relative file inside a workbench tab.
    OpenFile {
        rel_path: String,
    },
    /// Opens a SQLite database under `.floatsuite/data/` (optionally focusing `table`).
    OpenDatabase {
        rel_path: Option<String>,
        table: Option<String>,
    },
    /// Navigates directly to the originating AI Chat tab (or AI right sidebar when no tab owns it).
    OpenAiChat {
        tab_id: Option<u64>,
        chat_path: Option<PathBuf>,
        session_gen: u64,
    },
    OpenSettings(SettingsSection),
}

/// Interactive button displayed on a notice card.
#[derive(Debug, Clone)]
pub struct NoticeAction {
    pub id: String,
    pub label: String,
    pub variant: PluginUiButtonVariant,
    pub dismiss_popup: bool,
    pub remove_notice: bool,
    pub target: NoticeActionTarget,
}

/// Single notification stored in the Notice Center (optionally popped up at bottom-right).
#[derive(Debug, Clone)]
pub struct NoticeItem {
    pub id: u64,
    pub dedup_key: Option<String>,
    pub raw_key: Option<String>,
    pub source_plugin_id: Option<String>,
    pub source_label: String,
    pub title: String,
    pub message: String,
    pub tone: NoticeTone,
    pub badge: Option<String>,
    pub progress: Option<f64>,
    pub actions: Vec<NoticeAction>,
    pub on_click: Option<NoticeActionTarget>,
    pub unread: bool,
    pub sticky: bool,
    pub popup_visible: bool,
    pub popup_expires_at: Option<Instant>,
    pub duration_ms: u64,
    pub timestamp_label: String,
}

/// State of the bottom-right Notice Center (floating popups + bell badge + history popover).
#[derive(Debug, Clone, Default)]
pub struct NoticeCenterState {
    pub items: VecDeque<NoticeItem>,
    pub next_id: u64,
    pub panel_open: bool,
    pub do_not_disturb: bool,
}

impl NoticeCenterState {
    pub fn unread_count(&self) -> usize {
        self.items.iter().filter(|n| n.unread).count()
    }

    pub fn highest_unread_tone(&self) -> Option<NoticeTone> {
        let mut best: Option<NoticeTone> = None;
        for item in self.items.iter().filter(|n| n.unread) {
            best = Some(match (best, item.tone) {
                (Some(NoticeTone::Danger), _) | (_, NoticeTone::Danger) => NoticeTone::Danger,
                (Some(NoticeTone::Warning), _) | (_, NoticeTone::Warning) => NoticeTone::Warning,
                (Some(NoticeTone::Success), _) | (_, NoticeTone::Success) => NoticeTone::Success,
                (Some(NoticeTone::Info), _) | (_, NoticeTone::Info) => NoticeTone::Info,
                _ => NoticeTone::Neutral,
            });
        }
        best
    }
}

fn format_local_hms_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let day_secs = secs % 86_400;
    let h = day_secs / 3_600;
    let m = (day_secs % 3_600) / 60;
    let s = day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// In-memory metadata for a pinned sidebar entry (populated off `App::ui`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTreeItem {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Root `cpui::App` hosting the Winc-style FloatSuite workbench.
/// Live state for detected system GUI browsers + optional on-demand Moli headless engine.
#[derive(Default)]
pub struct BrowserState {
    pub detected: Vec<floatsuite_core::browser::DetectedBrowser>,
    pub scanning: bool,
    pub downloading_moli: bool,
    pub download_bytes: u64,
    pub download_total: Option<u64>,
    pub download_stage: String,
    pub download_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub custom_browser_input: String,
    pub moli_path_input: String,
    pub release_url_input: String,
    pub status_notice: Option<String>,
    pub last_error: Option<String>,
}

/// Live state for the interactive `.floatsuite/console.browser` CDP Browser Console tab.
pub struct BrowserConsoleState {
    pub connected: bool,
    pub connecting: bool,
    pub managed_moli: bool,
    pub engine_label: String,
    pub browser_product: String,
    pub cdp_http_url: String,
    pub cdp_url_input: String,
    pub targets: Vec<floatsuite_core::browser_cdp::CdpTarget>,
    pub selected_target_id: Option<String>,
    pub nav_url_input: String,
    pub js_input: String,
    pub js_draft_backup: String,
    pub js_history: Vec<String>,
    pub js_history_idx: Option<usize>,
    pub focus_js_input: bool,
    pub move_caret_to_end: bool,
    pub auto_scroll_bottom: bool,
    pub expanded_entries: std::collections::HashSet<u64>,
    pub pre_request_enabled: bool,
    pub pre_request_js: String,
    pub pre_request_expanded: bool,
    pub snippets: Vec<floatsuite_core::workspace::BrowserConsoleSnippet>,
    pub entries: Vec<crate::backend::BrowserConsoleEntry>,
    pub next_entry_id: u64,
    pub source_filter: Option<crate::backend::BrowserConsoleSource>,
    pub eval_busy: bool,
    pub nav_busy: bool,
    pub last_error: Option<String>,
    /// Live V8 property completions cached per `(target_id, receiver_expr)`.
    pub completion_cache:
        HashMap<(String, String), Vec<floatsuite_core::browser_cdp::CdpCompletionItem>>,
    /// Currently in-flight `(target_id, receiver_expr)` completion fetch (deduplicates bursts).
    pub completion_inflight: Option<(String, String)>,
    /// Highlighted row index in the DevTools autocomplete popup.
    pub completion_selected_idx: usize,
    /// `true` once the user explicitly pressed ↑/↓ inside the popup (so Enter accepts instead of running).
    pub completion_navigated: bool,
    /// Input text for which the user explicitly pressed Esc to hide the popup.
    pub completion_dismissed_for: Option<String>,
}

impl Default for BrowserConsoleState {
    fn default() -> Self {
        let cfg = floatsuite_core::workspace::BrowserConsoleWorkspaceFile::default();
        Self {
            connected: false,
            connecting: false,
            managed_moli: false,
            engine_label: String::new(),
            browser_product: String::new(),
            cdp_http_url: String::new(),
            cdp_url_input: "http://127.0.0.1:9222".to_owned(),
            targets: Vec::new(),
            selected_target_id: None,
            nav_url_input: String::new(),
            js_input: String::new(),
            js_draft_backup: String::new(),
            js_history: Vec::new(),
            js_history_idx: None,
            focus_js_input: false,
            move_caret_to_end: false,
            auto_scroll_bottom: false,
            expanded_entries: std::collections::HashSet::new(),
            pre_request_enabled: cfg.pre_request_enabled,
            pre_request_js: cfg.pre_request_js,
            pre_request_expanded: false,
            snippets: cfg.snippets,
            entries: Vec::new(),
            next_entry_id: 1,
            source_filter: None,
            eval_busy: false,
            nav_busy: false,
            last_error: None,
            completion_cache: HashMap::new(),
            completion_inflight: None,
            completion_selected_idx: 0,
            completion_navigated: false,
            completion_dismissed_for: None,
        }
    }
}

impl BrowserConsoleState {
    pub fn selected_target(&self) -> Option<&floatsuite_core::browser_cdp::CdpTarget> {
        let id = self.selected_target_id.as_deref();
        if let Some(id) = id
            && let Some(t) = self.targets.iter().find(|t| t.id == id)
        {
            return Some(t);
        }
        self.targets.first()
    }
}

pub struct FloatSuiteApp {
    pub workspace: Option<Workspace>,
    /// Whether the currently open workspace has been explicitly trusted by the user.
    /// Plugins are never loaded or executed while this is `false`.
    pub workspace_trusted: bool,
    /// When `true`, the workbench UI opens the centered Workspace Trust confirmation dialog on the
    /// next frame and clears this flag.
    pub trust_prompt_pending: bool,
    pub global_dir: GlobalConfigDir,
    pub global_tree: Vec<FileTreeNode>,
    pub floatsuite_tree: Vec<FileTreeNode>,
    pub file_tree: Vec<FileTreeNode>,
    pub http_files_cache: Vec<PathBuf>,
    pub tree_selected: Option<PathBuf>,
    pub tree_selection: BTreeSet<PathBuf>,
    pub tree_expanded: BTreeSet<PathBuf>,
    pub tree_pinned: Vec<PinnedTreeItem>,
    pub pinned_tree_expanded: BTreeSet<PathBuf>,
    pub file_clipboard: Option<FileClipboard>,
    pub sidebar_modal: Option<SidebarModal>,
    pub sidebar_modal_input: String,
    pub sidebar_modal_error: Option<String>,
    pub sidebar_inline_focus_pending: bool,
    pub pending_delete_paths: Vec<PathBuf>,
    global_config_fingerprint: u64,
    pub recent_workspaces: Vec<PathBuf>,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    pub sidebar_drag: Option<SidebarDrag>,
    pub sidebar_mode: SidebarMode,
    pub global_search: GlobalSearchState,
    pub quick_open: QuickOpenState,
    pub goto_line: GoToLineState,
    pub ai_panel_visible: bool,
    pub ai_panel_width: f32,
    pub ai_panel_drag: Option<SidebarDrag>,
    pub settings_section: SettingsSection,
    /// Cached `[meta]` + `[layout]` parsed from `~/.floatsuite/config/{ai,proxy,workbench,plugins}.toml`
    /// so `App::ui` renders WYSIWYG headings/descriptions with zero disk IO.
    pub config_meta: HashMap<SettingsSection, crate::views::toml_meta::TomlMeta>,
    /// Ordered list of `.toml` files discovered inside `~/.floatsuite/config/`
    /// (built-in `ai`/`proxy`/`workbench`/`plugins` first, then any custom user `.toml`s).
    pub config_nav_paths: Vec<PathBuf>,
    /// Currently selected config file path inside the unified Settings tab (`TabKind::Settings`).
    pub selected_config_path: Option<PathBuf>,
    /// Live in-memory TOML documents for `~/.floatsuite/config/*.toml` when not open in `self.files`.
    pub config_docs: HashMap<PathBuf, FileTabState>,
    pub tabs: Vec<TabEntry>,
    pub active_tab_id: Option<u64>,
    pub rename_tab_id: Option<u64>,
    pub rename_tab_input: String,
    /// Pending confirmation dialog before force-closing running Terminal / Fuzz / active tabs.
    pub pending_tab_close: Option<PendingTabCloseConfirm>,
    next_tab_id: u64,
    pub files: HashMap<u64, FileTabState>,
    pub plugin_tabs: HashMap<u64, PluginTabState>,
    pub repeaters: HashMap<u64, RepeaterTabState>,
    pub databases: HashMap<u64, DatabaseTabState>,
    pub sqlite_req_seq: u64,
    pub site_tabs: HashMap<u64, SiteNodeTabState>,
    pub site_req_seq: u64,
    pub terminals: HashMap<u64, TerminalTabState>,
    pub ai_chat_tabs: HashMap<u64, Option<PathBuf>>,
    /// Maps each open `TabKind::AiChat(tab_id)` to the `session_gen` of the session it belongs to,
    /// so unsaved tabs bind cleanly even after switching away and never reset their own running turn.
    pub ai_chat_tab_gens: HashMap<u64, u64>,
    pub bottom_terminal_open: bool,
    pub bottom_terminal_height: f32,
    pub bottom_terminal_maximized: bool,
    pub bottom_terminal_drag: Option<BottomTerminalDrag>,
    pub bottom_terminals: Vec<TerminalTabState>,
    pub active_bottom_terminal: usize,
    next_bottom_terminal_id: u64,
    pub proxy: ProxyState,
    pub history: HistoryState,
    pub plugins: PluginsState,
    pub plugin_pages: HashMap<String, PluginPageState>,
    pub plugin_badges: HashMap<String, SidebarBadge>,
    pub plugin_page_render_seq: u64,
    pub active_rendered_plugin_id: Option<String>,
    pub ai: AiState,
    pub browser: BrowserState,
    pub browser_console: BrowserConsoleState,
    ai_request_seq: u64,
    ai_session_gen_seq: u64,
    ai_sessions_load_seq: u64,
    workspace_gen: u64,
    failed_config_files: HashSet<PathBuf>,
    pending_replace_clean_tabs: Vec<(u64, PathBuf, u64)>,
    last_live_history_requery_at: Option<Instant>,
    pending_live_history_requery: bool,
    last_live_plugin_refresh_at: Option<Instant>,
    pending_live_plugin_refresh: bool,
    waker_installed: bool,
    pub active_history_req_id: u64,
    pub theme_mode: ThemeMode,
    pub keymap_preset: KeymapPreset,
    keymap_needs_sync: bool,
    pub terminal_focused: bool,
    pub status_message: Option<String>,
    /// Timestamp when `status_message` was last set (used for 4s auto-clear).
    pub status_message_set_at: Option<Instant>,
    last_observed_status_message: Option<String>,
    pub pending_toasts: VecDeque<(String, cpui::Tone)>,
    pub notices: NoticeCenterState,
    pub pending_ca_export_format: Option<CaExportFormat>,
    pub pending_save_scratch_tab_id: Option<u64>,
    pub pending_save_scratch_dialog: Option<(u64, String)>,
    pub pending_fuzz_wordlist_target: Option<(u64, usize)>,
    last_session_fingerprint: u64,
    session_dirty_since: Option<Instant>,
    scratch_seq: u64,
    pub ca_cert_display: String,
    pub backend: BackendBridge,
    pub clipboard: Clipboard,
    pub file_dialogs: FileDialogChannel,
    /// Read-only Markdown buffer rendered by the singleton `TabKind::ReleaseNotes` tab.
    pub release_notes_doc: FileTabState,
    pub preview_webview: crate::views::webview_host::NativePreviewWebViewHost,
    pub preview_webview_slot: Option<crate::views::webview_host::PreviewWebViewSlot>,
    pub preview_webview_obscured: bool,
    pub preview_allow_external: bool,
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
        let global_root = dirs::home_dir()
            .unwrap_or_else(|| config_dir.clone())
            .join(".floatsuite");
        let recent = RecentWorkspaces::load(&config_dir);
        let mut app = Self::with_config_dir(config_dir, global_root, Clipboard::new(), None);
        app.recent_workspaces = recent.paths;
        if let Some(last) = app.recent_workspaces.iter().find(|p| p.is_dir()).cloned() {
            let _ = app.open_workspace(last);
        } else {
            app.reload_plugins_with_workspace_config();
        }
        app.refresh_detected_browsers();
        app.maybe_open_release_notes_on_startup();
        app
    }

    /// Creates an isolated app instance for `cpui-test::Harness` without touching `~/.config/floatsuite`
    /// or `~/.floatsuite`.
    ///
    /// Pre-trusts `workspace_dir` so existing UI/plugin harness tests run directly; use
    /// [`Self::new_headless_untrusted_for_test`] to test untrusted workspace flows.
    pub fn new_headless_for_test(workspace_dir: Option<PathBuf>) -> Self {
        Self::new_headless_for_test_inner(workspace_dir, true)
    }

    /// Creates an isolated app instance opening `workspace_dir` in the default **untrusted** state
    /// (triggering the Workspace Trust modal and blocking all plugin execution until trusted).
    pub fn new_headless_untrusted_for_test(workspace_dir: PathBuf) -> Self {
        Self::new_headless_for_test_inner(Some(workspace_dir), false)
    }

    fn new_headless_for_test_inner(workspace_dir: Option<PathBuf>, pre_trust: bool) -> Self {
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
        let temp_global_root = temp_config.join("global_floatsuite");

        if pre_trust && let Some(dir) = workspace_dir.as_ref() {
            let _ = TrustedWorkspaces::trust_and_save(&temp_config, dir);
        }

        let mut app = Self::with_config_dir(
            temp_config.clone(),
            temp_global_root,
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
        global_root: PathBuf,
        clipboard: Clipboard,
        temp_config_dir: Option<PathBuf>,
    ) -> Self {
        let mut failed_config_files = HashSet::new();
        let mut startup_config_warning: Option<String> = None;
        let global_dir = match GlobalConfigDir::open(global_root.clone()) {
            Ok(dir) => dir,
            Err(open_err) => {
                // Parse the 4 config files independently so one broken TOML file does not
                // silently discard the other 3 or get overwritten with defaults on next edit.
                let mut dir = GlobalConfigDir {
                    root: global_root.clone(),
                    config: WorkspaceConfig::default(),
                };
                let mut broken_names = Vec::new();
                for path in [
                    dir.proxy_config_path(),
                    dir.plugins_config_path(),
                    dir.browser_config_path(),
                    dir.workbench_config_path(),
                    dir.ai_config_path(),
                ] {
                    if !path.is_file() {
                        continue;
                    }
                    let valid = fs::read_to_string(&path)
                        .ok()
                        .and_then(|raw| toml::from_str::<toml::Table>(&raw).ok())
                        .is_some();
                    if !valid {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            broken_names.push(name.to_owned());
                        }
                        failed_config_files.insert(path);
                    }
                }
                // If none of the 4 files had syntax errors (e.g. a schema type mismatch in one
                // file), protect all 4 existing files until reload succeeds.
                if failed_config_files.is_empty() {
                    for path in [
                        dir.proxy_config_path(),
                        dir.plugins_config_path(),
                        dir.browser_config_path(),
                        dir.workbench_config_path(),
                        dir.ai_config_path(),
                    ] {
                        if path.is_file() {
                            failed_config_files.insert(path);
                        }
                    }
                }
                // Best-effort load of valid scalar fields from healthy files so user settings
                // in the other config files still apply.
                Self::load_healthy_global_config_fallback(&mut dir, &failed_config_files);
                startup_config_warning = Some(if broken_names.is_empty() {
                    format!("全局配置加载失败（已阻止自动覆写损坏文件）: {open_err}")
                } else {
                    format!(
                        "配置文件解析失败（已阻止自动覆写）: {} — {open_err}",
                        broken_names.join(", ")
                    )
                });
                dir
            }
        };
        let mut backend = BackendBridge::new_with_global_dir(config_dir, global_root);
        if temp_config_dir.is_some() {
            backend
                .plugin_manager()
                .set_clipboard_provider(Arc::new(MemoryClipboardProvider::default()));
        } else {
            backend
                .plugin_manager()
                .set_clipboard_provider(Arc::new(SystemClipboardProvider::default()));
        }
        let global_tree = global_dir.scan_tree().unwrap_or_default();
        let global_config_fingerprint = global_dir.config_mtime_fingerprint();
        let initial_preset = KeymapPreset::from_key(&global_dir.config.keymap_preset);
        let initial_proxy = ProxyState {
            listen_addr_input: global_dir.config.listen_addr.clone(),
            intercept_enabled: global_dir.config.intercept_on_start,
            strict_upstream_tls: global_dir.config.strict_upstream_tls,
            rules: global_dir.config.proxy_rules.clone(),
            ..Default::default()
        };
        backend.set_intercept_enabled(initial_proxy.intercept_enabled);
        backend.update_proxy_rules(initial_proxy.rules.clone());
        backend.apply_plugin_runtime_config(global_dir.config.plugin_runtime.clone());
        backend.set_plugin_ai_config(Self::plugin_ai_config_from_workspace(
            &global_dir.config,
            &[],
        ));
        let mut initial_expanded = BTreeSet::new();
        initial_expanded.insert(global_dir.root.clone());
        let ca_cert_display = backend.ca_cert_path().display().to_string();
        let initial_global_catalog = backend.plugin_manager().list_global_catalog(None);
        let initial_browser = BrowserState {
            custom_browser_input: global_dir.config.browser.custom_browser_path.clone(),
            moli_path_input: global_dir.config.browser.moli_path.clone(),
            release_url_input: global_dir.config.browser.moli_release_base_url.clone(),
            ..Default::default()
        };
        let mut app = Self {
            workspace: None,
            workspace_trusted: false,
            trust_prompt_pending: false,
            global_dir,
            global_tree,
            floatsuite_tree: Vec::new(),
            file_tree: Vec::new(),
            http_files_cache: Vec::new(),
            tree_selected: None,
            tree_selection: BTreeSet::new(),
            tree_expanded: initial_expanded,
            tree_pinned: Vec::new(),
            pinned_tree_expanded: BTreeSet::new(),
            file_clipboard: None,
            sidebar_modal: None,
            sidebar_modal_input: String::new(),
            sidebar_modal_error: None,
            sidebar_inline_focus_pending: false,
            pending_delete_paths: Vec::new(),
            global_config_fingerprint,
            recent_workspaces: Vec::new(),
            sidebar_visible: true,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_drag: None,
            sidebar_mode: SidebarMode::Files,
            global_search: GlobalSearchState::default(),
            quick_open: QuickOpenState::default(),
            goto_line: GoToLineState::default(),
            ai_panel_visible: false,
            ai_panel_width: DEFAULT_AI_PANEL_WIDTH,
            ai_panel_drag: None,
            settings_section: SettingsSection::Ai,
            config_meta: HashMap::new(),
            config_nav_paths: Vec::new(),
            selected_config_path: None,
            config_docs: HashMap::new(),
            tabs: Vec::new(),
            active_tab_id: None,
            rename_tab_id: None,
            rename_tab_input: String::new(),
            pending_tab_close: None,
            next_tab_id: 1,
            files: HashMap::new(),
            plugin_tabs: HashMap::new(),
            repeaters: HashMap::new(),
            databases: HashMap::new(),
            sqlite_req_seq: 0,
            site_tabs: HashMap::new(),
            site_req_seq: 0,
            terminals: HashMap::new(),
            ai_chat_tabs: HashMap::new(),
            ai_chat_tab_gens: HashMap::new(),
            bottom_terminal_open: false,
            bottom_terminal_height: DEFAULT_BOTTOM_TERMINAL_HEIGHT,
            bottom_terminal_maximized: false,
            bottom_terminal_drag: None,
            bottom_terminals: Vec::new(),
            active_bottom_terminal: 0,
            next_bottom_terminal_id: 1,
            proxy: initial_proxy,
            history: HistoryState::default(),
            plugins: PluginsState {
                global_catalog: initial_global_catalog,
                ..Default::default()
            },
            plugin_pages: HashMap::new(),
            plugin_badges: HashMap::new(),
            plugin_page_render_seq: 0,
            active_rendered_plugin_id: None,
            ai: AiState::default(),
            browser: initial_browser,
            browser_console: BrowserConsoleState::default(),
            ai_request_seq: 0,
            ai_session_gen_seq: 0,
            ai_sessions_load_seq: 0,
            workspace_gen: 0,
            failed_config_files,
            pending_replace_clean_tabs: Vec::new(),
            last_live_history_requery_at: None,
            pending_live_history_requery: false,
            last_live_plugin_refresh_at: None,
            pending_live_plugin_refresh: false,
            waker_installed: false,
            active_history_req_id: 0,
            theme_mode: ThemeMode::Light,
            keymap_preset: initial_preset,
            keymap_needs_sync: true,
            terminal_focused: false,
            status_message: startup_config_warning.clone(),
            status_message_set_at: startup_config_warning.as_ref().map(|_| Instant::now()),
            last_observed_status_message: startup_config_warning,
            pending_toasts: VecDeque::new(),
            notices: NoticeCenterState::default(),
            pending_ca_export_format: None,
            pending_save_scratch_tab_id: None,
            pending_save_scratch_dialog: None,
            pending_fuzz_wordlist_target: None,
            last_session_fingerprint: 0,
            session_dirty_since: None,
            scratch_seq: 0,
            ca_cert_display,
            backend,
            clipboard,
            file_dialogs: FileDialogChannel::new(),
            release_notes_doc: FileTabState::new(
                PathBuf::from("floatsuite://release-notes.md"),
                floatsuite_core::release_notes::build_release_notes_markdown(
                    env!("CARGO_PKG_VERSION"),
                    EMBEDDED_APP_CHANGELOG_MD,
                ),
                None,
                false,
            ),
            preview_webview: crate::views::webview_host::NativePreviewWebViewHost::default(),
            preview_webview_slot: None,
            preview_webview_obscured: false,
            preview_allow_external: true,
            temp_config_dir,
        };
        app.refresh_config_meta();
        app.refresh_loaded_skills();
        app.refresh_mcp_servers();
        app
    }

    /// Best-effort fallback loader when one of the 4 global TOML files has a parse error on startup:
    /// reads valid scalar settings from the healthy files without touching or overwriting the broken file.
    fn load_healthy_global_config_fallback(
        dir: &mut GlobalConfigDir,
        failed: &HashSet<PathBuf>,
    ) {
        let proxy_path = dir.proxy_config_path();
        if !failed.contains(&proxy_path)
            && let Ok(raw) = fs::read_to_string(&proxy_path)
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
        {
            if let Some(addr) = tbl.get("listen_addr").and_then(toml::Value::as_str) {
                dir.config.listen_addr = addr.to_owned();
            }
            if let Some(b) = tbl.get("strict_upstream_tls").and_then(toml::Value::as_bool) {
                dir.config.strict_upstream_tls = b;
            }
            if let Some(b) = tbl.get("intercept_on_start").and_then(toml::Value::as_bool) {
                dir.config.intercept_on_start = b;
            }
        }
        let plugins_path = dir.plugins_config_path();
        if !failed.contains(&plugins_path)
            && let Ok(raw) = fs::read_to_string(&plugins_path)
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
            && let Some(arr) = tbl.get("disabled").and_then(toml::Value::as_array)
        {
            dir.config.disabled_plugins = arr
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        let browser_path = dir.browser_config_path();
        if !failed.contains(&browser_path)
            && let Ok(raw) = fs::read_to_string(&browser_path)
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
        {
            if let Some(v) = tbl.get("preferred_browser").and_then(toml::Value::as_str) {
                dir.config.browser.preferred_browser = v.to_owned();
            }
            if let Some(v) = tbl.get("custom_browser_path").and_then(toml::Value::as_str) {
                dir.config.browser.custom_browser_path = v.to_owned();
            }
            if let Some(v) = tbl.get("moli_path").and_then(toml::Value::as_str) {
                dir.config.browser.moli_path = v.to_owned();
            }
            if let Some(v) = tbl
                .get("moli_release_base_url")
                .and_then(toml::Value::as_str)
            {
                dir.config.browser.moli_release_base_url = v.to_owned();
            }
        }
        let wb_path = dir.workbench_config_path();
        if !failed.contains(&wb_path)
            && let Ok(raw) = fs::read_to_string(&wb_path)
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
            && let Some(preset) = tbl.get("keymap_preset").and_then(toml::Value::as_str)
        {
            dir.config.keymap_preset = preset.to_owned();
        }
        let ai_path = dir.ai_config_path();
        if !failed.contains(&ai_path)
            && let Ok(raw) = fs::read_to_string(&ai_path)
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
        {
            if let Some(v) = tbl.get("base_url").and_then(toml::Value::as_str) {
                dir.config.ai_base_url = v.to_owned();
            }
            if let Some(v) = tbl.get("api_key").and_then(toml::Value::as_str) {
                dir.config.ai_api_key = v.to_owned();
            }
            if let Some(v) = tbl.get("model").and_then(toml::Value::as_str) {
                dir.config.ai_model = v.to_owned();
            }
            if let Some(v) = tbl.get("models_dev_url").and_then(toml::Value::as_str) {
                dir.config.ai_models_dev_url = v.to_owned();
            }
            if let Some(v) = tbl.get("context_window").and_then(toml::Value::as_integer)
                && v >= 0
            {
                dir.config.ai_context_window = v as u64;
            }
            if let Some(v) = tbl.get("max_tokens").and_then(toml::Value::as_integer)
                && v >= 0
            {
                dir.config.ai_max_tokens = v as u64;
            }
            if let Some(v) = tbl.get("temperature").and_then(toml::Value::as_str) {
                dir.config.ai_temperature = v.to_owned();
            }
            if let Some(v) = tbl.get("reasoning_effort").and_then(toml::Value::as_str) {
                dir.config.ai_reasoning_effort = v.to_owned();
            }
            if let Some(v) = tbl.get("max_tool_rounds").and_then(toml::Value::as_integer)
                && v >= 0
            {
                dir.config.ai_max_tool_rounds = (v as usize).min(1000);
            }
            if let Some(v) = tbl
                .get("auto_compact_percent")
                .and_then(toml::Value::as_integer)
                && v >= 0
            {
                dir.config.ai_auto_compact_percent = (v as u64).min(95) as u8;
            }
            if let Some(models_val) = tbl.get("models")
                && let Ok(parsed_models) = models_val.clone().try_into::<Vec<AiModelProfile>>()
            {
                dir.config.ai_models = parsed_models;
            }
        }
    }

    /// Blocks programmatic config overwrites when the target TOML file failed to parse on startup
    /// or currently contains broken TOML syntax on disk.
    fn guard_programmatic_config_save(&self, path: &Path) -> Result<(), String> {
        let label = file_label(path);
        if self.failed_config_files.contains(path) {
            return Err(format!(
                "配置文件 {label} 存在解析错误，已阻止自动覆写，请先修复或手动重置"
            ));
        }
        if path.is_file()
            && let Ok(raw) = fs::read_to_string(path)
            && toml::from_str::<toml::Table>(&raw).is_err()
        {
            return Err(format!(
                "配置文件 {label} 存在 TOML 语法错误，已阻止自动覆写，请先修复或手动重置"
            ));
        }
        Ok(())
    }

    /// Sets the bottom status-bar message and records its timestamp for 4-second auto-clear.
    pub fn set_status_message(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.status_message = Some(s.clone());
        self.last_observed_status_message = Some(s);
        self.status_message_set_at = Some(Instant::now());
        self.backend.schedule_wake_after(STATUS_MESSAGE_AUTO_CLEAR);
    }

    /// Synchronizes `status_message_set_at` (including direct writes from view code) and clears
    /// stale transient status messages after 4 seconds.
    pub(crate) fn tick_status_message_timeout(&mut self) {
        if self.status_message != self.last_observed_status_message {
            self.last_observed_status_message = self.status_message.clone();
            if self.status_message.is_some() {
                self.status_message_set_at = Some(Instant::now());
                self.backend.schedule_wake_after(STATUS_MESSAGE_AUTO_CLEAR);
            } else {
                self.status_message_set_at = None;
            }
            return;
        }
        if self.status_message.is_some()
            && let Some(set_at) = self.status_message_set_at
            && set_at.elapsed() >= STATUS_MESSAGE_AUTO_CLEAR
        {
            self.status_message = None;
            self.last_observed_status_message = None;
            self.status_message_set_at = None;
        }
    }

    /// Returns the active runtime configuration loaded from `~/.floatsuite/config/*.toml`.
    pub fn effective_config(&self) -> WorkspaceConfig {
        self.global_dir.config.clone()
    }

    /// Returns whether `path` resides inside the global `~/.floatsuite` virtual mount.
    pub fn is_global_path(&self, path: &Path) -> bool {
        path.starts_with(self.global_dir.root())
    }

    /// Drains any pending backend events (also invoked automatically in `App::update`).
    pub fn poll_backend(&mut self) {
        self.process_backend_events();
    }

    /// Opens a workspace directory, initializes its SQLite `HistoryStore`, scans the file tree,
    /// and ensures the default `History` tab exists.
    pub fn open_workspace(&mut self, root: PathBuf) -> Result<(), String> {
        let ws = Workspace::open(root.clone()).map_err(|err| format!("打开工作区失败: {err}"))?;
        let stream_proxy_template = ws.read_stream_proxy_content();
        let tree = ws
            .scan_tree()
            .map_err(|err| format!("扫描文件树失败: {err}"))?;
        // Flush any in-flight active/background AI agent turns AND persist the previous
        // workspace's open tabs, layout, and Hot-Exit unsaved buffers before switching.
        self.flush_all_running_ai_sessions_sync();
        self.save_workspace_session_sync();
        let next_workspace_gen = self.workspace_gen.saturating_add(1);
        let _ = self
            .backend
            .open_workspace_store_with_gen(&ws, next_workspace_gen)?;
        let fs_tree = ws
            .scan_floatsuite_tree()
            .map_err(|err| format!("扫描 .floatsuite 目录失败: {err}"))?;
        let mut expanded = BTreeSet::new();
        expanded.insert(ws.floatsuite_dir());
        expanded.insert(ws.repeater_dir());
        for node in &tree {
            if node.is_dir
                && (node.name.eq_ignore_ascii_case("requests")
                    || node.name.eq_ignore_ascii_case("repeater"))
            {
                expanded.insert(node.path.clone());
            }
        }
        if let Ok(recent) = RecentWorkspaces::record_and_save(self.backend.config_dir(), root) {
            self.recent_workspaces = recent.paths;
        }

        let effective = self.global_dir.config.clone();
        self.proxy.running = false;
        self.proxy.bound_addr = None;
        self.proxy.listen_addr_input = effective.listen_addr.clone();
        self.proxy.intercept_enabled = effective.intercept_on_start;
        self.proxy.rules = effective.proxy_rules.clone();
        self.backend
            .set_intercept_enabled(self.proxy.intercept_enabled);
        self.backend.update_proxy_rules(self.proxy.rules.clone());
        self.backend
            .apply_plugin_runtime_config(effective.plugin_runtime.clone());
        self.sync_plugin_ai_config();
        self.sync_plugin_browser_config();
        self.proxy.strict_upstream_tls = effective.strict_upstream_tls;
        let loaded_preset = KeymapPreset::from_key(&effective.keymap_preset);
        if self.keymap_preset != loaded_preset {
            self.keymap_preset = loaded_preset;
            self.keymap_needs_sync = true;
        }
        self.proxy.queue.clear();
        self.proxy.clear_editor();
        self.proxy.last_error = None;
        self.proxy.stream_proxy_template = stream_proxy_template;
        self.workspace_gen = next_workspace_gen;
        self.ai_sessions_load_seq = 0;
        self.pending_replace_clean_tabs.clear();
        self.last_live_history_requery_at = None;
        self.pending_live_history_requery = false;
        self.last_live_plugin_refresh_at = None;
        self.pending_live_plugin_refresh = false;
        self.ai_request_seq = self.ai_request_seq.max(self.ai.request_id).saturating_add(1);
        self.ai_session_gen_seq = self.ai_session_gen_seq.saturating_add(1);
        self.ai = AiState {
            request_id: self.ai_request_seq,
            session_gen: self.ai_session_gen_seq,
            ..AiState::default()
        };
        self.backend.load_ai_sessions(true);
        self.plugin_pages.clear();
        self.active_rendered_plugin_id = None;
        self.plugin_badges.clear();
        // Purge plugin notices from the previous workspace so their actions cannot target
        // unloaded or wrong-workspace plugins.
        self.notices.items.retain(|n| n.source_plugin_id.is_none());

        self.history = HistoryState::default();
        self.active_history_req_id = 0;
        self.files.clear();
        self.plugin_tabs.clear();
        self.repeaters.clear();
        self.databases.clear();
        self.site_tabs.clear();
        self.terminals.clear();
        self.ai_chat_tabs.clear();
        self.ai_chat_tab_gens.clear();
        self.tabs.clear();
        self.active_tab_id = None;
        self.rename_tab_id = None;
        self.rename_tab_input.clear();
        self.bottom_terminals.clear();
        self.active_bottom_terminal = 0;
        self.bottom_terminal_open = false;
        self.bottom_terminal_maximized = false;
        self.bottom_terminal_drag = None;

        let is_trusted =
            TrustedWorkspaces::load(self.backend.config_dir()).is_trusted(&ws.root);
        self.workspace_trusted = is_trusted;
        self.trust_prompt_pending = !is_trusted;
        if !is_trusted {
            self.backend.plugin_manager().clear_all_plugin_states();
            self.plugins.list.clear();
            self.plugins.selected_id = None;
            self.plugins.logs.clear();
        }

        let loaded_pins: Vec<PinnedTreeItem> =
            SidebarPins::load_for_workspace(self.backend.config_dir(), &ws)
                .into_iter()
                .map(|path| {
                    let is_dir = path.is_dir();
                    PinnedTreeItem { path, is_dir }
                })
                .collect();

        self.workspace = Some(ws);
        if let Ok(g_tree) = self.global_dir.scan_tree() {
            self.global_tree = g_tree;
        }
        self.floatsuite_tree = fs_tree;
        self.file_tree = tree;
        self.rebuild_http_files_cache();
        self.tree_selected = None;
        self.tree_selection.clear();
        self.tree_expanded = expanded;
        self.tree_pinned = loaded_pins;
        self.pinned_tree_expanded.clear();
        self.file_clipboard = None;
        self.sidebar_modal = None;
        self.sidebar_modal_input.clear();
        self.cancel_global_search();
        self.global_search.clear_hits();
        self.quick_open = QuickOpenState::default();
        self.goto_line = GoToLineState::default();
        self.sidebar_modal_error = None;
        self.sidebar_inline_focus_pending = false;
        self.pending_delete_paths.clear();
        self.refresh_config_meta();

        let ws_root_for_session = self
            .workspace
            .as_ref()
            .map(|w| w.root.clone())
            .expect("workspace set above");
        let restored_session = self.restore_workspace_session(&ws_root_for_session);
        if !restored_session {
            self.open_history_tab();
        }
        self.refresh_history_query();
        self.backend.refresh_history_count();
        if let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) {
            self.backend.backfill_site_from_history_if_empty(site_dir);
        }
        self.reload_plugins_with_workspace_config();
        if self.ai_panel_visible {
            self.refresh_ai_models();
            self.lookup_ai_model_info();
        }
        self.last_session_fingerprint = self.compute_workspace_session_fingerprint();
        self.session_dirty_since = None;
        self.refresh_loaded_skills();
        self.refresh_mcp_servers();
        self.status_message = Some(if is_trusted {
            "工作区已打开".to_owned()
        } else {
            "工作区已打开（受限模式 · 插件未启用）".to_owned()
        });
        Ok(())
    }

    /// Computes a fast, allocation-free fingerprint of all persisted workspace session fields
    /// (tabs, active tab, layout, cursor/scroll, unsaved buffer revisions, and AI draft).
    fn compute_workspace_session_fingerprint(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let Some(ws) = self.workspace.as_ref() else {
            return 0;
        };
        let mut h = DefaultHasher::new();
        ws.root.hash(&mut h);
        self.sidebar_visible.hash(&mut h);
        self.sidebar_width.to_bits().hash(&mut h);
        (self.sidebar_mode as u8).hash(&mut h);
        self.ai_panel_visible.hash(&mut h);
        self.ai_panel_width.to_bits().hash(&mut h);
        self.bottom_terminal_open.hash(&mut h);
        self.bottom_terminal_height.to_bits().hash(&mut h);
        self.tree_expanded.len().hash(&mut h);
        for p in &self.tree_expanded {
            p.hash(&mut h);
        }
        self.ai.input.len().hash(&mut h);
        fast_content_sample_hash(self.ai.input.as_bytes()).hash(&mut h);
        self.active_tab_id.hash(&mut h);
        self.history.filter.search.hash(&mut h);
        self.history.filter.search_payload.hash(&mut h);
        self.history.method_filter.hash(&mut h);
        self.history.status_filter.hash(&mut h);
        self.history.filter.hide_static.hash(&mut h);
        self.history.split_size.to_bits().hash(&mut h);
        self.history.table_column_widths.len().hash(&mut h);
        for &w in &self.history.table_column_widths {
            w.to_bits().hash(&mut h);
        }
        (self.history.req_view as u8).hash(&mut h);
        (self.history.resp_view as u8).hash(&mut h);
        self.proxy.queue_split_size.to_bits().hash(&mut h);
        (self.proxy.response_view as u8).hash(&mut h);
        self.plugins.selected_id.hash(&mut h);
        self.tabs.len().hash(&mut h);
        for tab in &self.tabs {
            tab.id.hash(&mut h);
            tab.title.hash(&mut h);
            tab.pinned.hash(&mut h);
            tab.custom_title.hash(&mut h);
            tab.dirty.hash(&mut h);
            match tab.kind {
                TabKind::History => 1u8.hash(&mut h),
                TabKind::Proxy => 2u8.hash(&mut h),
                TabKind::BrowserConsole => 13u8.hash(&mut h),
                TabKind::Plugins => 3u8.hash(&mut h),
                TabKind::Settings => {
                    4u8.hash(&mut h);
                    (self.settings_section as u8).hash(&mut h);
                }
                TabKind::ReleaseNotes => 12u8.hash(&mut h),
                TabKind::File(fid) => {
                    5u8.hash(&mut h);
                    if let Some(f) = self.files.get(&fid) {
                        f.path.hash(&mut h);
                        f.is_scratch.hash(&mut h);
                        f.dirty.hash(&mut h);
                        f.content_rev.hash(&mut h);
                        f.content.len().hash(&mut h);
                        fast_content_sample_hash(f.content.as_bytes()).hash(&mut h);
                        f.cursor.hash(&mut h);
                        f.anchor.hash(&mut h);
                        f.scroll_x.to_bits().hash(&mut h);
                        f.scroll_y.to_bits().hash(&mut h);
                        (f.toml_mode as u8).hash(&mut h);
                        (f.md_mode as u8).hash(&mut h);
                        f.md_editing_block.hash(&mut h);
                        f.md_editing_draft.len().hash(&mut h);
                    }
                }
                TabKind::Repeater(rid) => {
                    6u8.hash(&mut h);
                    if let Some(rep) = self.repeaters.get(&rid) {
                        rep.path.hash(&mut h);
                        (rep.mode as u8).hash(&mut h);
                        rep.scheme.hash(&mut h);
                        rep.host.hash(&mut h);
                        rep.port.hash(&mut h);
                        rep.auto_content_length.hash(&mut h);
                        rep.dirty.hash(&mut h);
                        rep.raw_editor.len().hash(&mut h);
                        fast_content_sample_hash(rep.raw_editor.as_bytes()).hash(&mut h);
                        rep.split_ratio.to_bits().hash(&mut h);
                        (rep.view_mode as u8).hash(&mut h);
                        rep.req_canvas.cursor.hash(&mut h);
                        rep.req_canvas.anchor.hash(&mut h);
                        rep.req_canvas.scroll_y.to_bits().hash(&mut h);
                        (rep.fuzz.stage as u8).hash(&mut h);
                        (rep.fuzz.config_tab as u8).hash(&mut h);
                        rep.fuzz.results_rev.hash(&mut h);
                        (rep.fuzz.attack_mode as u8).hash(&mut h);
                        rep.fuzz.concurrency_text.hash(&mut h);
                        rep.fuzz.delay_ms_text.hash(&mut h);
                        rep.fuzz.timeout_secs_text.hash(&mut h);
                        rep.fuzz.grep_pattern.hash(&mut h);
                        rep.fuzz.grep_regex.hash(&mut h);
                        rep.fuzz.hide_404.hash(&mut h);
                        rep.fuzz.table_column_widths.len().hash(&mut h);
                        for &w in &rep.fuzz.table_column_widths {
                            w.to_bits().hash(&mut h);
                        }
                        rep.fuzz.active_set_index.hash(&mut h);
                        for set in &rep.fuzz.payload_sets {
                            (set.kind as u8).hash(&mut h);
                            set.list_text.len().hash(&mut h);
                            fast_content_sample_hash(set.list_text.as_bytes()).hash(&mut h);
                            set.num_start.hash(&mut h);
                            set.num_end.hash(&mut h);
                            set.num_step.hash(&mut h);
                            set.num_pad.hash(&mut h);
                            set.num_hex.hash(&mut h);
                            (set.builtin as u8).hash(&mut h);
                            set.file_path.hash(&mut h);
                            set.transform.url_encode.hash(&mut h);
                            set.transform.base64_encode.hash(&mut h);
                            set.transform.prefix.hash(&mut h);
                            set.transform.suffix.hash(&mut h);
                            set.transform.skip_empty.hash(&mut h);
                        }
                    }
                }
                TabKind::Plugin(pid) => {
                    7u8.hash(&mut h);
                    if let Some(p) = self.plugin_tabs.get(&pid) {
                        p.bundle_dir.hash(&mut h);
                    }
                }
                TabKind::Database(did) => {
                    8u8.hash(&mut h);
                    if let Some(db) = self.databases.get(&did) {
                        db.path.hash(&mut h);
                        (db.mode as u8).hash(&mut h);
                        db.selected_table.hash(&mut h);
                        db.search_input.hash(&mut h);
                    }
                }
                TabKind::SiteNode(sid) => {
                    9u8.hash(&mut h);
                    if let Some(st) = self.site_tabs.get(&sid) {
                        st.path.hash(&mut h);
                        (st.section as u8).hash(&mut h);
                        st.group_by_apex.hash(&mut h);
                        st.filter_query.hash(&mut h);
                    }
                }
                TabKind::AiChat(cid) => {
                    10u8.hash(&mut h);
                    self.ai_chat_tabs.get(&cid).hash(&mut h);
                }
                TabKind::Terminal(tid) => {
                    11u8.hash(&mut h);
                    if let Some(term) = self.terminals.get(&tid) {
                        term.cwd.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    /// Snapshots the active workspace's tabs, Hot-Exit buffers, layout, and panel state.
    pub fn capture_workspace_session(&self) -> Option<WorkspaceSession> {
        let ws = self.workspace.as_ref()?;
        let root = &ws.root;

        let sidebar_mode = match self.sidebar_mode {
            SidebarMode::Files => "files",
            SidebarMode::Search => "search",
        }
        .to_owned();

        let tree_expanded: Vec<String> = self
            .tree_expanded
            .iter()
            .filter(|p| p.starts_with(root))
            .map(|p| encode_session_path(root, p))
            .collect();

        let active_tab_index = self
            .active_tab_id
            .and_then(|aid| self.tabs.iter().position(|t| t.id == aid));

        let mut persisted_tabs = Vec::with_capacity(self.tabs.len());
        for tab in &self.tabs {
            let kind = match tab.kind {
                TabKind::History => Some(PersistedTabKind::History),
                TabKind::Proxy => Some(PersistedTabKind::Proxy),
                TabKind::BrowserConsole => Some(PersistedTabKind::BrowserConsole),
                TabKind::Plugins => Some(PersistedTabKind::Plugins),
                TabKind::Settings => Some(PersistedTabKind::Settings {
                    section: match self.settings_section {
                        SettingsSection::Ai => "ai",
                        SettingsSection::Proxy => "proxy",
                        SettingsSection::Browser => "browser",
                        SettingsSection::Workbench => "workbench",
                        SettingsSection::Plugins => "plugins",
                    }
                    .to_owned(),
                }),
                TabKind::ReleaseNotes => None,
                TabKind::File(fid) => self.files.get(&fid).map(|f| {
                    let effective_content = if let Some((s, e)) = f.md_editing_block {
                        replace_source_lines_for_save(&f.content, s, e, &f.md_editing_draft)
                    } else {
                        f.content.clone()
                    };
                    let unsaved_content = if f.is_scratch || f.dirty || effective_content != f.saved_content {
                        (effective_content.len() <= MAX_HOT_EXIT_BUFFER_BYTES)
                            .then_some(effective_content)
                    } else {
                        None
                    };
                    PersistedTabKind::File {
                        path: if f.is_scratch {
                            f.path.to_string_lossy().into_owned()
                        } else {
                            encode_session_path(root, &f.path)
                        },
                        is_scratch: f.is_scratch,
                        unsaved_content,
                        cursor: f.cursor,
                        anchor: f.anchor,
                        scroll_x: f.scroll_x,
                        scroll_y: f.scroll_y,
                        toml_mode: Some(match f.toml_mode {
                            TomlEditMode::Visual => "visual".to_owned(),
                            TomlEditMode::Source => "source".to_owned(),
                        }),
                        md_mode: Some(match f.md_mode {
                            MarkdownViewMode::Preview => "preview".to_owned(),
                            MarkdownViewMode::Source => "source".to_owned(),
                            MarkdownViewMode::Split => "split".to_owned(),
                        }),
                    }
                }),
                TabKind::Repeater(rid) => self.repeaters.get(&rid).map(|rep| {
                    let unsaved_raw_editor = if (rep.dirty || rep.path.is_none())
                        && rep.is_inline_editable()
                        && rep.raw_editor.len() <= MAX_HOT_EXIT_BUFFER_BYTES
                    {
                        Some(rep.raw_editor.clone())
                    } else {
                        None
                    };
                    let fuzz_has_state = rep.mode == RepeaterMode::Fuzzer
                        || !rep.fuzz.grep_pattern.is_empty()
                        || rep.fuzz.payload_sets.iter().any(|s| {
                            !s.list_text.is_empty()
                                || s.kind != PayloadSourceKind::List
                                || !s.file_path.is_empty()
                        });
                    let fuzz = fuzz_has_state.then(|| PersistedRepeaterFuzz {
                        stage: match rep.fuzz.stage {
                            FuzzViewStage::Results => "results",
                            FuzzViewStage::Config => "config",
                        }
                        .to_owned(),
                        config_tab: match rep.fuzz.config_tab {
                            FuzzConfigTab::Options => "options",
                            FuzzConfigTab::Payloads => "payloads",
                        }
                        .to_owned(),
                        attack_mode: match rep.fuzz.attack_mode {
                            AttackMode::Sniper => "sniper",
                            AttackMode::BatteringRam => "battering_ram",
                            AttackMode::Pitchfork => "pitchfork",
                            AttackMode::ClusterBomb => "cluster_bomb",
                        }
                        .to_owned(),
                        payload_sets: rep
                            .fuzz
                            .payload_sets
                            .iter()
                            .map(|s| PersistedFuzzPayloadSet {
                                kind: match s.kind {
                                    PayloadSourceKind::List => "list",
                                    PayloadSourceKind::Numbers => "numbers",
                                    PayloadSourceKind::BuiltIn => "builtin",
                                    PayloadSourceKind::WordlistFile => "wordlist_file",
                                }
                                .to_owned(),
                                list_text: if s.list_text.len() <= MAX_HOT_EXIT_BUFFER_BYTES {
                                    s.list_text.clone()
                                } else {
                                    String::new()
                                },
                                num_start: s.num_start.clone(),
                                num_end: s.num_end.clone(),
                                num_step: s.num_step.clone(),
                                num_pad: s.num_pad.clone(),
                                num_hex: s.num_hex,
                                builtin: match s.builtin {
                                    BuiltInPreset::CommonApiPaths => "common_api_paths",
                                    BuiltInPreset::HttpMethods => "http_methods",
                                    BuiltInPreset::CommonParams => "common_params",
                                    BuiltInPreset::BoundaryValues => "boundary_values",
                                    BuiltInPreset::CommonUserAgents => "common_user_agents",
                                }
                                .to_owned(),
                                file_path: s.file_path.clone(),
                                url_encode: s.transform.url_encode,
                                base64_encode: s.transform.base64_encode,
                                prefix: s.transform.prefix.clone(),
                                suffix: s.transform.suffix.clone(),
                                skip_empty: s.transform.skip_empty,
                            })
                            .collect(),
                        active_set_index: rep.fuzz.active_set_index,
                        concurrency_text: rep.fuzz.concurrency_text.clone(),
                        delay_ms_text: rep.fuzz.delay_ms_text.clone(),
                        timeout_secs_text: rep.fuzz.timeout_secs_text.clone(),
                        grep_pattern: rep.fuzz.grep_pattern.clone(),
                        grep_regex: rep.fuzz.grep_regex,
                        hide_404: rep.fuzz.hide_404,
                        table_column_widths: rep.fuzz.table_column_widths.clone(),
                    });
                    PersistedTabKind::Repeater {
                        path: rep.path.as_deref().map(|p| encode_session_path(root, p)),
                        mode: match rep.mode {
                            RepeaterMode::Repeater => "repeater".to_owned(),
                            RepeaterMode::Fuzzer => "fuzzer".to_owned(),
                        },
                        scheme: rep.scheme.clone(),
                        host: rep.host.clone(),
                        port: rep.port.clone(),
                        auto_content_length: rep.auto_content_length,
                        unsaved_raw_editor,
                        split_ratio: Some(rep.split_ratio),
                        view_mode: Some(payload_mode_to_str(rep.view_mode).to_owned()),
                        cursor: rep.req_canvas.cursor,
                        anchor: rep.req_canvas.anchor,
                        scroll_y: rep.req_canvas.scroll_y,
                        fuzz: fuzz.map(Box::new),
                    }
                }),
                TabKind::Plugin(pid) => self.plugin_tabs.get(&pid).map(|p| {
                    PersistedTabKind::Plugin {
                        bundle_dir: encode_session_path(root, &p.bundle_dir),
                    }
                }),
                TabKind::Database(did) => self.databases.get(&did).map(|db| {
                    PersistedTabKind::Database {
                        path: encode_session_path(root, &db.path),
                        mode: match db.mode {
                            SqliteViewMode::Data => "data".to_owned(),
                            SqliteViewMode::Schema => "schema".to_owned(),
                        },
                        selected_table: db.selected_table.clone(),
                        search_input: db.search_input.clone(),
                    }
                }),
                TabKind::SiteNode(sid) => self.site_tabs.get(&sid).map(|st| {
                    PersistedTabKind::SiteNode {
                        path: encode_session_path(root, &st.path),
                        section: match st.section {
                            SiteViewSection::Children => "children",
                            SiteViewSection::Endpoint => "endpoint",
                            SiteViewSection::History => "history",
                            SiteViewSection::Notes => "notes",
                            SiteViewSection::Issues => "issues",
                            SiteViewSection::Files => "files",
                        }
                        .to_owned(),
                        group_by_apex: st.group_by_apex,
                        filter_query: st.filter_query.clone(),
                    }
                }),
                TabKind::AiChat(cid) => {
                    let path = self
                        .ai_chat_tabs
                        .get(&cid)
                        .and_then(|opt| opt.as_deref())
                        .or_else(|| {
                            self.ai_chat_tab_gens
                                .get(&cid)
                                .is_some_and(|&g| g == self.ai.session_gen)
                                .then_some(self.ai.active_chat_path.as_deref())
                                .flatten()
                        })
                        .map(|p| encode_session_path(root, p));
                    Some(PersistedTabKind::AiChat { path })
                }
                TabKind::Terminal(tid) => self.terminals.get(&tid).map(|term| {
                    PersistedTabKind::Terminal {
                        cwd: Some(encode_session_path(root, &term.cwd)),
                    }
                }),
            };
            if let Some(kind) = kind {
                persisted_tabs.push(PersistedTab {
                    title: tab.title.clone(),
                    custom_title: tab.custom_title,
                    pinned: tab.pinned,
                    kind,
                });
            }
        }

        Some(WorkspaceSession {
            version: floatsuite_core::session::SESSION_SCHEMA_VERSION,
            sidebar_visible: self.sidebar_visible,
            sidebar_width: self.sidebar_width,
            sidebar_mode,
            ai_panel_visible: self.ai_panel_visible,
            ai_panel_width: self.ai_panel_width,
            bottom_terminal_open: self.bottom_terminal_open,
            bottom_terminal_height: self.bottom_terminal_height,
            tree_expanded,
            ai_input_draft: if self.ai.input.len() <= MAX_HOT_EXIT_BUFFER_BYTES {
                self.ai.input.clone()
            } else {
                String::new()
            },
            active_tab_index,
            tabs: persisted_tabs,
            history: PersistedHistoryState {
                search: self.history.filter.search.clone(),
                search_payload: self.history.filter.search_payload,
                method_filter: self.history.method_filter.clone(),
                status_filter: self.history.status_filter.clone(),
                hide_static: self.history.filter.hide_static,
                split_size: Some(self.history.split_size),
                req_view_mode: Some(payload_mode_to_str(self.history.req_view).to_owned()),
                resp_view_mode: Some(payload_mode_to_str(self.history.resp_view).to_owned()),
                table_column_widths: self.history.table_column_widths.clone(),
            },
            proxy: PersistedProxyState {
                split_size: Some(self.proxy.queue_split_size),
                view_mode: Some(payload_mode_to_str(self.proxy.response_view).to_owned()),
            },
            plugins_selected_id: self.plugins.selected_id.clone(),
        })
    }

    /// Persists a Repeater tab's Fuzz results cache to `.floatsuite/.fuzz-cache/` (sync or async)
    /// only when its `results_rev` changed since last flush.
    pub fn persist_fuzz_results_for_tab(&mut self, rep_id: u64, sync: bool) {
        let Some(ws_root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            return;
        };
        let job = {
            let Some(rep) = self.repeaters.get_mut(&rep_id) else {
                return;
            };
            if rep.fuzz.persisted_results_rev == rep.fuzz.results_rev {
                return;
            }
            let Some(req_path) = rep.path.clone() else {
                return;
            };
            rep.fuzz.persisted_results_rev = rep.fuzz.results_rev;
            if rep.fuzz.results.is_empty() {
                Some((req_path, None))
            } else {
                let cache = PersistedFuzzRunCache::from_items(
                    &rep.fuzz.results,
                    rep.fuzz.total_requests,
                    rep.fuzz.completed_requests,
                    rep.fuzz.elapsed_secs,
                    rep.fuzz.selected_result_index,
                );
                Some((req_path, Some(cache)))
            }
        };
        if let Some((req_path, cache_opt)) = job {
            match (sync, cache_opt) {
                (true, Some(cache)) => {
                    let _ = save_fuzz_results_cache(&ws_root, &req_path, &cache);
                }
                (true, None) => {
                    remove_fuzz_results_cache(&ws_root, &req_path);
                }
                (false, Some(cache)) => {
                    self.backend
                        .save_fuzz_results_async(ws_root, req_path, cache);
                }
                (false, None) => {
                    self.backend.remove_fuzz_results_async(ws_root, req_path);
                }
            }
        }
    }

    /// Persists the current workspace session synchronously (used on workspace switch, window
    /// close, and app drop so Hot-Exit text buffers and Fuzz results are never lost).
    pub fn save_workspace_session_sync(&mut self) {
        self.flush_pending_history_note(true);
        let rep_ids: Vec<u64> = self.repeaters.keys().copied().collect();
        for rid in rep_ids {
            self.persist_fuzz_results_for_tab(rid, true);
        }
        let Some(root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            return;
        };
        if let Some(session) = self.capture_workspace_session() {
            let _ = save_workspace_session(&root, &session);
            self.last_session_fingerprint = self.compute_workspace_session_fingerprint();
            self.session_dirty_since = None;
        }
    }

    /// Debounced background session auto-save invoked from `App::ui` with zero UI-thread disk IO.
    fn tick_workspace_session_autosave(&mut self, ui: &mut Ui<'_>) {
        let Some(root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            return;
        };
        let fp = self.compute_workspace_session_fingerprint();
        if fp != self.last_session_fingerprint {
            self.last_session_fingerprint = fp;
            self.session_dirty_since = Some(Instant::now());
        }
        if let Some(since) = self.session_dirty_since {
            const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(800);
            let elapsed = since.elapsed();
            if elapsed >= AUTOSAVE_DEBOUNCE {
                self.session_dirty_since = None;
                if let Some(session) = self.capture_workspace_session() {
                    self.backend.save_workspace_session_async(root, session);
                }
            } else {
                ui.request_repaint_after(AUTOSAVE_DEBOUNCE - elapsed);
            }
        }
    }

    /// Restores saved workspace tabs, Hot-Exit unsaved buffers, layout, and panel state from
    /// `<workspace_root>/.floatsuite/session.json`. Returns `true` when a valid session was loaded.
    fn restore_workspace_session(&mut self, ws_root: &Path) -> bool {
        let Ok(Some(session)) = load_workspace_session(ws_root) else {
            return false;
        };

        self.sidebar_visible = session.sidebar_visible;
        if session.sidebar_width.is_finite() && session.sidebar_width >= 140.0 {
            self.sidebar_width = session.sidebar_width.clamp(160.0, 520.0);
        }
        self.sidebar_mode = match session.sidebar_mode.as_str() {
            "search" => SidebarMode::Search,
            _ => SidebarMode::Files,
        };
        self.ai_panel_visible = session.ai_panel_visible;
        if session.ai_panel_width.is_finite() && session.ai_panel_width >= 260.0 {
            self.ai_panel_width = session.ai_panel_width.clamp(280.0, 720.0);
        }
        if session.bottom_terminal_height.is_finite() && session.bottom_terminal_height >= 120.0 {
            self.bottom_terminal_height = session.bottom_terminal_height.clamp(140.0, 640.0);
        }
        if !session.tree_expanded.is_empty() {
            let mut restored_expanded = BTreeSet::new();
            for rel in &session.tree_expanded {
                let p = decode_session_path(ws_root, rel);
                if p.is_dir() {
                    restored_expanded.insert(p);
                }
            }
            if !restored_expanded.is_empty() {
                self.tree_expanded = restored_expanded;
            }
        }

        // Restore History / Proxy / Plugins panel preferences
        self.history.filter.search = session.history.search;
        self.history.filter.search_payload = session.history.search_payload;
        if !session.history.method_filter.is_empty() {
            self.history.method_filter = session.history.method_filter;
        }
        if !session.history.status_filter.is_empty() {
            self.history.status_filter = session.history.status_filter;
        }
        self.history.filter.hide_static = session.history.hide_static;
        if let Some(sz) = session.history.split_size
            && sz.is_finite()
            && sz >= 120.0
        {
            self.history.split_size = sz.clamp(150.0, 520.0);
        }
        if let Some(m) = session.history.req_view_mode.as_deref() {
            self.history.req_view = payload_mode_from_str(m);
        }
        if let Some(m) = session.history.resp_view_mode.as_deref() {
            self.history.resp_view = payload_mode_from_str(m);
        }
        self.history.table_column_widths = session.history.table_column_widths;
        if let Some(sz) = session.proxy.split_size
            && sz.is_finite()
            && sz >= 120.0
        {
            self.proxy.queue_split_size = sz.clamp(140.0, 560.0);
        }
        if let Some(m) = session.proxy.view_mode.as_deref() {
            self.proxy.response_view = payload_mode_from_str(m);
        }
        self.plugins.selected_id = session.plugins_selected_id;

        // Restore each persisted tab in order, tracking original index -> restored tab_id
        let mut restored_tab_ids: Vec<Option<u64>> = Vec::with_capacity(session.tabs.len());
        for pt in session.tabs {
            let before_len = self.tabs.len();
            let restored_id: Option<u64> = match pt.kind {
                PersistedTabKind::History => {
                    self.open_history_tab();
                    self.active_tab_id
                }
                PersistedTabKind::Proxy => {
                    self.open_proxy_tab();
                    self.active_tab_id
                }
                PersistedTabKind::BrowserConsole => {
                    self.open_browser_console_tab();
                    self.active_tab_id
                }
                PersistedTabKind::Plugins => {
                    self.open_plugins_tab();
                    self.active_tab_id
                }
                PersistedTabKind::Settings { section } => {
                    let sec = match section.as_str() {
                        "proxy" => SettingsSection::Proxy,
                        "browser" => SettingsSection::Browser,
                        "workbench" => SettingsSection::Workbench,
                        "plugins" => SettingsSection::Plugins,
                        _ => SettingsSection::Ai,
                    };
                    self.open_settings_tab(sec);
                    self.active_tab_id
                }
                PersistedTabKind::File {
                    path,
                    is_scratch,
                    unsaved_content,
                    cursor,
                    anchor,
                    scroll_x,
                    scroll_y,
                    toml_mode,
                    md_mode,
                } => {
                    if is_scratch {
                        self.scratch_seq = self.scratch_seq.saturating_add(1);
                        let id = self.alloc_tab_id();
                        let vpath = if path.trim().is_empty() {
                            PathBuf::from(format!("scratch-{id}.txt"))
                        } else {
                            PathBuf::from(&path)
                        };
                        let content = unsaved_content.unwrap_or_default();
                        let mut st = FileTabState::new(vpath, content, None, false);
                        st.is_scratch = true;
                        if let Some(m) = md_mode.as_deref() {
                            st.md_mode = match m {
                                "preview" => MarkdownViewMode::Preview,
                                "split" => MarkdownViewMode::Split,
                                _ => MarkdownViewMode::Source,
                            };
                        } else {
                            st.md_mode = MarkdownViewMode::Source;
                        }
                        if let Some(m) = toml_mode.as_deref() {
                            st.toml_mode = match m {
                                "visual" => TomlEditMode::Visual,
                                _ => TomlEditMode::Source,
                            };
                        }
                        st.cursor = cursor;
                        st.anchor = anchor;
                        st.clamp_offsets();
                        st.scroll_x = if scroll_x.is_finite() { scroll_x.max(0.0) } else { 0.0 };
                        st.scroll_y = if scroll_y.is_finite() { scroll_y.max(0.0) } else { 0.0 };
                        let title = if pt.title.trim().is_empty() {
                            format!("草稿 {}.txt", self.scratch_seq)
                        } else {
                            pt.title.clone()
                        };
                        self.files.insert(id, st);
                        self.tabs
                            .push(TabEntry::new(id, TabKind::File(id), title, false));
                        self.active_tab_id = Some(id);
                        Some(id)
                    } else {
                        let full = decode_session_path(ws_root, &path);
                        let exists = full.is_file();
                        if !exists && unsaved_content.is_none() {
                            None
                        } else {
                            if exists {
                                self.open_file_tab(full);
                            } else {
                                let id = self.alloc_tab_id();
                                let title = file_label(&full);
                                let mut st = FileTabState::new(full, String::new(), None, false);
                                st.saved_content.clear();
                                self.files.insert(id, st);
                                self.tabs
                                    .push(TabEntry::new(id, TabKind::File(id), title, true));
                                self.active_tab_id = Some(id);
                            }
                            if let Some(tid) = self.active_tab_id
                                && let Some(TabKind::File(fid)) = self
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == tid)
                                    .map(|t| t.kind)
                            {
                                let mut mark_dirty = false;
                                if let Some(f) = self.files.get_mut(&fid) {
                                    if let Some(buf) = unsaved_content
                                        && buf != f.saved_content
                                    {
                                        f.content = buf;
                                        f.dirty = true;
                                        f.bump_content_rev();
                                        mark_dirty = true;
                                    }
                                    f.cursor = cursor;
                                    f.anchor = anchor;
                                    f.clamp_offsets();
                                    f.scroll_x =
                                        if scroll_x.is_finite() { scroll_x.max(0.0) } else { 0.0 };
                                    f.scroll_y =
                                        if scroll_y.is_finite() { scroll_y.max(0.0) } else { 0.0 };
                                    if let Some(m) = toml_mode.as_deref() {
                                        f.toml_mode = match m {
                                            "source" => TomlEditMode::Source,
                                            _ => TomlEditMode::Visual,
                                        };
                                    }
                                    if let Some(m) = md_mode.as_deref() {
                                        f.md_mode = match m {
                                            "source" => MarkdownViewMode::Source,
                                            "split" => MarkdownViewMode::Split,
                                            _ => MarkdownViewMode::Preview,
                                        };
                                    }
                                }
                                if mark_dirty {
                                    self.set_tab_dirty(tid, true);
                                }
                            }
                            self.active_tab_id
                        }
                    }
                }
                PersistedTabKind::Repeater {
                    path,
                    mode,
                    scheme,
                    host,
                    port,
                    auto_content_length,
                    unsaved_raw_editor,
                    split_ratio,
                    view_mode,
                    cursor,
                    anchor,
                    scroll_y,
                    fuzz,
                } => {
                    let mut opened_rep_id: Option<u64> = None;
                    if let Some(p_str) = path.as_deref() {
                        let full = decode_session_path(ws_root, p_str);
                        if full.is_file() {
                            self.open_repeater_file(full);
                            if let Some(TabKind::Repeater(rid)) = self
                                .active_tab_id
                                .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
                                .map(|t| t.kind)
                            {
                                opened_rep_id = Some(rid);
                            }
                        }
                    }
                    if opened_rep_id.is_none()
                        && let Some(raw) = unsaved_raw_editor.as_deref()
                    {
                        let target = TargetEndpoint {
                            scheme: if scheme.eq_ignore_ascii_case("http") {
                                "http".to_owned()
                            } else {
                                "https".to_owned()
                            },
                            host: host.clone(),
                            port: port.parse::<u16>().unwrap_or(443),
                        };
                        let (head_text, body_text) = match split_head_and_body(raw.as_bytes()) {
                            Some((h, b)) => (
                                String::from_utf8_lossy(h).into_owned(),
                                String::from_utf8_lossy(b).into_owned(),
                            ),
                            None => (raw.to_owned(), String::new()),
                        };
                        let doc = HttpFileDoc {
                            target,
                            auto_content_length,
                            head_text,
                            body: RequestBody::Utf8(body_text),
                        };
                        let id = self.alloc_tab_id();
                        let rep_st = RepeaterTabState::from_doc(None, doc);
                        let title = if pt.title.trim().is_empty() {
                            "Request".to_owned()
                        } else {
                            pt.title.clone()
                        };
                        self.repeaters.insert(id, rep_st);
                        self.tabs
                            .push(TabEntry::new(id, TabKind::Repeater(id), title, false));
                        self.active_tab_id = Some(id);
                        opened_rep_id = Some(id);
                    }
                    if let Some(rid) = opened_rep_id
                        && let Some(rep) = self.repeaters.get_mut(&rid)
                    {
                        rep.mode = match mode.as_str() {
                            "fuzzer" => RepeaterMode::Fuzzer,
                            _ => RepeaterMode::Repeater,
                        };
                        if let Some(r) = split_ratio
                            && r.is_finite()
                        {
                            rep.split_ratio = r.clamp(0.25, 0.75);
                        }
                        if let Some(vm) = view_mode.as_deref() {
                            rep.view_mode = payload_mode_from_str(vm);
                        }
                        if let Some(raw) = unsaved_raw_editor
                            && rep.is_inline_editable()
                            && !rep.parse_failed
                        {
                            if !scheme.is_empty() {
                                rep.scheme = scheme;
                            }
                            if !host.is_empty() {
                                rep.host = host;
                            }
                            if !port.is_empty() {
                                rep.port = port;
                            }
                            rep.auto_content_length = auto_content_length;
                            if raw != rep.raw_editor {
                                rep.raw_editor = raw;
                                rep.dirty = rep.compute_dirty();
                            }
                        }
                        rep.req_canvas.cursor = cursor;
                        rep.req_canvas.anchor = anchor;
                        rep.req_canvas.scroll_y =
                            if scroll_y.is_finite() { scroll_y.max(0.0) } else { 0.0 };
                        if let Some(pf) = fuzz.map(|b| *b) {
                            rep.fuzz.stage = match pf.stage.as_str() {
                                "results" => FuzzViewStage::Results,
                                _ => FuzzViewStage::Config,
                            };
                            rep.fuzz.config_tab = match pf.config_tab.as_str() {
                                "options" => FuzzConfigTab::Options,
                                _ => FuzzConfigTab::Payloads,
                            };
                            rep.fuzz.attack_mode = match pf.attack_mode.as_str() {
                                "battering_ram" => AttackMode::BatteringRam,
                                "pitchfork" => AttackMode::Pitchfork,
                                "cluster_bomb" => AttackMode::ClusterBomb,
                                _ => AttackMode::Sniper,
                            };
                            if !pf.payload_sets.is_empty() {
                                rep.fuzz.payload_sets = pf
                                    .payload_sets
                                    .into_iter()
                                    .map(|ps| PayloadSetConfig {
                                        kind: match ps.kind.as_str() {
                                            "numbers" => PayloadSourceKind::Numbers,
                                            "builtin" => PayloadSourceKind::BuiltIn,
                                            "wordlist_file" => PayloadSourceKind::WordlistFile,
                                            _ => PayloadSourceKind::List,
                                        },
                                        list_text: ps.list_text,
                                        num_start: if ps.num_start.is_empty() {
                                            "1".to_owned()
                                        } else {
                                            ps.num_start
                                        },
                                        num_end: if ps.num_end.is_empty() {
                                            "20".to_owned()
                                        } else {
                                            ps.num_end
                                        },
                                        num_step: if ps.num_step.is_empty() {
                                            "1".to_owned()
                                        } else {
                                            ps.num_step
                                        },
                                        num_pad: if ps.num_pad.is_empty() {
                                            "0".to_owned()
                                        } else {
                                            ps.num_pad
                                        },
                                        num_hex: ps.num_hex,
                                        builtin: match ps.builtin.as_str() {
                                            "http_methods" => BuiltInPreset::HttpMethods,
                                            "common_params" => BuiltInPreset::CommonParams,
                                            "boundary_values" => BuiltInPreset::BoundaryValues,
                                            "common_user_agents" => BuiltInPreset::CommonUserAgents,
                                            _ => BuiltInPreset::CommonApiPaths,
                                        },
                                        file_path: ps.file_path,
                                        transform: PayloadTransform {
                                            url_encode: ps.url_encode,
                                            base64_encode: ps.base64_encode,
                                            prefix: ps.prefix,
                                            suffix: ps.suffix,
                                            skip_empty: ps.skip_empty,
                                        },
                                    })
                                    .collect();
                            }
                            rep.fuzz.active_set_index = pf
                                .active_set_index
                                .min(rep.fuzz.payload_sets.len().saturating_sub(1));
                            if !pf.concurrency_text.is_empty() {
                                rep.fuzz.concurrency_text = pf.concurrency_text;
                            }
                            if !pf.delay_ms_text.is_empty() {
                                rep.fuzz.delay_ms_text = pf.delay_ms_text;
                            }
                            if !pf.timeout_secs_text.is_empty() {
                                rep.fuzz.timeout_secs_text = pf.timeout_secs_text;
                            }
                            rep.fuzz.grep_pattern = pf.grep_pattern;
                            rep.fuzz.grep_regex = pf.grep_regex;
                            rep.fuzz.hide_404 = pf.hide_404;
                            rep.fuzz.table_column_widths = pf.table_column_widths;
                        }
                        self.active_tab_id
                    } else {
                        None
                    }
                }
                PersistedTabKind::Plugin { bundle_dir } => {
                    let full = decode_session_path(ws_root, &bundle_dir);
                    if full.is_dir() {
                        self.open_plugin_bundle_tab(full);
                        self.active_tab_id
                    } else {
                        None
                    }
                }
                PersistedTabKind::Database {
                    path,
                    mode,
                    selected_table,
                    search_input,
                } => {
                    let full = decode_session_path(ws_root, &path);
                    if full.is_file() {
                        self.open_database_tab(full);
                        if let Some(tid) = self.active_tab_id
                            && let Some(TabKind::Database(did)) = self
                                .tabs
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.kind)
                            && let Some(db) = self.databases.get_mut(&did)
                        {
                            db.mode = match mode.as_str() {
                                "schema" => SqliteViewMode::Schema,
                                _ => SqliteViewMode::Data,
                            };
                            db.selected_table = selected_table;
                            db.search_input = search_input;
                        }
                        self.active_tab_id
                    } else {
                        None
                    }
                }
                PersistedTabKind::SiteNode {
                    path,
                    section,
                    group_by_apex,
                    filter_query,
                } => {
                    let full = decode_session_path(ws_root, &path);
                    if full.is_dir() {
                        self.open_site_node_tab(full);
                        if let Some(tid) = self.active_tab_id
                            && let Some(TabKind::SiteNode(sid)) = self
                                .tabs
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.kind)
                            && let Some(st) = self.site_tabs.get_mut(&sid)
                        {
                            st.section = match section.as_str() {
                                "endpoint" => SiteViewSection::Endpoint,
                                "history" => SiteViewSection::History,
                                "notes" => SiteViewSection::Notes,
                                "issues" => SiteViewSection::Issues,
                                "files" => SiteViewSection::Files,
                                _ => SiteViewSection::Children,
                            };
                            st.section_initialized = true;
                            st.group_by_apex = group_by_apex;
                            st.filter_query = filter_query;
                        }
                        self.active_tab_id
                    } else {
                        None
                    }
                }
                PersistedTabKind::AiChat { path } => {
                    let target = path
                        .as_deref()
                        .map(|p| decode_session_path(ws_root, p))
                        .filter(|p| p.is_file());
                    self.open_ai_chat_tab(target);
                    self.active_tab_id
                }
                PersistedTabKind::Terminal { cwd } => {
                    let target_cwd = cwd
                        .as_deref()
                        .map(|p| decode_session_path(ws_root, p))
                        .filter(|p| p.is_dir())
                        .unwrap_or_else(|| ws_root.to_path_buf());
                    let id = self.alloc_tab_id();
                    let term = self.create_terminal_state(id, "Terminal".to_owned(), target_cwd);
                    let title = term.display_label().to_owned();
                    self.terminals.insert(id, term);
                    self.tabs
                        .push(TabEntry::new(id, TabKind::Terminal(id), title, false));
                    self.active_tab_id = Some(id);
                    Some(id)
                }
            };

            if let Some(tid) = restored_id
                && self.tabs.len() > before_len
                && let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid)
            {
                tab.pinned = pt.pinned;
                if pt.custom_title && !pt.title.trim().is_empty() {
                    tab.title = pt.title;
                    tab.custom_title = true;
                }
            }
            restored_tab_ids.push(restored_id);
        }

        // Restore active tab selection
        if let Some(target_idx) = session.active_tab_index {
            if let Some(tid) = restored_tab_ids.get(target_idx).and_then(|opt| *opt) {
                self.activate_tab(tid);
            } else if let Some(first) = self.tabs.first().map(|t| t.id) {
                self.activate_tab(first);
            }
        } else if let Some(first) = self.tabs.first().map(|t| t.id) {
            self.activate_tab(first);
        }

        // Restore AI composer unsent draft text AFTER restoring any AiChat tab (which may call
        // `new_ai_session()`).
        self.ai.input = session.ai_input_draft;

        // Restore floating bottom terminal panel if it was open
        if session.bottom_terminal_open {
            if self.bottom_terminals.is_empty() {
                self.add_bottom_terminal();
            }
            self.bottom_terminal_open = true;
        }

        true
    }

    /// Marks the active workspace as trusted (persisted in `trusted-workspaces.json`) and
    /// immediately reloads its plugins.
    pub fn trust_current_workspace(&mut self) {
        let Some(ws_root) = self.workspace.as_ref().map(|ws| ws.root.clone()) else {
            return;
        };
        let ws_name = self
            .workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_default();
        if let Err(err) = TrustedWorkspaces::trust_and_save(self.backend.config_dir(), &ws_root) {
            self.status_message = Some(format!("保存工作区信任状态失败: {err}"));
            return;
        }
        self.workspace_trusted = true;
        self.trust_prompt_pending = false;
        self.reload_plugins_with_workspace_config();
        self.refresh_loaded_skills();
        self.refresh_mcp_servers();
        self.status_message = Some(format!("已信任工作区: {ws_name}"));
    }

    /// Revokes trust for the active workspace, immediately halting and unloading all plugins and
    /// cancelling background plugin tasks.
    pub fn untrust_current_workspace(&mut self) {
        let Some(ws_root) = self.workspace.as_ref().map(|ws| ws.root.clone()) else {
            return;
        };
        let ws_name = self
            .workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_default();
        if let Err(err) = TrustedWorkspaces::untrust_and_save(self.backend.config_dir(), &ws_root) {
            self.status_message = Some(format!("撤销工作区信任失败: {err}"));
            return;
        }
        self.workspace_trusted = false;
        self.trust_prompt_pending = false;
        self.backend.plugin_manager().clear_all_plugin_states();
        self.plugins.list.clear();
        self.plugins.selected_id = None;
        self.plugins.logs.clear();
        self.plugin_pages.clear();
        self.active_rendered_plugin_id = None;
        self.plugin_badges.clear();
        self.notices.items.retain(|n| n.source_plugin_id.is_none());
        self.reload_plugins_with_workspace_config();
        self.refresh_loaded_skills();
        self.refresh_mcp_servers();
        self.status_message = Some(format!("已撤销工作区信任并停用插件: {ws_name}"));
    }

    /// Enables a global `.plugin/` bundle inside the active workspace by creating a directory
    /// symlink (or Windows junction) in `<workspace>/.floatsuite/plugins/`.
    ///
    /// Requires the workspace to be trusted; if untrusted, opens the Workspace Trust dialog.
    pub fn enable_global_plugin_in_workspace(
        &mut self,
        global_bundle: &Path,
    ) -> Result<PathBuf, String> {
        let Some(ws) = self.workspace.as_ref() else {
            return Err("请先打开一个工作区".to_owned());
        };
        if !self.workspace_trusted {
            self.trust_prompt_pending = true;
            return Err("当前工作区未信任，请先信任工作区后再启用插件".to_owned());
        }
        let linked = ws
            .link_global_plugin(global_bundle)
            .map_err(|err| format!("启用全局插件失败: {err}"))?;
        let fs_dir = ws.floatsuite_dir();
        let plugins_dir = ws.plugins_dir();
        self.refresh_file_tree();
        self.tree_expanded.insert(fs_dir);
        self.tree_expanded.insert(plugins_dir);
        self.reload_plugins();
        let name = linked
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.status_message = Some(format!("已在当前工作区启用全局插件: {name}"));
        Ok(linked)
    }

    /// Disables a symlinked global plugin in the active workspace by unlinking ONLY the symlink
    /// inside `<workspace>/.floatsuite/plugins/<bundle_name>` (never deletes the global source).
    pub fn disable_global_plugin_in_workspace(&mut self, bundle_name: &str) -> Result<(), String> {
        let Some(ws) = self.workspace.as_ref() else {
            return Err("请先打开一个工作区".to_owned());
        };
        let link_path = ws.plugins_dir().join(bundle_name);
        let removed = ws
            .unlink_global_plugin(bundle_name)
            .map_err(|err| format!("取消启用全局插件失败: {err}"))?;
        if removed {
            self.close_tabs_under(&link_path);
            self.refresh_file_tree();
            self.reload_plugins();
            self.status_message = Some(format!(
                "已取消启用全局插件（已移除工作区软链）: {bundle_name}"
            ));
        }
        Ok(())
    }

    /// Pure in-memory check (safe for `App::ui`) of whether a global `.plugin/` bundle is currently
    /// symlinked into the active workspace.
    pub fn is_global_plugin_enabled_in_workspace(&self, global_bundle: &Path) -> bool {
        self.plugins
            .global_catalog
            .iter()
            .any(|item| item.bundle_dir == global_bundle && item.linked_in_workspace)
    }

    fn rebuild_http_files_cache(&mut self) {
        self.http_files_cache.clear();
        collect_http_files_into(&self.floatsuite_tree, &mut self.http_files_cache);
        collect_http_files_into(&self.file_tree, &mut self.http_files_cache);
    }

    /// Rescans `~/.floatsuite`, `.floatsuite`, and the workspace directory tree on demand.
    pub fn refresh_file_tree(&mut self) {
        if let Ok(g_tree) = self.global_dir.scan_tree() {
            self.global_tree = g_tree;
        }
        let Some(ws) = &self.workspace else {
            return;
        };
        if let Ok(fs_tree) = ws.scan_floatsuite_tree() {
            self.floatsuite_tree = fs_tree;
        }
        match ws.scan_tree() {
            Ok(tree) => {
                self.file_tree = tree;
                self.rebuild_http_files_cache();
            }
            Err(err) => {
                self.status_message = Some(format!("刷新文件树失败: {err}"));
            }
        }
        self.refresh_stream_proxy_template();
        self.refresh_browser_console_file();
        self.refresh_sidebar_pins_meta();
    }

    /// Dispatches a non-blocking background tree scan (`BackendEvent::FileTreeScanned`) so
    /// filesystem watcher events and async `.chat` saves never stall the UI thread.
    pub fn refresh_file_tree_async(&self) {
        let global_root = self.global_dir.root.clone();
        let workspace_root = self.workspace.as_ref().map(|ws| ws.root.clone());
        self.backend
            .scan_file_trees_async(global_root, workspace_root);
    }

    /// Returns `true` if `path` is currently pinned at the top of the sidebar tree.
    pub fn is_sidebar_pinned(&self, path: &Path) -> bool {
        self.tree_pinned.iter().any(|item| item.path == path)
    }

    /// Toggles sidebar pinning for `path` and persists the workspace's pinned list.
    pub fn toggle_sidebar_pin(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        if let Some(pos) = self.tree_pinned.iter().position(|item| item.path == path) {
            let removed = self.tree_pinned.remove(pos);
            self.pinned_tree_expanded
                .retain(|p| p != &removed.path && !p.starts_with(&removed.path));
            self.persist_sidebar_pins();
            self.status_message = Some(format!("已取消置顶: {name}"));
        } else {
            let is_dir = path.is_dir();
            self.tree_pinned.push(PinnedTreeItem { path, is_dir });
            self.persist_sidebar_pins();
            self.status_message = Some(format!("已置顶: {name}"));
        }
    }

    /// Reorders a pinned sidebar item (`src`) before or after `target` and persists the new order.
    pub fn reorder_sidebar_pin(&mut self, src: &Path, target: &Path, after: bool) {
        if src == target {
            return;
        }
        let Some(from_idx) = self.tree_pinned.iter().position(|i| i.path == src) else {
            return;
        };
        let Some(target_idx) = self.tree_pinned.iter().position(|i| i.path == target) else {
            return;
        };
        let item = self.tree_pinned.remove(from_idx);
        let adj_target = if from_idx < target_idx {
            target_idx - 1
        } else {
            target_idx
        };
        let insert_at = if after { adj_target + 1 } else { adj_target }.min(self.tree_pinned.len());
        self.tree_pinned.insert(insert_at, item);
        self.persist_sidebar_pins();
    }

    /// Moves a pinned sidebar item up (`delta < 0`) or down (`delta > 0`) by `delta` slots and
    /// persists the updated order.
    pub fn move_sidebar_pin_by(&mut self, path: &Path, delta: isize) {
        let len = self.tree_pinned.len();
        if len < 2 || delta == 0 {
            return;
        }
        let Some(idx) = self.tree_pinned.iter().position(|i| i.path == path) else {
            return;
        };
        let next = (idx as isize + delta).clamp(0, (len - 1) as isize) as usize;
        if next == idx {
            return;
        }
        let item = self.tree_pinned.remove(idx);
        self.tree_pinned.insert(next, item);
        self.persist_sidebar_pins();
    }

    /// Reveals and expands a pinned directory inside the sidebar file tree.
    pub fn reveal_pinned_dir(&mut self, dir: PathBuf) {
        let mut cur = Some(dir.as_path());
        while let Some(p) = cur {
            self.tree_expanded.insert(p.to_path_buf());
            if self.workspace.as_ref().is_some_and(|ws| p == ws.root)
                || p == self.global_dir.root
            {
                break;
            }
            cur = p.parent();
        }
        self.set_single_tree_selection(dir);
    }

    fn persist_sidebar_pins(&self) {
        if let Some(ws) = &self.workspace {
            let paths: Vec<PathBuf> = self.tree_pinned.iter().map(|i| i.path.clone()).collect();
            let _ = SidebarPins::save_for_workspace(self.backend.config_dir(), ws, &paths);
        }
    }

    fn refresh_sidebar_pins_meta(&mut self) {
        let builtins: Vec<PathBuf> = self
            .workspace
            .as_ref()
            .map(SidebarPins::default_paths_for)
            .unwrap_or_default();
        let before = self.tree_pinned.len();
        self.tree_pinned.retain_mut(|item| {
            let exists = item.path.exists()
                || is_path_symlink(&item.path)
                || builtins.iter().any(|b| b == &item.path);
            if exists {
                item.is_dir = item.path.is_dir();
            }
            exists
        });
        if self.tree_pinned.len() != before {
            self.persist_sidebar_pins();
        }
    }

    /// Reloads the raw `.floatsuite/stream.proxy` template from disk for the idle Proxy view.
    pub fn refresh_stream_proxy_template(&mut self) {
        if let Some(ws) = &self.workspace {
            self.proxy.stream_proxy_template = ws.read_stream_proxy_content();
        }
    }

    /// Creates a new file inside `parent_dir` (workspace or global `~/.floatsuite`), refreshes the
    /// tree, and opens it in a tab.
    pub fn sidebar_create_file(&mut self, parent_dir: &Path, name: &str) -> Result<PathBuf, String> {
        let created = if self.is_global_path(parent_dir) {
            self.global_dir
                .create_file_in(parent_dir, name)
                .map_err(|err| format!("创建文件失败: {err}"))?
        } else {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            ws.create_file_in(parent_dir, name)
                .map_err(|err| format!("创建文件失败: {err}"))?
        };
        let parent_buf = parent_dir.to_path_buf();
        self.refresh_file_tree();
        if self.is_config_toml_path(&created) {
            self.refresh_config_meta();
        }
        self.tree_expanded.insert(parent_buf.clone());
        let mut anc = created.parent();
        while let Some(dir) = anc {
            self.tree_expanded.insert(dir.to_path_buf());
            if dir == parent_buf {
                break;
            }
            anc = dir.parent();
        }
        self.open_path(created.clone());
        self.status_message = Some(format!(
            "已新建文件: {}",
            created
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ));
        Ok(created)
    }

    /// Creates a new directory inside `parent_dir` (workspace or global `~/.floatsuite`),
    /// refreshes the tree, and expands it.
    pub fn sidebar_create_dir(&mut self, parent_dir: &Path, name: &str) -> Result<PathBuf, String> {
        let created = if self.is_global_path(parent_dir) {
            self.global_dir
                .create_dir_in(parent_dir, name)
                .map_err(|err| format!("创建文件夹失败: {err}"))?
        } else {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            ws.create_dir_in(parent_dir, name)
                .map_err(|err| format!("创建文件夹失败: {err}"))?
        };
        let parent_buf = parent_dir.to_path_buf();
        self.refresh_file_tree();
        self.tree_expanded.insert(parent_buf.clone());
        let mut anc = created.parent();
        while let Some(dir) = anc {
            self.tree_expanded.insert(dir.to_path_buf());
            if dir == parent_buf {
                break;
            }
            anc = dir.parent();
        }
        self.tree_expanded.insert(created.clone());
        self.tree_selected = Some(created.clone());
        self.status_message = Some(format!(
            "已新建文件夹: {}",
            created
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ));
        Ok(created)
    }

    /// Renames `src` to `new_name`, remaps open tabs/expanded state, and refreshes the tree.
    pub fn sidebar_rename(&mut self, src: &Path, new_name: &str) -> Result<PathBuf, String> {
        let dest = if self.is_global_path(src) {
            self.global_dir
                .rename_entry(src, new_name)
                .map_err(|err| format!("重命名失败: {err}"))?
        } else {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            ws.rename_entry(src, new_name)
                .map_err(|err| format!("重命名失败: {err}"))?
        };
        self.remap_open_paths(src, &dest);
        self.refresh_file_tree();
        if self.is_config_toml_path(src) || self.is_config_toml_path(&dest) {
            self.refresh_config_meta();
        }
        if self.is_plugin_related_path(src) || self.is_plugin_related_path(&dest) {
            self.reload_plugins();
        }
        self.tree_selected = Some(dest.clone());
        self.status_message = Some(format!(
            "已重命名为: {}",
            dest.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ));
        Ok(dest)
    }

    /// Records one or more paths in the in-app file clipboard for Copy or Cut.
    pub fn sidebar_set_clipboard(&mut self, paths: Vec<PathBuf>, cut: bool) {
        let pruned = prune_nested_paths(&paths);
        if pruned.is_empty() {
            return;
        }
        let summary = if pruned.len() == 1 {
            pruned[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            format!("{} 个项目", pruned.len())
        };
        self.file_clipboard = Some(FileClipboard { paths: pruned, cut });
        self.status_message = Some(if cut {
            format!("已剪切: {summary}")
        } else {
            format!("已复制: {summary}")
        });
    }

    /// Pastes all in-app clipboard entries into `dest_dir` (moves on cut, copies on copy).
    pub fn sidebar_paste_into(&mut self, dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
        let Some(clip) = self.file_clipboard.clone() else {
            return Err("剪贴板为空".to_owned());
        };
        if clip.cut {
            let moved = self.sidebar_move_many(&clip.paths, dest_dir)?;
            self.file_clipboard = None;
            Ok(moved)
        } else {
            let mut copied_paths = Vec::new();
            for src in &clip.paths {
                let copied = self.copy_managed_entry(src, dest_dir)?;
                copied_paths.push(copied);
            }
            let any_plugin = copied_paths.iter().any(|p| self.is_plugin_related_path(p));
            let any_cfg = copied_paths.iter().any(|p| self.is_config_toml_path(p));
            self.refresh_file_tree();
            if any_cfg {
                self.refresh_config_meta();
            }
            if any_plugin {
                self.reload_plugins();
            }
            self.tree_expanded.insert(dest_dir.to_path_buf());
            self.tree_selection = copied_paths.iter().cloned().collect();
            self.tree_selected = copied_paths.last().cloned();
            let summary = if copied_paths.len() == 1 {
                copied_paths[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                format!("{} 个项目", copied_paths.len())
            };
            self.status_message = Some(format!("已粘贴: {summary}"));
            Ok(copied_paths)
        }
    }

    fn is_within_managed_root(&self, path: &Path) -> bool {
        self.is_global_path(path)
            || self
                .workspace
                .as_ref()
                .is_some_and(|ws| path.starts_with(&ws.root))
    }

    fn is_protected_managed_path(&self, path: &Path) -> bool {
        self.global_dir.is_protected_path(path)
            || self
                .workspace
                .as_ref()
                .is_some_and(|ws| ws.is_protected_path(path))
    }

    fn is_plugin_related_path(&self, path: &Path) -> bool {
        self.is_plugin_js_path(path)
            || is_plugin_bundle_dir(path)
            || path.starts_with(self.global_dir.plugins_dir())
            || self
                .workspace
                .as_ref()
                .is_some_and(|ws| path.starts_with(ws.plugins_dir()))
    }

    fn move_managed_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
        if self.is_global_path(src) && self.is_global_path(dest_dir) {
            return self
                .global_dir
                .move_entry(src, dest_dir)
                .map_err(|err| format!("移动失败: {err}"));
        }
        if !self.is_global_path(src) && !self.is_global_path(dest_dir) {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            return ws
                .move_entry(src, dest_dir)
                .map_err(|err| format!("移动失败: {err}"));
        }
        // Cross-root move between workspace and global `~/.floatsuite`.
        if !self.is_within_managed_root(src) || !self.is_within_managed_root(dest_dir) {
            return Err("移动失败: 路径超出管理范围".to_owned());
        }
        if self.is_protected_managed_path(src) {
            return Err("移动失败: 不能移动受保护的内置项目".to_owned());
        }
        if !dest_dir.is_dir() {
            return Err("移动失败: 目标不是文件夹".to_owned());
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err("移动失败: 不能将文件夹移动到自身内部".to_owned());
        }
        let file_name = src
            .file_name()
            .ok_or_else(|| "移动失败: 无效的文件名".to_owned())?;
        let dest = dest_dir.join(file_name);
        if dest == src {
            return Ok(dest);
        }
        if dest.exists() {
            return Err(format!(
                "移动失败: 目标位置已存在同名项 {}",
                file_name.to_string_lossy()
            ));
        }
        if fs::rename(src, &dest).is_err() {
            // Cross-device fallback (e.g. moving between different disks/mount points).
            if is_path_symlink(src) {
                if src.is_dir() {
                    copy_dir_recursive(src, &dest)
                        .map_err(|err| format!("移动失败: {err}"))?;
                } else {
                    fs::copy(src, &dest).map_err(|err| format!("移动失败: {err}"))?;
                }
                remove_symlink_only(src).map_err(|err| format!("移动后清理软链失败: {err}"))?;
            } else if src.is_dir() {
                copy_dir_recursive(src, &dest)
                    .map_err(|err| format!("移动失败: {err}"))?;
                fs::remove_dir_all(src).map_err(|err| format!("移动后清理源目录失败: {err}"))?;
            } else {
                fs::copy(src, &dest).map_err(|err| format!("移动失败: {err}"))?;
                fs::remove_file(src).map_err(|err| format!("移动后清理源文件失败: {err}"))?;
            }
        }
        Ok(dest)
    }

    fn copy_managed_entry(&self, src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
        if self.is_global_path(src) && self.is_global_path(dest_dir) {
            return self
                .global_dir
                .copy_entry(src, dest_dir)
                .map_err(|err| format!("粘贴失败: {err}"));
        }
        if !self.is_global_path(src) && !self.is_global_path(dest_dir) {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            return ws
                .copy_entry(src, dest_dir)
                .map_err(|err| format!("粘贴失败: {err}"));
        }
        // Cross-root copy between workspace and global `~/.floatsuite`.
        if !self.is_within_managed_root(src) || !self.is_within_managed_root(dest_dir) {
            return Err("粘贴失败: 路径超出管理范围".to_owned());
        }
        if src == self.global_dir.root()
            || self.workspace.as_ref().is_some_and(|ws| {
                src == ws.root
                    || src == ws.floatsuite_dir()
                    || src == ws.history_db_path()
                    || src == ws.data_dir()
                    || src == ws.stream_proxy_path()
                    || src == ws.console_browser_path()
            })
        {
            return Err("粘贴失败: 不能复制受保护的核心项目".to_owned());
        }
        if !dest_dir.is_dir() {
            return Err("粘贴失败: 目标不是文件夹".to_owned());
        }
        if src.is_dir() && (dest_dir == src || dest_dir.starts_with(src)) {
            return Err("粘贴失败: 不能将文件夹复制到自身内部".to_owned());
        }
        let name = src
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "粘贴失败: 无效的文件名".to_owned())?;
        let mut dest = dest_dir.join(name);
        if dest.exists() {
            let (stem, ext) = if src.is_dir() {
                (name.to_owned(), None)
            } else {
                match name.rsplit_once('.') {
                    Some((s, e)) if !s.is_empty() => (s.to_owned(), Some(e.to_owned())),
                    _ => (name.to_owned(), None),
                }
            };
            for idx in 1u32..=10_000 {
                let suffix = if idx == 1 {
                    " copy".to_owned()
                } else {
                    format!(" copy {idx}")
                };
                let candidate = match &ext {
                    Some(e) => dest_dir.join(format!("{stem}{suffix}.{e}")),
                    None => dest_dir.join(format!("{stem}{suffix}")),
                };
                if !candidate.exists() {
                    dest = candidate;
                    break;
                }
            }
        }
        if src.is_dir() {
            copy_dir_recursive(src, &dest).map_err(|err| format!("粘贴失败: {err}"))?;
        } else {
            fs::copy(src, &dest).map_err(|err| format!("粘贴失败: {err}"))?;
        }
        Ok(dest)
    }

    /// Duplicates `src` directly inside its parent folder (macOS / Winc style).
    pub fn sidebar_duplicate(&mut self, src: &Path) -> Result<PathBuf, String> {
        let parent = src
            .parent()
            .ok_or_else(|| "无法确定所在目录".to_owned())?
            .to_path_buf();
        let copied = if self.is_global_path(src) {
            self.global_dir
                .copy_entry(src, &parent)
                .map_err(|err| format!("创建副本失败: {err}"))?
        } else {
            let Some(ws) = &self.workspace else {
                return Err("未打开工作区".to_owned());
            };
            ws.copy_entry(src, &parent)
                .map_err(|err| format!("创建副本失败: {err}"))?
        };
        self.refresh_file_tree();
        if self.is_config_toml_path(&copied) {
            self.refresh_config_meta();
        }
        if self.is_plugin_related_path(&copied) {
            self.reload_plugins();
        }
        self.tree_expanded.insert(parent);
        self.set_single_tree_selection(copied.clone());
        self.status_message = Some(format!(
            "已创建副本: {}",
            copied
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ));
        Ok(copied)
    }

    /// Moves `src` into `dest_dir` (used by single-item drag-and-drop).
    pub fn sidebar_move(&mut self, src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
        let moved = self.sidebar_move_many(&[src.to_path_buf()], dest_dir)?;
        Ok(moved.into_iter().next().unwrap_or_else(|| src.to_path_buf()))
    }

    /// Moves one or more entries into `dest_dir` (used by multi-select drag-and-drop and Cut+Paste).
    pub fn sidebar_move_many(
        &mut self,
        srcs: &[PathBuf],
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let pruned = prune_nested_paths(srcs);
        if pruned.is_empty() {
            return Ok(Vec::new());
        }
        let mut moved_pairs = Vec::new();
        let mut any_plugin = false;
        let mut any_cfg = false;
        for src in &pruned {
            let dest = self.move_managed_entry(src, dest_dir)?;
            if dest != *src {
                any_plugin |= self.is_plugin_related_path(src) || self.is_plugin_related_path(&dest);
                any_cfg |= self.is_config_toml_path(src) || self.is_config_toml_path(&dest);
                self.remap_open_paths(src, &dest);
                moved_pairs.push(dest);
            }
        }
        if moved_pairs.is_empty() {
            return Ok(Vec::new());
        }
        self.refresh_file_tree();
        if any_cfg {
            self.refresh_config_meta();
        }
        if any_plugin {
            self.reload_plugins();
        }
        self.tree_expanded.insert(dest_dir.to_path_buf());
        self.tree_selection = moved_pairs.iter().cloned().collect();
        self.tree_selected = moved_pairs.last().cloned();
        let summary = if moved_pairs.len() == 1 {
            moved_pairs[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            format!("{} 个项目", moved_pairs.len())
        };
        self.status_message = Some(format!("已移动: {summary}"));
        Ok(moved_pairs)
    }

    /// Deletes one or more targets from disk, closes any open tabs under them, and refreshes the tree.
    pub fn sidebar_delete_many(&mut self, targets: &[PathBuf]) -> Result<(), String> {
        let pruned = prune_nested_paths(targets);
        if pruned.is_empty() {
            return Ok(());
        }
        let mut any_plugin = false;
        let mut any_cfg = false;
        let mut deleted_count = 0usize;
        let all_symlinks = pruned.iter().all(|p| is_path_symlink(p));
        for target in &pruned {
            if self.is_global_path(target) {
                self.global_dir
                    .delete_entry(target)
                    .map_err(|err| format!("删除失败: {err}"))?;
            } else {
                let Some(ws) = &self.workspace else {
                    return Err("未打开工作区".to_owned());
                };
                ws.delete_entry(target)
                    .map_err(|err| format!("删除失败: {err}"))?;
            }
            self.close_tabs_under(target);
            self.ai
                .corrupt_chat_paths
                .retain(|p| p != target && !p.starts_with(target));
            // Cancel and prune any parked background AI session whose `.chat` file was deleted.
            let mut removed_bg_reqs = Vec::new();
            self.ai.background_sessions.retain(|bg| {
                let matches = bg
                    .active_chat_path
                    .as_deref()
                    .is_some_and(|p| p == target || p.starts_with(target));
                if matches {
                    removed_bg_reqs.push(bg.request_id);
                    false
                } else {
                    true
                }
            });
            for req_id in removed_bg_reqs {
                self.backend.cancel_ai_chat_request(req_id);
                if self
                    .ai
                    .pending_write_approval
                    .as_ref()
                    .is_some_and(|p| p.request_id == req_id)
                {
                    self.resolve_ai_write_approval(
                        crate::ai_tools::AiWriteApprovalDecision::Deny,
                    );
                }
            }
            // Keep right-sidebar / shared `self.ai` in sync if the deleted path covers the
            // active `.chat` session (prevents resurrecting the deleted file on next send).
            if self
                .ai
                .active_chat_path
                .as_deref()
                .is_some_and(|p| p == target || p.starts_with(target))
            {
                let active_req_id = self.ai.request_id;
                self.backend.cancel_ai_chat_request(active_req_id);
                if self
                    .ai
                    .pending_write_approval
                    .as_ref()
                    .is_some_and(|p| p.request_id == active_req_id)
                {
                    self.resolve_ai_write_approval(
                        crate::ai_tools::AiWriteApprovalDecision::Deny,
                    );
                }
                self.ai.global_write_approved_for_session = false;
                self.ai.external_read_approved_for_session = false;
                self.ai.active_chat_path = None;
                self.ai.active_session_id = None;
                self.bump_ai_session_gen();
                self.ai.messages.clear();
                self.ai.attached_context = None;
                self.ai.attached_mentions.clear();
        self.ai.pending_images.clear();
                self.ai.queued_prompts.clear();
                self.ai.last_error = None;
                self.ai.plugin_draft = None;
                self.ai.sending = false;
                self.ai.thinking_started_at = None;
                self.ai.last_usage_tokens = None;
                self.ai.last_usage_msg_count = 0;
                self.next_ai_request_id();
            }
            let removed_sids: Vec<i64> = self
                .ai
                .session_paths
                .iter()
                .filter(|(_, p)| p.as_path() == target || p.starts_with(target))
                .map(|(&sid, _)| sid)
                .collect();
            for sid in removed_sids {
                self.ai.session_paths.remove(&sid);
                self.ai.sessions.retain(|s| s.id != sid);
            }
            self.ai
                .chat_files
                .retain(|cf| cf.path.as_path() != target && !cf.path.starts_with(target));
            if let Some(clip) = &mut self.file_clipboard {
                clip.paths
                    .retain(|p| p != target && !p.starts_with(target));
                if clip.paths.is_empty() {
                    self.file_clipboard = None;
                }
            }
            if self
                .tree_selected
                .as_ref()
                .is_some_and(|p| p == target || p.starts_with(target))
            {
                self.tree_selected = None;
            }
            self.tree_selection
                .retain(|p| p != target && !p.starts_with(target));
            self.tree_expanded
                .retain(|p| p != target && !p.starts_with(target));
            self.pinned_tree_expanded
                .retain(|p| p != target && !p.starts_with(target));
            any_plugin |= self.is_plugin_related_path(target);
            any_cfg |= self.is_config_toml_path(target);
            deleted_count += 1;
        }
        self.refresh_file_tree();
        if any_cfg {
            self.refresh_config_meta();
        }
        if any_plugin {
            self.reload_plugins();
        }
        let summary = if deleted_count == 1 {
            pruned[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            format!("{deleted_count} 个项目")
        };
        self.status_message = Some(if all_symlinks {
            format!("已移除软链接（保留全局源文件）: {summary}")
        } else {
            format!("已删除: {summary}")
        });
        Ok(())
    }

    /// Deletes a single target from disk.
    pub fn sidebar_delete(&mut self, target: &Path) -> Result<(), String> {
        self.sidebar_delete_many(&[target.to_path_buf()])
    }

    fn set_single_tree_selection(&mut self, path: PathBuf) {
        self.tree_selection.clear();
        self.tree_selection.insert(path.clone());
        self.tree_selected = Some(path);
    }

    /// Handles files/folders dropped onto the window from the OS file manager.
    pub fn handle_external_dropped_files(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        if self.workspace.is_none() {
            if let Some(dir) = paths.iter().find(|p| p.is_dir()) {
                if let Err(err) = self.open_workspace(dir.clone()) {
                    self.status_message = Some(err);
                }
            } else if let Some(parent) = paths[0].parent().filter(|p| p.is_dir())
                && let Err(err) = self.open_workspace(parent.to_path_buf())
            {
                self.status_message = Some(err);
            }
            return;
        }
        let Some(ws_root) = self.workspace.as_ref().map(|ws| ws.root.clone()) else {
            return;
        };
        let on_plugins_tab = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == TabKind::Plugins);
        let mut opened_any = false;
        let mut reloaded_plugins = false;
        for path in paths {
            if path.is_dir() {
                continue;
            }
            let is_js = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("js"));
            if on_plugins_tab && is_js {
                self.import_plugin_file(path);
                reloaded_plugins = true;
                continue;
            }
            if path.starts_with(&ws_root) {
                self.open_path(path.clone());
                if self.is_plugin_js_path(path) {
                    reloaded_plugins = true;
                }
                opened_any = true;
            } else if let Some(ws) = &self.workspace {
                let is_http = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("http"));
                let dest_dir = if is_http {
                    ws.repeater_dir()
                } else {
                    ws.root.clone()
                };
                if let Some(name) = path.file_name() {
                    let mut dest = dest_dir.join(name);
                    if dest.exists() {
                        let stem = path
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_owned());
                        let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
                        for idx in 1u32..=1000 {
                            let candidate = match &ext {
                                Some(e) => dest_dir.join(format!("{stem}-{idx}.{e}")),
                                None => dest_dir.join(format!("{stem}-{idx}")),
                            };
                            if !candidate.exists() {
                                dest = candidate;
                                break;
                            }
                        }
                    }
                    if fs::copy(path, &dest).is_ok() {
                        self.refresh_file_tree();
                        self.tree_expanded.insert(dest_dir);
                        self.open_path(dest);
                        opened_any = true;
                    }
                }
            }
        }
        if reloaded_plugins && !on_plugins_tab {
            self.reload_plugins();
        }
        if opened_any {
            self.status_message = Some("已打开拖入文件".to_owned());
        }
    }

    fn remap_open_paths(&mut self, old_base: &Path, new_base: &Path) {
        let remap = |p: &Path| -> Option<PathBuf> {
            if p == old_base {
                Some(new_base.to_path_buf())
            } else if let Ok(rel) = p.strip_prefix(old_base) {
                Some(new_base.join(rel))
            } else {
                None
            }
        };

        let mut pins_changed = false;
        for item in &mut self.tree_pinned {
            if let Some(next) = remap(&item.path) {
                item.path = next;
                pins_changed = true;
            }
        }
        if pins_changed {
            self.persist_sidebar_pins();
        }
        let old_pinned_exp = std::mem::take(&mut self.pinned_tree_expanded);
        for p in old_pinned_exp {
            self.pinned_tree_expanded
                .insert(remap(&p).unwrap_or(p));
        }

        let mut updated_titles: HashMap<TabKind, String> = HashMap::new();
        for (&id, file) in &mut self.files {
            if let Some(next) = remap(&file.path) {
                file.path = next.clone();
                if let Some(name) = next.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    updated_titles.insert(TabKind::File(id), name);
                }
            }
        }
        for (&id, rep) in &mut self.repeaters {
            if let Some(path) = rep.path.as_deref()
                && let Some(next) = remap(path)
            {
                rep.path = Some(next.clone());
                if let Some(name) = next.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    updated_titles.insert(TabKind::Repeater(id), name);
                }
            }
        }
        for (&id, plugin_tab) in &mut self.plugin_tabs {
            if let Some(next_bundle) = remap(&plugin_tab.bundle_dir) {
                plugin_tab.bundle_dir = next_bundle.clone();
                if let Some(next_entry) = remap(&plugin_tab.entry_path) {
                    plugin_tab.entry_path = next_entry;
                }
                if let Some(name) = next_bundle
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                {
                    updated_titles.insert(TabKind::Plugin(id), name);
                }
            }
        }
        for (&id, db) in &mut self.databases {
            if let Some(next) = remap(&db.path) {
                db.path = next.clone();
                if let Some(name) = next.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    updated_titles.insert(TabKind::Database(id), name);
                }
            }
        }
        let ws_site_dir_for_remap = self.workspace.as_ref().map(|ws| ws.site_dir());
        for (&id, st) in &mut self.site_tabs {
            if let Some(next) = remap(&st.path) {
                st.path = next.clone();
                let title = ws_site_dir_for_remap
                    .as_deref()
                    .map(|sd| site_tab_title(sd, &next))
                    .unwrap_or_else(|| file_label(&next));
                updated_titles.insert(TabKind::SiteNode(id), title);
            }
        }
        for (&id, slot) in &mut self.ai_chat_tabs {
            if let Some(old_p) = slot.as_deref()
                && let Some(next) = remap(old_p)
            {
                *slot = Some(next.clone());
                updated_titles.insert(TabKind::AiChat(id), title_from_chat_path(&next));
            }
        }
        if let Some(active_chat) = self.ai.active_chat_path.as_deref()
            && let Some(next) = remap(active_chat)
        {
            self.ai.active_session_id = Some(chat_path_session_id(&next));
            self.ai.active_chat_path = Some(next);
        }
        for bg in &mut self.ai.background_sessions {
            if let Some(old_p) = bg.active_chat_path.as_deref()
                && let Some(next) = remap(old_p)
            {
                bg.active_session_id = Some(chat_path_session_id(&next));
                bg.active_chat_path = Some(next);
            }
        }
        let mut next_session_paths = HashMap::with_capacity(self.ai.session_paths.len());
        let mut remapped_sids: HashMap<i64, (i64, String)> = HashMap::new();
        for (old_sid, old_p) in self.ai.session_paths.drain() {
            if let Some(next) = remap(&old_p) {
                let new_sid = chat_path_session_id(&next);
                let new_title = title_from_chat_path(&next);
                remapped_sids.insert(old_sid, (new_sid, new_title));
                next_session_paths.insert(new_sid, next);
            } else {
                next_session_paths.insert(old_sid, old_p);
            }
        }
        self.ai.session_paths = next_session_paths;
        for cf in &mut self.ai.chat_files {
            if let Some(next) = remap(&cf.path) {
                cf.title = title_from_chat_path(&next);
                cf.path = next;
            }
        }
        for sess in &mut self.ai.sessions {
            if let Some((new_sid, new_title)) = remapped_sids.get(&sess.id) {
                sess.id = *new_sid;
                sess.title = new_title.clone();
            }
        }
        for tab in &mut self.tabs {
            if let Some(new_title) = updated_titles.remove(&tab.kind)
                && !tab.custom_title
            {
                tab.title = new_title;
            }
        }
        let next_expanded: BTreeSet<PathBuf> = self
            .tree_expanded
            .iter()
            .map(|p| remap(p).unwrap_or_else(|| p.clone()))
            .collect();
        self.tree_expanded = next_expanded;
        let next_selection: BTreeSet<PathBuf> = self
            .tree_selection
            .iter()
            .map(|p| remap(p).unwrap_or_else(|| p.clone()))
            .collect();
        self.tree_selection = next_selection;
        if let Some(clip) = &mut self.file_clipboard {
            for p in &mut clip.paths {
                if let Some(next) = remap(p) {
                    *p = next;
                }
            }
        }
    }

    fn close_tabs_under(&mut self, target: &Path) {
        let to_close: Vec<u64> = self
            .tabs
            .iter()
            .filter_map(|tab| match tab.kind {
                TabKind::File(fid) => self
                    .files
                    .get(&fid)
                    .filter(|f| f.path == target || f.path.starts_with(target))
                    .map(|_| tab.id),
                TabKind::Plugin(pid) => self
                    .plugin_tabs
                    .get(&pid)
                    .filter(|p| p.bundle_dir == target || p.bundle_dir.starts_with(target))
                    .map(|_| tab.id),
                TabKind::Repeater(rid) => self
                    .repeaters
                    .get(&rid)
                    .and_then(|r| r.path.as_deref())
                    .filter(|p| *p == target || p.starts_with(target))
                    .map(|_| tab.id),
                TabKind::Database(did) => self
                    .databases
                    .get(&did)
                    .filter(|d| d.path == target || d.path.starts_with(target))
                    .map(|_| tab.id),
                TabKind::SiteNode(sid) => self
                    .site_tabs
                    .get(&sid)
                    .filter(|s| s.path == target || s.path.starts_with(target))
                    .map(|_| tab.id),
                TabKind::AiChat(cid) => self
                    .ai_chat_tabs
                    .get(&cid)
                    .and_then(|p| p.as_deref())
                    .filter(|p| *p == target || p.starts_with(target))
                    .map(|_| tab.id),
                _ => None,
            })
            .collect();
        for id in to_close {
            self.force_close_tab(id);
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

    /// Focuses or creates the singleton `history.flow` tab.
    pub fn open_history_tab(&mut self) {
        if let Some(tab) = self.tabs.iter().find(|t| t.kind == TabKind::History) {
            self.active_tab_id = Some(tab.id);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs
            .push(TabEntry::new(id, TabKind::History, "history.flow".to_owned(), false));
        self.active_tab_id = Some(id);
    }

    /// Focuses or creates the singleton `stream.proxy` tab.
    pub fn open_proxy_tab(&mut self) {
        self.refresh_stream_proxy_template();
        if let Some(tab) = self.tabs.iter().find(|t| t.kind == TabKind::Proxy) {
            self.active_tab_id = Some(tab.id);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs
            .push(TabEntry::new(id, TabKind::Proxy, "stream.proxy".to_owned(), false));
        self.active_tab_id = Some(id);
    }

    /// Focuses or creates the singleton `console.browser` interactive CDP Browser Console tab.
    pub fn open_browser_console_tab(&mut self) {
        self.refresh_browser_console_file();
        self.browser_console.focus_js_input = true;
        if let Some(tab) = self.tabs.iter().find(|t| t.kind == TabKind::BrowserConsole) {
            self.active_tab_id = Some(tab.id);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs.push(TabEntry::new(
            id,
            TabKind::BrowserConsole,
            "console.browser".to_owned(),
            false,
        ));
        self.active_tab_id = Some(id);
    }

    /// Opens `console.browser` with the `pre_request_js` signing script editor expanded.
    pub fn open_browser_console_pre_script(&mut self) {
        self.open_browser_console_tab();
        self.browser_console.pre_request_expanded = true;
    }

    /// Reloads `.floatsuite/console.browser` snippets & `pre_request_js` into `self.browser_console`.
    pub fn refresh_browser_console_file(&mut self) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let cfg = ws.read_console_browser_config();
        if !cfg.cdp_url.trim().is_empty() {
            self.browser_console.cdp_url_input = cfg.cdp_url;
        }
        self.browser_console.pre_request_enabled = cfg.pre_request_enabled;
        if !cfg.pre_request_js.trim().is_empty() {
            self.browser_console.pre_request_js = cfg.pre_request_js;
        }
        if !cfg.snippets.is_empty() {
            self.browser_console.snippets = cfg.snippets;
        }
    }

    /// Persists current `console.browser` settings (`cdp_url`, `pre_request_js`, `snippets`) back
    /// to `<workspace>/.floatsuite/console.browser`.
    pub fn save_browser_console_file(&mut self) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let cfg = floatsuite_core::workspace::BrowserConsoleWorkspaceFile {
            cdp_url: self.browser_console.cdp_url_input.trim().to_owned(),
            pre_request_enabled: self.browser_console.pre_request_enabled,
            pre_request_js: self.browser_console.pre_request_js.clone(),
            snippets: self.browser_console.snippets.clone(),
        };
        if let Err(err) = ws.save_console_browser_config(&cfg) {
            self.browser_console.last_error = Some(format!("保存 console.browser 失败: {err}"));
        }
    }

    /// Connects `console.browser` to an explicit or auto-launched CDP HTTP endpoint.
    pub fn browser_console_connect_cdp(
        &mut self,
        cdp_http_url: String,
        engine_label: String,
        managed_moli: bool,
    ) {
        let trimmed = cdp_http_url.trim().trim_end_matches('/').to_owned();
        if trimmed.is_empty() {
            self.browser_console.last_error = Some("请输入有效的 CDP 地址（如 http://127.0.0.1:9222）".to_owned());
            return;
        }
        self.browser_console.connecting = true;
        self.browser_console.last_error = None;
        self.browser_console.engine_label = engine_label.clone();
        self.browser_console.cdp_url_input = trimmed.clone();
        self.backend
            .connect_browser_console(trimmed, engine_label, managed_moli);
    }

    /// Launches a FloatSuite-managed headless `moli serve` CDP daemon wired to the local proxy.
    pub fn browser_console_start_moli(&mut self) {
        let eff = self.effective_config();
        if self.browser.detected.is_empty() && !self.browser.scanning {
            self.browser.detected = floatsuite_core::browser::detect_installed_browsers(
                &eff.browser,
                &self.global_dir.root,
            );
            self.sync_plugin_browser_config();
        }
        let Some(moli) = self
            .browser
            .detected
            .iter()
            .find(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli)
            .cloned()
        else {
            self.browser_console.last_error = Some(
                "尚未安装 Moli 无头引擎；请直接点击「启动 Chrome」进行可视化抓包，或前往「设置 → 浏览器」按需下载 Moli".to_owned(),
            );
            return;
        };
        let proxy_addr = if self.proxy.running || self.backend.is_proxy_active() {
            self.proxy
                .bound_addr
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    let s = self.proxy.listen_addr_input.trim();
                    (!s.is_empty()).then(|| s.to_owned())
                })
        } else {
            None
        };
        self.browser_console.connecting = true;
        self.browser_console.last_error = None;
        self.browser_console.engine_label = "Moli 无头引擎 (CDP)".to_owned();
        self.backend
            .start_managed_moli_console(moli.path, proxy_addr);
    }

    /// Disconnects the active `console.browser` session (and stops managed `moli serve` if running).
    pub fn browser_console_disconnect(&mut self) {
        if self.browser_console.managed_moli {
            self.backend.stop_managed_moli_console();
        }
        self.browser_console.connected = false;
        self.browser_console.connecting = false;
        self.browser_console.managed_moli = false;
        self.browser_console.cdp_http_url.clear();
        self.browser_console.browser_product.clear();
        self.browser_console.targets.clear();
        self.browser_console.selected_target_id = None;
        self.browser_console.last_error = None;
        self.browser_console.completion_cache.clear();
        self.browser_console.completion_inflight = None;
        self.sync_plugin_browser_config();
    }

    /// Refreshes the open browser tabs from the connected CDP endpoint.
    pub fn browser_console_refresh_targets(&mut self) {
        if !self.browser_console.connected || self.browser_console.cdp_http_url.is_empty() {
            return;
        }
        self.backend.refresh_browser_console_targets(
            self.browser_console.cdp_http_url.clone(),
            self.browser_console.selected_target_id.clone(),
        );
    }

    /// Selects a browser page/tab target as the active execution context for Console/Repeater/Fuzzer/Agent.
    pub fn browser_console_select_target(&mut self, target_id: String) {
        if let Some(t) = self.browser_console.targets.iter().find(|t| t.id == target_id) {
            self.browser_console.selected_target_id = Some(t.id.clone());
            self.browser_console.nav_url_input = t.url.clone();
            self.sync_plugin_browser_config();
            self.browser_console_request_completions(String::new());
        }
    }

    /// Requests live V8 property completions for `receiver` (or `globalThis` when empty) in the
    /// currently selected browser tab if not already cached or in flight.
    pub fn browser_console_request_completions(&mut self, receiver: String) {
        if !self.browser_console.connected {
            return;
        }
        let Some(target) = self.browser_console.selected_target() else {
            return;
        };
        if target.ws_debugger_url.trim().is_empty() {
            return;
        }
        let key = (target.id.clone(), receiver.clone());
        if self.browser_console.completion_cache.contains_key(&key)
            || self.browser_console.completion_inflight.as_ref() == Some(&key)
        {
            return;
        }
        let target_id = target.id.clone();
        let ws_url = target.ws_debugger_url.clone();
        self.browser_console.completion_inflight = Some(key);
        self.backend
            .complete_browser_console_properties(target_id, ws_url, receiver);
    }

    /// Opens a new browser tab on the connected CDP endpoint.
    pub fn browser_console_new_tab(&mut self, url: Option<String>) {
        if !self.browser_console.connected || self.browser_console.cdp_http_url.is_empty() {
            self.browser_console.last_error = Some("请先启动本机浏览器或连接 CDP".to_owned());
            return;
        }
        self.backend
            .create_browser_console_tab(self.browser_console.cdp_http_url.clone(), url);
    }

    /// Navigates the active browser tab (or opens a new tab if none exists) to `url`.
    pub fn browser_console_navigate(&mut self, url: String) {
        let trimmed = url.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        if !self.browser_console.connected || self.browser_console.cdp_http_url.is_empty() {
            self.browser_console.last_error = Some("请先启动本机浏览器或连接 CDP".to_owned());
            return;
        }
        let ws = self
            .browser_console
            .selected_target()
            .filter(|t| !t.ws_debugger_url.trim().is_empty())
            .map(|t| t.ws_debugger_url.clone());
        self.browser_console.nav_busy = true;
        self.browser_console.last_error = None;
        self.backend.navigate_browser_console(
            self.browser_console.cdp_http_url.clone(),
            ws,
            trimmed,
        );
    }

    /// Evaluates JavaScript in the currently selected browser tab.
    pub fn browser_console_eval(
        &mut self,
        code: String,
        source: crate::backend::BrowserConsoleSource,
        source_label: String,
    ) {
        let trimmed = code.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        if source == crate::backend::BrowserConsoleSource::Manual
            && matches!(trimmed.as_str(), "clear()" | "clear();" | "clear")
        {
            self.browser_console.entries.clear();
            self.browser_console.expanded_entries.clear();
            self.browser_console.focus_js_input = true;
            return;
        }
        let Some((_cdp, ws_url, target_title)) = self.browser_console_active_ws_and_title() else {
            self.browser_console.last_error = Some(
                "尚未连接可用浏览器标签页：请先在顶部点击「启动浏览器」或连接 CDP 端口".to_owned(),
            );
            return;
        };
        if source == crate::backend::BrowserConsoleSource::Manual {
            if self.browser_console.js_history.last().map(String::as_str) != Some(trimmed.as_str())
            {
                self.browser_console.js_history.push(trimmed.clone());
                if self.browser_console.js_history.len() > 100 {
                    self.browser_console.js_history.remove(0);
                }
            }
            self.browser_console.js_history_idx = None;
            self.browser_console.eval_busy = true;
        }
        self.browser_console.last_error = None;
        self.backend
            .eval_in_browser_console(ws_url, trimmed, source, source_label, target_title);
    }

    /// Appends one entry to the `console.browser` live stream (capped at 400 recent items).
    pub fn browser_console_push_entry(&mut self, mut entry: crate::backend::BrowserConsoleEntry) {
        entry.id = self.browser_console.next_entry_id;
        self.browser_console.next_entry_id = self.browser_console.next_entry_id.saturating_add(1);
        self.browser_console.entries.push(entry);
        self.browser_console.auto_scroll_bottom = true;
        if self.browser_console.entries.len() > 400 {
            let drain = self.browser_console.entries.len() - 400;
            self.browser_console.entries.drain(0..drain);
        }
    }

    /// Resolves which connected browser tab should execute a request targeting `req_origin`.
    pub fn resolve_browser_target_for_origin(
        &self,
        selection: &BrowserTargetSelection,
        req_origin: Option<&str>,
    ) -> ResolvedBrowserTarget {
        resolve_browser_target_in_list(
            self.browser_console.connected && !self.browser_console.cdp_http_url.is_empty(),
            &self.browser_console.targets,
            self.browser_console.selected_target_id.as_deref(),
            selection,
            req_origin,
        )
    }

    /// Returns `(cdp_http_url, ws_debugger_url, target_title)` resolved for `selection` + `req_origin`.
    pub fn browser_console_ws_for_origin(
        &self,
        selection: &BrowserTargetSelection,
        req_origin: Option<&str>,
    ) -> Option<(String, String, String)> {
        let resolved = self.resolve_browser_target_for_origin(selection, req_origin);
        let target = resolved.target?;
        let title = if !target.title.trim().is_empty() {
            target.title
        } else if !target.url.trim().is_empty() {
            target.url
        } else {
            target.id
        };
        Some((
            self.browser_console.cdp_http_url.clone(),
            target.ws_debugger_url,
            title,
        ))
    }

    /// Returns the active `(cdp_http_url, ws_debugger_url, target_title)` if connected.
    pub fn browser_console_active_ws_and_title(&self) -> Option<(String, String, String)> {
        if !self.browser_console.connected || self.browser_console.cdp_http_url.is_empty() {
            return None;
        }
        let target = self.browser_console.selected_target()?;
        if target.ws_debugger_url.trim().is_empty() {
            return None;
        }
        let ws = target.ws_debugger_url.clone();
        let title = if !target.title.trim().is_empty() {
            target.title.clone()
        } else if !target.url.trim().is_empty() {
            target.url.clone()
        } else {
            target.id.clone()
        };
        Some((self.browser_console.cdp_http_url.clone(), ws, title))
    }

    /// Returns the workspace `pre_request_js` when enabled and non-empty.
    pub fn browser_console_effective_pre_script(&self) -> Option<String> {
        if self.browser_console.pre_request_enabled
            && !self.browser_console.pre_request_js.trim().is_empty()
        {
            Some(self.browser_console.pre_request_js.clone())
        } else {
            None
        }
    }

    /// Classifies `path` if it belongs to the renderable directory registry
    /// (`~/.floatsuite/config`, workspace/global `plugins`, or any `*.plugin/` bundle).
    pub fn renderable_dir_kind(&self, path: &Path) -> Option<RenderableDirKind> {
        let plugins_dir = self.workspace.as_ref().map(|ws| ws.plugins_dir());
        let chat_dir = self.workspace.as_ref().map(|ws| ws.chat_dir());
        let site_dir = self
            .workspace
            .as_ref()
            .map(|ws| ws.site_dir())
            .filter(|sd| path == sd.as_path() || path.is_dir());
        let global_config_dir = self.global_dir.config_dir();
        let global_plugins_dir = self.global_dir.plugins_dir();
        resolve_renderable_dir(
            path,
            plugins_dir.as_deref(),
            chat_dir.as_deref(),
            site_dir.as_deref(),
            Some(global_config_dir.as_path()),
            Some(global_plugins_dir.as_path()),
        )
    }

    /// Opens a path from the sidebar tree (`~/.floatsuite/config` -> Settings,
    /// `plugins` -> Plugins overview, `*.plugin/` -> Plugin Render,
    /// Opens a link clicked inside a Markdown preview tab: `http(s)://` URLs launch in the OS
    /// browser; relative local paths resolve against the Markdown file's directory (falling back
    /// to the workspace root) and open directly inside FloatSuite.
    pub fn open_markdown_link(&mut self, source_file: &Path, href: &str) {
        let trimmed = href.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let launch_os_browser = self.temp_config_dir.is_none();
            self.backend
                .open_url_in_browser(trimmed.to_owned(), launch_os_browser);
            return;
        }
        let without_frag = trimmed.split('#').next().unwrap_or(trimmed).trim();
        if without_frag.is_empty() {
            return;
        }
        let cleaned = without_frag.trim_end_matches('/');
        let mut candidates = Vec::new();
        if let Some(parent) = source_file.parent() {
            candidates.push(parent.join(cleaned));
        }
        if let Some(ws) = &self.workspace {
            candidates.push(ws.root.join(cleaned));
        }
        for cand in candidates {
            let resolved = std::fs::canonicalize(&cand).unwrap_or(cand);
            if resolved.is_file() {
                self.open_path(resolved);
                return;
            }
            if resolved.is_dir() {
                if self.renderable_dir_kind(&resolved).is_some() {
                    self.open_path(resolved);
                } else {
                    self.tree_expanded.insert(resolved.clone());
                    self.tree_selected = Some(resolved.clone());
                    self.status_message = Some(format!("已在侧栏定位目录 {cleaned}"));
                }
                return;
            }
        }
        self.status_message = Some(format!("未找到链接目标：{trimmed}"));
    }

    /// `.floatsuite/history.flow` -> History, `.floatsuite/stream.proxy` or `.proxy` -> Proxy
    /// stream, `.db`/`.sqlite` -> SQLite viewer, `.http` -> Repeater, other files -> File / TOML
    /// visual editor).
    pub fn open_path(&mut self, path: PathBuf) {
        if let Some(kind) = self.renderable_dir_kind(&path) {
            self.tree_selected = Some(path.clone());
            match kind {
                RenderableDirKind::Config => self.open_settings_tab(self.settings_section),
                RenderableDirKind::PluginsRoot => self.open_plugins_tab(),
                RenderableDirKind::PluginBundle => self.open_plugin_bundle_tab(path),
                RenderableDirKind::ChatRoot => self.open_latest_ai_chat_tab(),
                RenderableDirKind::SiteRoot | RenderableDirKind::SiteNode => {
                    self.open_site_node_tab(path);
                }
            }
            return;
        }
        if self
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.history_db_path() == path)
        {
            self.tree_selected = Some(path);
            self.open_history_tab();
            return;
        }
        let is_proxy = self
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.stream_proxy_path() == path)
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("proxy"));
        if is_proxy {
            self.tree_selected = Some(path);
            self.open_proxy_tab();
            return;
        }
        let is_browser_console = self
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.console_browser_path() == path)
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("browser"));
        if is_browser_console {
            self.tree_selected = Some(path);
            self.open_browser_console_tab();
            return;
        }
        if Self::is_sqlite_file_path(&path) {
            self.open_database_tab(path);
            return;
        }
        let is_http = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
        if is_http {
            self.open_repeater_file(path);
        } else if is_chat_file(&path) {
            self.open_ai_chat_tab(Some(path));
        } else {
            self.open_file_tab(path);
        }
    }

    /// Opens `~/.floatsuite/agents/AGENTS.md` in a Markdown tab so the user can edit AI assistant rules.
    pub fn open_agents_md(&mut self) {
        let path = self.global_dir.agents_md_path();
        self.open_file_tab(path);
    }

    /// Opens `~/.floatsuite/agents/mcp.json` in a JSON tab so the user can configure MCP servers.
    pub fn open_agents_mcp_json(&mut self) {
        let path = self.global_dir.agents_mcp_path();
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(
                &path,
                floatsuite_core::agent_resources::DEFAULT_MCP_JSON,
            );
        }
        self.open_file_tab(path);
    }

    /// Reveals `~/.floatsuite/agents/skills/` in the OS file manager so the user can drop in
    /// Agent Skills (`<name>/SKILL.md`).
    pub fn open_agents_skills_dir(&mut self) {
        let dir = self.global_dir.agents_skills_dir();
        let _ = fs::create_dir_all(&dir);
        self.reveal_in_file_manager(dir);
    }

    /// Scans global `~/.floatsuite/agents/skills/` (plus trusted workspace `.floatsuite/skills/`
    /// and `.agents/skills/`) and refreshes `self.ai.loaded_skills`.
    pub fn refresh_loaded_skills(&mut self) {
        let ws_root = self.workspace.as_ref().map(|w| w.root.as_path());
        let res = floatsuite_core::agent_resources::load_skills(
            &self.global_dir.agents_skills_dir(),
            ws_root,
            self.workspace_trusted,
        );
        self.ai.loaded_skills = res.skills;
    }

    /// Asynchronously syncs configured MCP servers from `~/.floatsuite/agents/mcp.json`
    /// (plus trusted `<workspace>/.floatsuite/mcp.json`) and emits `BackendEvent::McpStatusUpdated`.
    pub fn refresh_mcp_servers(&mut self) {
        self.backend.refresh_mcp_servers_async(
            self.global_dir.root.clone(),
            self.workspace.as_ref().map(|w| w.root.clone()),
            self.workspace_trusted,
        );
    }

    /// Reads the live system prompt from `~/.floatsuite/agents/AGENTS.md`, automatically appends
    /// Pi-aligned project `AGENTS.md` / `CLAUDE.md` files (gated on `workspace_trusted`),
    /// `<available_skills>` from `~/.floatsuite/agents/skills/` (+ trusted project skills), and
    /// active MCP server summaries, then caches the estimated system token count.
    pub fn active_ai_system_prompt(&mut self) -> String {
        use floatsuite_core::agent_resources::{
            format_project_context_for_prompt, format_skills_for_prompt,
            load_project_context_files, load_skills,
        };

        let mut prompt = self.global_dir.read_agents_md();
        let global_agents_md = self.global_dir.agents_md_path();
        if self.workspace_trusted
            && let Some(ws) = &self.workspace
        {
            let ctx_files = load_project_context_files(&ws.root, &global_agents_md);
            let ctx_block = format_project_context_for_prompt(&ctx_files);
            if !ctx_block.is_empty() {
                prompt.push_str(&ctx_block);
            }
        }

        let ws_root = self.workspace.as_ref().map(|w| w.root.as_path());
        let skill_res = load_skills(
            &self.global_dir.agents_skills_dir(),
            ws_root,
            self.workspace_trusted,
        );
        self.ai.loaded_skills = skill_res.skills;
        let skills_block = format_skills_for_prompt(
            &self.ai.loaded_skills,
            &self.global_dir.root,
            ws_root,
        );
        if !skills_block.is_empty() {
            prompt.push_str(&skills_block);
        }

        let active_mcps: Vec<_> = self
            .ai
            .mcp_servers
            .iter()
            .filter(|s| s.enabled && s.connected && s.tool_count > 0)
            .collect();
        if !active_mcps.is_empty() {
            prompt.push_str("\n\n<mcp_servers>\n");
            for srv in active_mcps {
                prompt.push_str(&format!(
                    "  <server name=\"{}\" tools=\"{}\"",
                    srv.name, srv.tool_count
                ));
                if !srv.description.trim().is_empty() {
                    prompt.push_str(&format!(">{}</server>\n", srv.description.trim()));
                } else {
                    prompt.push_str(" />\n");
                }
            }
            prompt.push_str("</mcp_servers>");
        }

        match self.ai.permission_mode {
            crate::ai_tools::AiPermissionMode::ReadOnly => {
                prompt.push_str("\n\n<permission_mode>read_only: 当前为「仅可查看」模式，禁止调用 write_file / edit_file，仅执行读取、分析与建议。</permission_mode>");
            }
            crate::ai_tools::AiPermissionMode::WorkspaceWrite => {}
            crate::ai_tools::AiPermissionMode::FullAccess => {
                prompt.push_str("\n\n<permission_mode>full_access: 用户已显式开启「完全权限」模式，所有路径的读取、搜索与编辑写入均已放行且无需弹窗确认。</permission_mode>");
            }
        }

        self.ai.cached_system_tokens = estimate_tokens(&prompt);
        prompt
    }

    /// Returns `true` when any AI session (active or parked in background) is currently running
    /// an agent turn or compacting context.
    pub fn has_any_ai_busy(&self) -> bool {
        self.ai.sending
            || self.ai.compacting
            || self.ai.background_sessions.iter().any(|b| b.is_busy())
    }

    /// Returns `true` when the given main-area `TabKind::AiChat(tab_id)` owns a live running
    /// AI agent turn (either currently displayed in `self.ai` or parked in `background_sessions`).
    pub fn is_ai_chat_tab_busy(&self, tab_id: u64) -> bool {
        let tab_path = self.ai_chat_tabs.get(&tab_id).and_then(|p| p.as_deref());
        let tab_gen = self.ai_chat_tab_gens.get(&tab_id).copied();
        if self.ai.sending || self.ai.compacting {
            let path_match = tab_path.is_some()
                && self.ai.active_chat_path.as_deref() == tab_path;
            let gen_match = tab_gen == Some(self.ai.session_gen);
            if path_match || (tab_path.is_none() && gen_match) {
                return true;
            }
        }
        self.ai.background_sessions.iter().any(|bg| {
            if !bg.is_busy() {
                return false;
            }
            let path_match =
                tab_path.is_some() && bg.active_chat_path.as_deref() == tab_path;
            let gen_match = tab_gen == Some(bg.session_gen);
            path_match || (tab_path.is_none() && gen_match)
        })
    }

    fn find_parked_ai_session_by_path(&self, path: &Path) -> Option<usize> {
        let sid = chat_path_session_id(path);
        self.ai.background_sessions.iter().position(|bg| {
            bg.active_chat_path.as_deref() == Some(path) || bg.active_session_id == Some(sid)
        })
    }

    fn find_parked_ai_session_by_gen(&self, session_gen: u64) -> Option<usize> {
        self.ai
            .background_sessions
            .iter()
            .position(|bg| bg.session_gen == session_gen)
    }

    fn prune_idle_background_ai_sessions(&mut self) {
        let idle_count = self
            .ai
            .background_sessions
            .iter()
            .filter(|bg| !bg.is_busy() && !bg.has_pending_io())
            .count();
        if idle_count <= MAX_IDLE_BACKGROUND_AI_SESSIONS {
            return;
        }
        let mut to_drop = idle_count - MAX_IDLE_BACKGROUND_AI_SESSIONS;
        self.ai.background_sessions.retain(|bg| {
            if to_drop > 0 && !bg.is_busy() && !bg.has_pending_io() {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }

    /// Parks the currently active AI session into `self.ai.background_sessions` when it is
    /// actively running an agent turn / compaction or has an in-flight save, so switching tabs
    /// or opening another `.chat` file never kills or discards live agent activity.
    fn park_active_ai_session_if_busy(&mut self) {
        if !self.ai.sending
            && !self.ai.compacting
            && !self.ai.save_in_flight
            && !self.ai.save_pending
        {
            return;
        }
        if self.ai.messages.is_empty() && !self.ai.sending && !self.ai.compacting {
            return;
        }
        let active_gen = self.ai.session_gen;
        let active_path = self.ai.active_chat_path.clone();
        self.ai.background_sessions.retain(|bg| {
            bg.session_gen != active_gen
                && (active_path.is_none() || bg.active_chat_path != active_path)
        });
        let parked = ParkedAiSession {
            session_gen: self.ai.session_gen,
            request_id: self.ai.request_id,
            compact_request_id: self.ai.compact_request_id,
            active_session_id: self.ai.active_session_id,
            active_chat_path: self.ai.active_chat_path.clone(),
            messages: std::mem::take(&mut self.ai.messages),
            sending: self.ai.sending,
            compacting: self.ai.compacting,
            thinking_started_at: self.ai.thinking_started_at.take(),
            last_usage_tokens: self.ai.last_usage_tokens.take(),
            last_usage_msg_count: self.ai.last_usage_msg_count,
            queued_prompts: std::mem::take(&mut self.ai.queued_prompts),
            last_error: self.ai.last_error.take(),
            plugin_draft: self.ai.plugin_draft.take(),
            global_write_approved_for_session: self.ai.global_write_approved_for_session,
            external_read_approved_for_session: self.ai.external_read_approved_for_session,
            compact_earlier_expanded: self.ai.compact_earlier_expanded,
            compact_notice: self.ai.compact_notice.take(),
            hit_tool_round_limit: self.ai.hit_tool_round_limit,
            last_rounds_used: self.ai.last_rounds_used,
            truncated_by_length: self.ai.truncated_by_length,
            pending_after_compact: self.ai.pending_after_compact.take(),
            save_in_flight: self.ai.save_in_flight,
            save_pending: self.ai.save_pending,
            last_checkpoint_at: self.ai.last_checkpoint_at.take(),
        };
        self.ai.background_sessions.push(parked);
        self.ai.sending = false;
        self.ai.compacting = false;
        self.ai.save_in_flight = false;
        self.ai.save_pending = false;
        self.ai.global_write_approved_for_session = false;
        self.ai.external_read_approved_for_session = false;
        self.ai.last_usage_msg_count = 0;
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.prune_idle_background_ai_sessions();
    }

    /// Swaps a parked background AI session back into `self.ai` without cancelling it or
    /// reloading stale data from disk.
    fn restore_parked_ai_session(&mut self, idx: usize) {
        if idx >= self.ai.background_sessions.len() {
            return;
        }
        let parked = self.ai.background_sessions.remove(idx);
        self.park_active_ai_session_if_busy();
        self.ai.session_gen = parked.session_gen;
        self.ai.request_id = parked.request_id;
        self.ai.compact_request_id = parked.compact_request_id;
        self.ai.active_session_id = parked.active_session_id;
        self.ai.active_chat_path = parked.active_chat_path;
        self.ai.messages = parked.messages;
        self.ai.sending = parked.sending;
        self.ai.compacting = parked.compacting;
        self.ai.thinking_started_at = parked.thinking_started_at;
        self.ai.last_usage_tokens = parked.last_usage_tokens;
        self.ai.last_usage_msg_count = parked.last_usage_msg_count;
        self.ai.queued_prompts = parked.queued_prompts;
        self.ai.last_error = parked.last_error;
        self.ai.plugin_draft = parked.plugin_draft;
        self.ai.global_write_approved_for_session = parked.global_write_approved_for_session;
        self.ai.external_read_approved_for_session = parked.external_read_approved_for_session;
        self.ai.compact_earlier_expanded = parked.compact_earlier_expanded;
        self.ai.compact_notice = parked.compact_notice;
        self.ai.hit_tool_round_limit = parked.hit_tool_round_limit;
        self.ai.last_rounds_used = parked.last_rounds_used;
        self.ai.truncated_by_length = parked.truncated_by_length;
        self.ai.pending_after_compact = parked.pending_after_compact;
        self.ai.save_in_flight = parked.save_in_flight;
        self.ai.save_pending = parked.save_pending;
        self.ai.last_checkpoint_at = parked.last_checkpoint_at;
        self.ai.attached_context = None;
        self.ai.attached_mentions.clear();
        self.ai.pending_images.clear();
        self.ai.scroll_to_bottom_requested = true;
    }

    /// Opens or focuses the most recent / active AI Chat conversation in the main editor tab
    /// area (triggered when clicking `.floatsuite/chat` directly in the sidebar).
    pub fn open_latest_ai_chat_tab(&mut self) {
        // 1) If the currently active session is actively running, always focus/promote IT first
        //    so clicking `.floatsuite/chat` never switches away from a live agent turn.
        if self.ai.sending || self.ai.compacting {
            if let Some(p) = self.ai.active_chat_path.clone() {
                self.ai_panel_visible = false;
                self.open_ai_chat_tab(Some(p));
                return;
            }
            self.promote_ai_to_main_tab();
            return;
        }
        // 2) If a parked background session is actively running, bring it back to focus.
        if let Some(bg_idx) = self.ai.background_sessions.iter().position(|b| b.is_busy()) {
            let bg_path = self.ai.background_sessions[bg_idx].active_chat_path.clone();
            let bg_gen = self.ai.background_sessions[bg_idx].session_gen;
            self.restore_parked_ai_session(bg_idx);
            self.ai_panel_visible = false;
            if let Some(p) = bg_path {
                self.open_ai_chat_tab(Some(p));
                return;
            }
            if let Some((&tab_id, _)) = self
                .ai_chat_tab_gens
                .iter()
                .find(|(_, g)| **g == bg_gen)
            {
                self.activate_tab(tab_id);
                self.ai.focus_input_requested = true;
                return;
            }
            self.promote_ai_to_main_tab();
            return;
        }
        if let Some(p) = self.ai.active_chat_path.clone() {
            self.ai_panel_visible = false;
            self.open_ai_chat_tab(Some(p));
            return;
        }
        if !self.ai.messages.is_empty() {
            self.promote_ai_to_main_tab();
            return;
        }
        if let Some(latest) = self.ai.chat_files.first().map(|f| f.path.clone()) {
            self.ai_panel_visible = false;
            self.open_ai_chat_tab(Some(latest));
            return;
        }
        if let Some(&tab_id) = self.ai_chat_tabs.keys().next() {
            self.ai_panel_visible = false;
            self.activate_tab(tab_id);
            self.ai.focus_input_requested = true;
            return;
        }
        self.ai_panel_visible = false;
        self.open_ai_chat_tab(None);
    }

    /// Opens or focuses a main-area AI Chat tab (`TabKind::AiChat`) for `path` (`.floatsuite/chat/*.chat`),
    /// or starts a fresh main-area AI Chat tab when `path` is `None`.
    pub fn open_ai_chat_tab(&mut self, path: Option<PathBuf>) {
        if let Some(p) = &path {
            self.tree_selected = Some(p.clone());
            if let Some((&tab_id, _)) = self
                .ai_chat_tabs
                .iter()
                .find(|(_, opt)| opt.as_deref() == Some(p.as_path()))
            {
                self.activate_tab(tab_id);
                return;
            }
        }
        let title = path
            .as_deref()
            .map(title_from_chat_path)
            .unwrap_or_else(|| "AI 对话".to_owned());
        let id = self.alloc_tab_id();
        self.ai_chat_tabs.insert(id, path.clone());
        self.tabs
            .push(TabEntry::new(id, TabKind::AiChat(id), title, false));
        self.active_tab_id = Some(id);
        match path {
            Some(p) => self.select_ai_chat_file(p),
            None => self.new_ai_session(),
        }
        self.ai_chat_tab_gens.insert(id, self.ai.session_gen);
        self.ai.focus_input_requested = true;
        self.on_ai_panel_opened();
    }

    /// Promotes the active right-sidebar AI conversation into a full-width main-area tab
    /// (mirroring Terminal's "移至主标签栏" action).
    pub fn promote_ai_to_main_tab(&mut self) {
        let cur_path = self.ai.active_chat_path.clone();
        if let Some(p) = &cur_path
            && let Some((&tab_id, _)) = self
                .ai_chat_tabs
                .iter()
                .find(|(_, opt)| opt.as_deref() == Some(p.as_path()))
        {
            self.ai_chat_tab_gens.insert(tab_id, self.ai.session_gen);
            self.active_tab_id = Some(tab_id);
            self.ai_panel_visible = false;
            self.ai.scroll_to_bottom_requested = true;
            self.ai.focus_input_requested = true;
            return;
        }
        if cur_path.is_none()
            && let Some((&tab_id, _)) = self
                .ai_chat_tab_gens
                .iter()
                .find(|(_, g)| **g == self.ai.session_gen)
        {
            self.active_tab_id = Some(tab_id);
            self.ai_panel_visible = false;
            self.ai.scroll_to_bottom_requested = true;
            self.ai.focus_input_requested = true;
            return;
        }
        let title = cur_path
            .as_deref()
            .map(title_from_chat_path)
            .or_else(|| {
                (!self.ai.messages.is_empty()).then(|| self.derive_ai_session_title())
            })
            .unwrap_or_else(|| "AI 对话".to_owned());
        let id = self.alloc_tab_id();
        self.ai_chat_tabs.insert(id, cur_path);
        self.ai_chat_tab_gens.insert(id, self.ai.session_gen);
        self.tabs
            .push(TabEntry::new(id, TabKind::AiChat(id), title, false));
        self.active_tab_id = Some(id);
        self.ai_panel_visible = false;
        self.ai.scroll_to_bottom_requested = true;
        self.ai.focus_input_requested = true;
        self.on_ai_panel_opened();
    }

    /// Returns a main-area AI Chat tab back to the right-side AI panel.
    pub fn demote_ai_tab_to_sidebar(&mut self, tab_id: u64) {
        self.force_close_tab(tab_id);
        self.ai_panel_visible = true;
        self.ai.focus_input_requested = true;
    }

    /// Creates a new `.chat` JSONL file in `<workspace>/.floatsuite/chat/` and opens it in the
    /// main editor tab area.
    pub fn new_chat_file_in_workspace(&mut self) {
        let Some(ws) = &self.workspace else {
            self.open_ai_chat_tab(None);
            return;
        };
        let chat_dir = ws.chat_dir();
        let path = unique_chat_path(&chat_dir, "新对话", None);
        let now = now_unix_secs();
        let doc = ChatFileDocument {
            meta: ChatFileMeta {
                id: new_chat_id(),
                title: title_from_chat_path(&path),
                created_at: now,
                updated_at: now,
                model: None,
                reasoning_effort: None,
            },
            messages: Vec::new(),
        };
        if let Err(err) = write_chat_file(&path, &doc) {
            self.status_message = Some(err);
            return;
        }
        self.refresh_file_tree();
        self.tree_expanded.insert(chat_dir);
        self.backend.load_ai_sessions(false);
        self.open_ai_chat_tab(Some(path));
    }

    /// Loads a specific `.chat` JSONL file into `self.ai`, preserving any live active or
    /// background agent run instead of cancelling it.
    pub fn select_ai_chat_file(&mut self, path: PathBuf) {
        let sid = chat_path_session_id(&path);
        // 1) Already loaded/live in `self.ai`: keep live messages & running agent intact!
        if (self.ai.active_chat_path.as_deref() == Some(path.as_path())
            || self.ai.active_session_id == Some(sid))
            && (!self.ai.messages.is_empty() || self.ai.sending || self.ai.compacting)
        {
            self.ai.active_session_id = Some(sid);
            self.ai.active_chat_path = Some(path);
            if self.ai.sending || self.ai.compacting {
                self.ai.scroll_to_bottom_requested = true;
            }
            return;
        }
        // 2) Live or recently finished in `background_sessions`: swap straight back without
        //    cancelling or reloading stale disk state!
        if let Some(bg_idx) = self.find_parked_ai_session_by_path(&path) {
            self.restore_parked_ai_session(bg_idx);
            self.ai.active_session_id = Some(sid);
            self.ai.active_chat_path = Some(path);
            return;
        }
        // 3) Switching to a cold `.chat` file: park any currently busy session so its agent
        //    continues running and checkpointing in the background.
        self.park_active_ai_session_if_busy();
        self.ai.global_write_approved_for_session = false;
        self.ai.external_read_approved_for_session = false;
        self.ai.active_session_id = Some(sid);
        self.ai.active_chat_path = Some(path.clone());
        self.ai.session_paths.insert(sid, path.clone());
        self.bump_ai_session_gen();
        self.ai.messages.clear();
        self.ai.attached_context = None;
        self.ai.attached_mentions.clear();
        self.ai.pending_images.clear();
        self.ai.queued_prompts.clear();
        self.ai.last_error = None;
        self.ai.plugin_draft = None;
        self.ai.sending = false;
        self.ai.thinking_started_at = None;
        self.ai.last_usage_tokens = None;
        self.ai.last_usage_msg_count = 0;
        self.ai.compacting = false;
        self.ai.compact_earlier_expanded = false;
        self.ai.compact_notice = None;
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.ai.pending_after_compact = None;
        self.ai.last_checkpoint_at = None;
        self.next_ai_request_id();
        self.backend
            .load_ai_session_messages(self.ai.session_gen, sid, path);
    }

    /// Opens or focuses a read-only SQLite preview tab for `path` (e.g. `.floatsuite/data/<plugin>/*.db`
    /// or any `.db`/`.sqlite`/`.sqlite3` file).
    pub fn open_database_tab(&mut self, path: PathBuf) {
        self.tree_selected = Some(path.clone());
        if let Some((&tab_id, _)) = self.databases.iter().find(|(_, st)| st.path == path) {
            self.active_tab_id = Some(tab_id);
            self.refresh_database_tab(tab_id);
            return;
        }
        let title = if path.starts_with(self.global_dir.root()) {
            format!("全局 · {}", file_label(&path))
        } else {
            file_label(&path)
        };
        let id = self.alloc_tab_id();
        self.databases.insert(id, DatabaseTabState::new(path));
        self.tabs
            .push(TabEntry::new(id, TabKind::Database(id), title, false));
        self.active_tab_id = Some(id);
        self.refresh_database_tab(id);
    }

    /// Opens or focuses a recursive `.floatsuite/site/**` view tab for `dir_path`.
    pub fn open_site_node_tab(&mut self, dir_path: PathBuf) {
        self.tree_selected = Some(dir_path.clone());
        if let Some((&tab_id, _)) = self.site_tabs.iter().find(|(_, st)| st.path == dir_path) {
            self.active_tab_id = Some(tab_id);
            self.refresh_site_node_tab(tab_id);
            return;
        }
        let title = self
            .workspace
            .as_ref()
            .map(|ws| site_tab_title(&ws.site_dir(), &dir_path))
            .unwrap_or_else(|| file_label(&dir_path));
        let id = self.alloc_tab_id();
        self.site_tabs.insert(id, SiteNodeTabState::new(dir_path));
        self.tabs
            .push(TabEntry::new(id, TabKind::SiteNode(id), title, false));
        self.active_tab_id = Some(id);
        self.refresh_site_node_tab(id);
    }

    /// Navigates an open `TabKind::SiteNode` tab in-place to a parent or child folder (breadcrumb / drill-down).
    pub fn navigate_site_tab(&mut self, tab_id: u64, dir_path: PathBuf) {
        self.tree_selected = Some(dir_path.clone());
        let title = self
            .workspace
            .as_ref()
            .map(|ws| site_tab_title(&ws.site_dir(), &dir_path))
            .unwrap_or_else(|| file_label(&dir_path));
        if let Some(st) = self.site_tabs.get_mut(&tab_id) {
            st.path = dir_path;
            st.snapshot = None;
            st.section_initialized = false;
            st.selected_method.clear();
            st.cached_sample_key = None;
            st.notes_draft.clear();
            st.notes_dirty = false;
            st.filter_query.clear();
        }
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.title = title;
        }
        self.refresh_site_node_tab(tab_id);
    }

    /// Reloads a `TabKind::SiteNode` tab snapshot asynchronously on the background blocking pool.
    pub fn refresh_site_node_tab(&mut self, tab_id: u64) {
        let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) else {
            return;
        };
        self.site_req_seq = self.site_req_seq.saturating_add(1);
        let req_id = self.site_req_seq;
        let Some(st) = self.site_tabs.get_mut(&tab_id) else {
            return;
        };
        st.loading = true;
        st.req_id = req_id;
        let node_dir = st.path.clone();
        self.backend.load_site_node(tab_id, req_id, site_dir, node_dir);
    }

    /// Explicitly materializes selected `history.flow` records into `.floatsuite/site/` ("收录到 Site").
    pub fn capture_history_ids_to_site(&mut self, ids: Vec<i64>) {
        let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) else {
            self.set_status_message("请先打开一个工作区");
            return;
        };
        if ids.is_empty() {
            return;
        }
        self.backend.sync_history_ids_to_site(site_dir, ids, true);
    }

    /// Imports recent non-static captured flows from `history.flow` into `.floatsuite/site/`.
    pub fn import_history_to_site(&mut self, include_all_non_static: bool) {
        let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) else {
            self.set_status_message("请先打开一个工作区");
            return;
        };
        self.set_status_message("正在从 History 导入站点树…");
        self.backend
            .import_history_to_site(site_dir, include_all_non_static);
    }

    /// Creates a manual target folder inside `.floatsuite/site/` from a URL or `host[:port][/path]`.
    pub fn add_manual_site_target(&mut self, tab_id: u64, raw: &str) {
        let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) else {
            return;
        };
        match floatsuite_core::site::create_manual_site_target(&site_dir, raw) {
            Ok(created_dir) => {
                if let Some(st) = self.site_tabs.get_mut(&tab_id) {
                    st.add_target_open = false;
                    st.add_target_input.clear();
                    st.add_target_error = None;
                }
                self.refresh_file_tree();
                self.navigate_site_tab(tab_id, created_dir);
                self.set_status_message("已添加到 .floatsuite/site");
            }
            Err(err) => {
                if let Some(st) = self.site_tabs.get_mut(&tab_id) {
                    st.add_target_error = Some(err);
                }
            }
        }
    }

    /// Saves the inline Markdown notes draft (`notes.md`) for a site node folder.
    pub fn save_site_node_notes(&mut self, tab_id: u64) {
        let Some((node_dir, draft)) = self
            .site_tabs
            .get(&tab_id)
            .map(|st| (st.path.clone(), st.notes_draft.clone()))
        else {
            return;
        };
        match floatsuite_core::site::write_site_notes(&node_dir, &draft) {
            Ok(_) => {
                if let Some(st) = self.site_tabs.get_mut(&tab_id) {
                    st.notes_dirty = false;
                }
                self.set_status_message("已保存站点笔记 notes.md");
                self.refresh_file_tree();
                self.refresh_site_node_tab(tab_id);
            }
            Err(err) => {
                self.set_status_message(format!("保存笔记失败: {err}"));
            }
        }
    }

    /// Appends a new finding to `<node_dir>/issues.jsonl` and refreshes the site tab.
    pub fn add_site_node_issue(
        &mut self,
        tab_id: u64,
        severity: String,
        title: String,
        detail: String,
    ) {
        let title_trimmed = title.trim();
        if title_trimmed.is_empty() {
            return;
        }
        let Some(node_dir) = self.site_tabs.get(&tab_id).map(|st| st.path.clone()) else {
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let issue = floatsuite_core::site::SiteIssue {
            title: title_trimmed.to_owned(),
            severity,
            detail: detail.trim().to_owned(),
            source: "manual".to_owned(),
            flow_id: None,
            created_at_ms: now_ms,
        };
        match floatsuite_core::site::append_site_issue(&node_dir, &issue) {
            Ok(_) => {
                if let Some(st) = self.site_tabs.get_mut(&tab_id) {
                    st.add_issue_open = false;
                    st.add_issue_title.clear();
                    st.add_issue_detail.clear();
                }
                self.set_status_message("已记录发现到 issues.jsonl");
                self.refresh_file_tree();
                self.refresh_site_node_tab(tab_id);
            }
            Err(err) => {
                self.set_status_message(format!("写入发现失败: {err}"));
            }
        }
    }

    /// Opens a URL in the OS default browser (gated off during headless tests).
    pub fn open_site_url_in_browser(&mut self, url: String) {
        if url.trim().is_empty() {
            return;
        }
        let launch_os_browser = self.temp_config_dir.is_none();
        self.backend.open_url_in_browser(url, launch_os_browser);
    }

    /// Opens the AI assistant pre-populated with a `@` reference to this site node.
    pub fn ask_ai_about_site_node(&mut self, node_dir: &Path) {
        let rel = self
            .workspace
            .as_ref()
            .and_then(|ws| node_dir.strip_prefix(&ws.root).ok())
            .unwrap_or(node_dir)
            .to_string_lossy()
            .replace('\\', "/");
        self.ai_panel_visible = true;
        self.ai.input = format!(
            "请分析站点目录 `{rel}` 下的请求/响应与子路径，梳理攻击面与潜在安全风险："
        );
        self.ai.focus_input_requested = true;
    }

    /// Reloads the table/view schema (and currently selected table page) for a SQLite preview tab.
    pub fn refresh_database_tab(&mut self, db_id: u64) {
        self.sqlite_req_seq = self.sqlite_req_seq.saturating_add(1);
        let req_id = self.sqlite_req_seq;
        let Some(db) = self.databases.get_mut(&db_id) else {
            return;
        };
        db.schema_loading = true;
        db.schema_req_id = req_id;
        db.error = None;
        let path = db.path.clone();
        self.backend.load_sqlite_schema(db_id, req_id, path);
    }

    /// Selects `table_name` inside an open SQLite preview tab and queries its first page.
    pub fn select_database_table(&mut self, db_id: u64, table_name: String) {
        if let Some(db) = self.databases.get_mut(&db_id) {
            db.selected_table = Some(table_name);
            db.page_offset = 0;
            db.selected_row = None;
            db.page = None;
        }
        self.query_database_tab_page(db_id);
    }

    /// Queries the active table page (respecting search input and pagination) for `db_id`.
    pub fn query_database_tab_page(&mut self, db_id: u64) {
        self.sqlite_req_seq = self.sqlite_req_seq.saturating_add(1);
        let req_id = self.sqlite_req_seq;
        let Some(db) = self.databases.get_mut(&db_id) else {
            return;
        };
        let Some(table) = db.selected_table.clone() else {
            return;
        };
        db.page_loading = true;
        db.page_req_id = req_id;
        let path = db.path.clone();
        let query = SqlitePageQuery {
            table,
            search: db.search_input.clone(),
            limit: db.page_limit,
            offset: db.page_offset,
        };
        self.backend.query_sqlite_page(db_id, req_id, path, query);
    }

    /// Opens a `.plugin/` bundle directory in a dedicated pure-Render plugin tab (`TabKind::Plugin`).
    pub fn open_plugin_bundle_tab(&mut self, bundle_dir: PathBuf) {
        self.tree_selected = Some(bundle_dir.clone());
        if let Some((&tab_id, _)) = self
            .plugin_tabs
            .iter()
            .find(|(_, st)| st.bundle_dir == bundle_dir)
        {
            self.active_tab_id = Some(tab_id);
            self.ensure_active_plugin_page_fresh();
            return;
        }
        let entry_path = resolve_plugin_bundle_entry(&bundle_dir)
            .unwrap_or_else(|| bundle_dir.join("index.js"));
        let title = file_label(&bundle_dir);
        let id = self.alloc_tab_id();
        self.plugin_tabs.insert(
            id,
            PluginTabState {
                bundle_dir,
                entry_path,
            },
        );
        self.tabs
            .push(TabEntry::new(id, TabKind::Plugin(id), title, false));
        self.active_tab_id = Some(id);
        self.ensure_active_plugin_page_fresh();
    }

    /// Opens a plain-text file tab (or focuses it if already open).
    pub fn open_file_tab(&mut self, path: PathBuf) {
        self.tree_selected = Some(path.clone());
        if let Some((&tab_id, _)) = self
            .files
            .iter()
            .find(|(_, st)| !st.is_scratch && st.path == path)
        {
            self.active_tab_id = Some(tab_id);
            return;
        }
        let is_config_toml = self.is_config_toml_path(&path);
        let builtin_section = self.settings_section_for_path(&path);
        let title = file_label(&path);
        let (content, error, load_failed, rich_preview) = match fs::metadata(&path) {
            Ok(meta)
                if crate::views::rich_preview::is_rich_preview_extension(&path)
                    || meta.len() > MAX_OPEN_FILE_TAB_BYTES =>
            {
                match crate::views::rich_preview::load_rich_file_preview(&path) {
                    Ok(prev) => (String::new(), None, true, Some(prev)),
                    Err(err) => (String::new(), Some(err), true, None),
                }
            }
            Ok(_) => match fs::read_to_string(&path) {
                Ok(text) => (text, None, false, None),
                Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                    match crate::views::rich_preview::load_rich_file_preview(&path) {
                        Ok(prev) => (String::new(), None, true, Some(prev)),
                        Err(prev_err) => (String::new(), Some(prev_err), true, None),
                    }
                }
                Err(err) => (String::new(), Some(format!("读取文件失败: {err}")), true, None),
            },
            Err(err) => (String::new(), Some(format!("读取文件失败: {err}")), true, None),
        };
        let id = self.alloc_tab_id();
        let file_state = if let Some(existing_doc) = self.config_docs.remove(&path) {
            existing_doc
        } else {
            let mut st = FileTabState::new(path, content, error, load_failed);
            st.is_config_toml = is_config_toml;
            st.rich_preview = rich_preview;
            st
        };
        let is_dirty = file_state.dirty;
        self.files.insert(id, file_state);
        self.tabs
            .push(TabEntry::new(id, TabKind::File(id), title, is_dirty));
        self.active_tab_id = Some(id);
        match builtin_section {
            Some(SettingsSection::Ai) => self.on_ai_panel_opened(),
            Some(SettingsSection::Plugins) => {
                self.plugins.list = self.backend.plugin_manager().list_plugins();
            }
            _ => {}
        }
    }

    /// Opens a fresh untitled scratch editor buffer pre-filled with `content` so the user can
    /// freely edit, copy, or Save As to disk (e.g. from an AI reply's "在编辑器里打开" button).
    pub fn open_scratch_editor_tab(&mut self, title_prefix: &str, ext: &str, content: String) {
        self.scratch_seq = self.scratch_seq.saturating_add(1);
        let seq = self.scratch_seq;
        let id = self.alloc_tab_id();
        let ext_clean = ext.trim_start_matches('.');
        let title = if ext_clean.is_empty() {
            format!("{title_prefix} {seq}")
        } else {
            format!("{title_prefix} {seq}.{ext_clean}")
        };
        let virtual_path = if ext_clean.is_empty() {
            PathBuf::from(format!("scratch-{id}"))
        } else {
            PathBuf::from(format!("scratch-{id}.{ext_clean}"))
        };
        let mut st = FileTabState::new(virtual_path, content, None, false);
        st.is_scratch = true;
        st.md_mode = MarkdownViewMode::Source;
        st.pending_focus_editor = true;
        self.files.insert(id, st);
        self.tabs
            .push(TabEntry::new(id, TabKind::File(id), title, false));
        self.active_tab_id = Some(id);
    }

    /// Persists a scratch editor buffer to the user-chosen `dest` path and promotes it into a
    /// normal file-backed tab.
    pub fn save_scratch_file_tab_to(&mut self, tab_id: u64, dest: PathBuf) {
        let content_to_write = match self.files.get_mut(&tab_id) {
            Some(file) => {
                if let Some((start_line, end_line)) = file.md_editing_block.take() {
                    let updated = replace_source_lines_for_save(
                        &file.content,
                        start_line,
                        end_line,
                        &file.md_editing_draft,
                    );
                    file.md_editing_draft.clear();
                    if updated != file.content {
                        file.undo_stack.push(EditorSnapshot {
                            content: file.content.clone(),
                            cursor: file.cursor,
                            anchor: file.anchor,
                        });
                        file.redo_stack.clear();
                        file.content = updated;
                        file.bump_content_rev();
                        file.clamp_offsets();
                    }
                }
                file.content.clone()
            }
            None => return,
        };
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        match fs::write(&dest, &content_to_write) {
            Ok(()) => {
                let label = file_label(&dest);
                let is_config_toml = self.is_config_toml_path(&dest);
                if let Some(file) = self.files.get_mut(&tab_id) {
                    file.path = dest.clone();
                    file.is_scratch = false;
                    file.is_config_toml = is_config_toml;
                    file.saved_content = content_to_write;
                    file.dirty = false;
                    file.error = None;
                }
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.title = label.clone();
                    tab.dirty = false;
                }
                self.status_message = Some(format!("已保存 {label}"));
                self.refresh_file_tree();
                let in_plugins = self.is_plugin_js_path(&dest)
                    || self
                        .workspace
                        .as_ref()
                        .is_some_and(|ws| dest.starts_with(ws.plugins_dir()))
                    || dest.starts_with(self.backend.plugin_manager().global_dir());
                if in_plugins {
                    self.reload_plugins();
                }
            }
            Err(err) => {
                let msg = format!("保存失败: {err}");
                if let Some(file) = self.files.get_mut(&tab_id) {
                    file.error = Some(msg.clone());
                }
                self.status_message = Some(msg);
            }
        }
    }

    /// Focuses or opens the unified Winc Settings tab (`~/.floatsuite/config`) at `section`.
    pub fn open_settings_tab(&mut self, section: SettingsSection) {
        self.settings_section = section;
        if let Some(path) = self.config_path_for_section(section) {
            self.selected_config_path = Some(path);
        }
        if let Some(existing) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Settings)
            .map(|t| t.id)
        {
            self.active_tab_id = Some(existing);
        } else {
            let id = self.alloc_tab_id();
            self.tabs.push(TabEntry::new(
                id,
                TabKind::Settings,
                "设置".to_owned(),
                false,
            ));
            self.active_tab_id = Some(id);
        }
        if section == SettingsSection::Ai {
            self.on_ai_panel_opened();
        } else if section == SettingsSection::Plugins {
            self.plugins.list = self.backend.plugin_manager().list_plugins();
        }
    }

    /// Focuses or opens the singleton read-only Release Notes ("更新日志") Markdown tab and
    /// persists the current version as seen in `<config_dir>/release-notes-state.json`.
    pub fn open_release_notes_tab(&mut self) {
        let ver = env!("CARGO_PKG_VERSION");
        let _ = floatsuite_core::release_notes::ReleaseNotesState::mark_seen_and_save(
            self.backend.config_dir(),
            ver,
        );
        if let Some(existing) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::ReleaseNotes)
            .map(|t| t.id)
        {
            self.active_tab_id = Some(existing);
            return;
        }
        let id = self.alloc_tab_id();
        self.tabs.push(TabEntry::new(
            id,
            TabKind::ReleaseNotes,
            format!("更新日志 v{ver}"),
            false,
        ));
        self.active_tab_id = Some(id);
    }

    /// Opens the Release Notes tab automatically once on first launch or after upgrading to a
    /// newer FloatSuite version (`last_seen_version != CARGO_PKG_VERSION`). Returns `true` if
    /// opened.
    pub fn maybe_open_release_notes_on_startup(&mut self) -> bool {
        let ver = env!("CARGO_PKG_VERSION");
        let state = floatsuite_core::release_notes::ReleaseNotesState::load(
            self.backend.config_dir(),
        );
        if state.should_auto_open(ver) {
            self.open_release_notes_tab();
            true
        } else {
            false
        }
    }

    /// Focuses or opens the Plugins management tab.
    pub fn open_plugins_tab(&mut self) {
        if let Some(existing) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Plugins)
            .map(|t| t.id)
        {
            self.active_tab_id = Some(existing);
        } else {
            let id = self.alloc_tab_id();
            self.tabs
                .push(TabEntry::new(id, TabKind::Plugins, "Plugins".to_owned(), false));
            self.active_tab_id = Some(id);
        }
        self.plugins.list = self.backend.plugin_manager().list_plugins();
        self.plugins.global_catalog = self
            .backend
            .plugin_manager()
            .list_global_catalog(self.catalog_plugins_dir().as_deref());
        if self.plugins.selected_id.is_none()
            && let Some(first) = self.plugins.list.first()
        {
            self.plugins.selected_id = Some(first.manifest.id.clone());
        }
        self.refresh_selected_plugin_logs();
    }

    /// Returns whether `path` is a `.plugin/` directory bundle entry script (`<name>.plugin/index.js`
    /// or `plugin.js`) inside the workspace or global plugins folder.
    pub fn is_plugin_js_path(&self, path: &Path) -> bool {
        let Some(bundle) = bundle_dir_for_entry(path) else {
            return false;
        };
        let in_global = bundle.parent() == Some(self.backend.plugin_manager().global_dir());
        let in_ws = self
            .workspace
            .as_ref()
            .is_some_and(|ws| bundle.parent() == Some(ws.plugins_dir().as_path()));
        in_global || in_ws
    }

    /// Returns whether `path` should open with the `渲染 | 源码` dual-mode plugin view
    /// (strictly `.plugin/` directory bundle entry scripts `<name>.plugin/index.js`).
    pub fn is_plugin_file_path(&self, path: &Path) -> bool {
        bundle_dir_for_entry(path).is_some()
    }

    fn build_plugin_ui_context(&mut self, plugin_id: &str) -> PluginUiContext {
        let workspace_name = self.workspace.as_ref().map(|ws| ws.name.clone());
        let entry = self.plugin_pages.entry(plugin_id.to_owned()).or_default();
        if entry.mount_id == 0 {
            entry.mount_id = 1;
            entry.is_mounted = true;
            entry.pending_first_render = true;
        }
        let is_first_render = entry.pending_first_render;
        entry.pending_first_render = false;
        let mount_id = entry.mount_id;
        let values = entry.values.clone();
        PluginUiContext {
            workspace_name,
            values,
            tasks: Vec::new(),
            page: floatsuite_plugin::PluginUiPageMeta {
                id: plugin_id.to_owned(),
                mount_id,
                is_first_render,
            },
        }
    }

    /// Returns the plugin ID of the currently active `TabKind::Plugin` tab (including global
    /// symlinked bundles), or `None` when another tab or welcome screen is active.
    pub fn active_plugin_page_id(&self) -> Option<String> {
        let tid = self.active_tab_id?;
        let tab = self.tabs.iter().find(|t| t.id == tid)?;
        let TabKind::Plugin(pt_id) = tab.kind else {
            return None;
        };
        let bundle_dir = &self.plugin_tabs.get(&pt_id)?.bundle_dir;
        self.plugin_info_for_path(bundle_dir)
            .filter(|p| p.has_render_hook)
            .map(|p| p.manifest.id.clone())
    }

    /// Synchronizes plugin page mount / unmount lifecycle transitions during UI rendering:
    /// - Leaving a plugin tab closes any open `ui.drawer` / `ui.dialog` immediately, marks it
    ///   dismissed at the current snapshot (preventing any flash if switching back before async
    ///   re-render completes), and dispatches its `closeEvent` with `{ id, open: false, reason: "page_leave" }`.
    /// - Entering / re-entering a plugin tab bumps `ctx.page.mountId`, sets `isFirstRender = true`,
    ///   and schedules a fresh `render(ctx)`.
    pub fn sync_active_plugin_page_lifecycle(&mut self, ui: &mut cpui::Ui<'_>) {
        let next_pid = self.active_plugin_page_id();
        if self.active_rendered_plugin_id == next_pid {
            return;
        }
        if let Some(prev_pid) = self.active_rendered_plugin_id.take() {
            let mut close_events: Vec<(String, String)> = Vec::new();
            if let Some(entry) = self.plugin_pages.get_mut(&prev_pid) {
                entry.is_mounted = false;
                let seq = entry.page_render_seq;
                for track in entry.overlays.values_mut() {
                    if track.host_open {
                        let cpui_key = if track.is_drawer {
                            format!("pdrawer:{prev_pid}:{}", track.node_id)
                        } else {
                            format!("plugin_dlg_{prev_pid}_{}", track.node_id)
                        };
                        ui.close_dialog(cpui_key.as_str());
                        track.host_open = false;
                        track.dismissed_at_seq = Some(seq);
                        if let Some(ev) = track
                            .close_event
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            close_events.push((track.node_id.clone(), ev.to_owned()));
                        }
                    }
                }
            }
            for (node_id, ev) in close_events {
                self.dispatch_plugin_page_event(
                    &prev_pid,
                    &ev,
                    serde_json::json!({
                        "id": node_id,
                        "open": false,
                        "reason": "page_leave",
                    }),
                );
            }
        }
        if let Some(ref pid) = next_pid {
            let needs_immediate_render = {
                let entry = self.plugin_pages.entry(pid.clone()).or_default();
                if !entry.is_mounted {
                    entry.is_mounted = true;
                    entry.mount_id = entry.mount_id.saturating_add(1);
                    entry.pending_first_render = true;
                    !entry.loading
                } else {
                    false
                }
            };
            if needs_immediate_render {
                self.request_plugin_page_render(pid);
            }
        }
        self.active_rendered_plugin_id = next_pid;
    }

    /// Schedules an asynchronous `render(ctx)` execution for `plugin_id` on the background pool.
    pub fn request_plugin_page_render(&mut self, plugin_id: &str) {
        self.plugin_page_render_seq = self.plugin_page_render_seq.saturating_add(1);
        let render_id = self.plugin_page_render_seq;
        let ctx = self.build_plugin_ui_context(plugin_id);
        let entry = self.plugin_pages.entry(plugin_id.to_owned()).or_default();
        entry.loading = true;
        entry.in_flight_render_id = render_id;
        self.backend
            .render_plugin_page(render_id, plugin_id.to_owned(), ctx);
    }

    /// Dispatches a declarative UI event (`onEvent` + immediate re-render) asynchronously.
    pub fn dispatch_plugin_page_event(
        &mut self,
        plugin_id: &str,
        event_id: &str,
        payload: serde_json::Value,
    ) {
        self.plugin_page_render_seq = self.plugin_page_render_seq.saturating_add(1);
        let render_id = self.plugin_page_render_seq;
        let ctx = self.build_plugin_ui_context(plugin_id);
        let entry = self.plugin_pages.entry(plugin_id.to_owned()).or_default();
        entry.loading = true;
        entry.in_flight_render_id = render_id;
        self.backend.dispatch_plugin_ui_event(
            render_id,
            plugin_id.to_owned(),
            event_id.to_owned(),
            payload,
            ctx,
        );
    }

    /// Clears `.floatsuite/data/<plugin-id>/` and resets local UI control values before re-rendering.
    pub fn clear_plugin_page_state(&mut self, plugin_id: &str) {
        self.backend.plugin_manager().clear_plugin_state(plugin_id);
        if let Some(entry) = self.plugin_pages.get_mut(plugin_id) {
            entry.values.clear();
            entry.selected_rows.clear();
            entry.collapse_open.clear();
        }
        self.request_plugin_page_render(plugin_id);
    }

    /// Returns the registered plugin matching `path` (entry script OR `.plugin/` bundle root,
    /// including a global `~/.floatsuite/plugins/<name>.plugin` bundle linked into the workspace).
    pub fn plugin_info_for_path(&self, path: &Path) -> Option<&PluginInfo> {
        if let Some(found) = self
            .plugins
            .list
            .iter()
            .find(|p| p.path == path || p.bundle_dir.as_deref() == Some(path))
        {
            return Some(found);
        }
        if path.parent() == Some(self.global_dir.plugins_dir().as_path())
            && let Some(ws) = self.workspace.as_ref()
            && let Some(name) = path.file_name()
        {
            let linked_bundle = ws.plugins_dir().join(name);
            return self
                .plugins
                .list
                .iter()
                .find(|p| p.bundle_dir.as_deref() == Some(linked_bundle.as_path()));
        }
        None
    }

    /// If the currently active tab is a `.plugin/` bundle render tab (`TabKind::Plugin`) whose
    /// plugin exports `render` and needs an initial or updated render, triggers one non-blocking
    /// background render.
    pub fn ensure_active_plugin_page_fresh(&mut self) {
        let active_bundle = self.active_tab_id.and_then(|tid| {
            let tab = self.tabs.iter().find(|t| t.id == tid)?;
            let TabKind::Plugin(pid) = tab.kind else {
                return None;
            };
            self.plugin_tabs.get(&pid).map(|pt| pt.bundle_dir.clone())
        });
        let Some(bundle_dir) = active_bundle else {
            return;
        };
        let Some((plugin_id, has_render)) = self
            .plugin_info_for_path(&bundle_dir)
            .map(|p| (p.manifest.id.clone(), p.has_render_hook))
        else {
            return;
        };
        if !has_render {
            return;
        }
        let reload_gen = self.plugins.last_reload_id;
        let live_rev = self
            .backend
            .plugin_manager()
            .plugin_state_revision(&plugin_id);
        let needs_render = match self.plugin_pages.get(&plugin_id) {
            None => true,
            Some(st) => {
                !st.loading
                    && (st.page.is_none() && st.error.is_none()
                        || st.pending_first_render
                        || st.rendered_reload_gen != reload_gen
                        || st.rendered_state_rev != live_rev
                        || st.rendered_state_rev != st.latest_state_rev)
            }
        };
        if needs_render {
            self.request_plugin_page_render(&plugin_id);
        }
    }

    fn active_plugins_dir(&self) -> Option<PathBuf> {
        if self.workspace_trusted {
            self.workspace.as_ref().map(|ws| ws.plugins_dir())
        } else {
            None
        }
    }

    fn catalog_plugins_dir(&self) -> Option<PathBuf> {
        self.workspace.as_ref().map(|ws| ws.plugins_dir())
    }

    /// Reloads active workspace plugins asynchronously (only when workspace is trusted), preserving
    /// live disabled toggles, and refreshes the read-only global plugin catalog.
    pub fn reload_plugins(&mut self) {
        self.backend
            .reload_plugins(self.active_plugins_dir(), self.catalog_plugins_dir(), None);
    }

    /// Reloads plugins applying the effective `disabled_plugins` list (loading zero plugins when
    /// no workspace is open or the workspace is untrusted).
    pub fn reload_plugins_with_workspace_config(&mut self) {
        let disabled = self.effective_config().disabled_plugins;
        self.backend.reload_plugins(
            self.active_plugins_dir(),
            self.catalog_plugins_dir(),
            Some(disabled),
        );
    }

    /// Lightweight `mtime` check invoked on window focus gain to pick up external edits.
    pub fn check_plugin_mtime_on_focus(&mut self) {
        self.backend
            .check_plugin_mtime_and_reload(self.active_plugins_dir(), self.catalog_plugins_dir());
    }

    /// Returns the built-in global config file path corresponding to `section`.
    pub fn config_path_for_section(&self, section: SettingsSection) -> Option<PathBuf> {
        Some(match section {
            SettingsSection::Ai => self.global_dir.ai_config_path(),
            SettingsSection::Proxy => self.global_dir.proxy_config_path(),
            SettingsSection::Browser => self.global_dir.browser_config_path(),
            SettingsSection::Workbench => self.global_dir.workbench_config_path(),
            SettingsSection::Plugins => self.global_dir.plugins_config_path(),
        })
    }

    /// Returns which built-in Settings section owns `path` if it is one of
    /// `~/.floatsuite/config/{ai,proxy,browser,workbench,plugins}.toml`.
    pub fn settings_section_for_path(&self, path: &Path) -> Option<SettingsSection> {
        if path == self.global_dir.ai_config_path() {
            Some(SettingsSection::Ai)
        } else if path == self.global_dir.proxy_config_path() {
            Some(SettingsSection::Proxy)
        } else if path == self.global_dir.browser_config_path() {
            Some(SettingsSection::Browser)
        } else if path == self.global_dir.workbench_config_path() {
            Some(SettingsSection::Workbench)
        } else if path == self.global_dir.plugins_config_path() {
            Some(SettingsSection::Plugins)
        } else {
            None
        }
    }

    /// Refreshes `~/.floatsuite/config/*.toml` discovery, cached `[meta]` + `[layout]` metadata,
    /// and clean in-memory config documents off `App::ui`.
    pub fn refresh_config_meta(&mut self) {
        self.config_meta.clear();
        self.config_nav_paths.clear();

        let builtins = [
            (SettingsSection::Ai, self.global_dir.ai_config_path()),
            (SettingsSection::Proxy, self.global_dir.proxy_config_path()),
            (
                SettingsSection::Browser,
                self.global_dir.browser_config_path(),
            ),
            (
                SettingsSection::Workbench,
                self.global_dir.workbench_config_path(),
            ),
            (
                SettingsSection::Plugins,
                self.global_dir.plugins_config_path(),
            ),
        ];
        for (sec, path) in &builtins {
            if path.is_file() {
                self.config_nav_paths.push(path.clone());
                if let Ok(raw) = fs::read_to_string(path)
                    && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
                {
                    let meta = crate::views::toml_meta::TomlMeta::from_table(&tbl);
                    if meta.present {
                        self.config_meta.insert(*sec, meta);
                    }
                }
            }
        }

        let mut custom_paths: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.global_dir.config_dir()) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
                    && !self.config_nav_paths.iter().any(|existing| existing == &p)
                {
                    custom_paths.push(p);
                }
            }
        }
        custom_paths.sort();
        self.config_nav_paths.extend(custom_paths);

        self.config_docs
            .retain(|p, _| self.config_nav_paths.iter().any(|k| k == p));
        for path in &self.config_nav_paths {
            let open_in_files = self.files.values().any(|f| &f.path == path);
            if open_in_files {
                continue;
            }
            let keep_dirty = self.config_docs.get(path).is_some_and(|d| d.dirty);
            if keep_dirty {
                continue;
            }
            let mut doc = match fs::read_to_string(path) {
                Ok(raw) => FileTabState::new(path.clone(), raw, None, false),
                Err(err) => FileTabState::new(
                    path.clone(),
                    String::new(),
                    Some(format!("无法读取配置文件: {err}")),
                    true,
                ),
            };
            doc.is_config_toml = true;
            self.config_docs.insert(path.clone(), doc);
        }

        let sel_valid = self
            .selected_config_path
            .as_ref()
            .is_some_and(|sel| self.config_nav_paths.iter().any(|p| p == sel));
        if !sel_valid {
            self.selected_config_path = self
                .config_path_for_section(self.settings_section)
                .filter(|p| self.config_nav_paths.iter().any(|k| k == p))
                .or_else(|| self.config_nav_paths.first().cloned());
        }
    }

    /// Saves a `~/.floatsuite/config/*.toml` document (from `self.files` if open as a tab,
    /// else from `self.config_docs`) to disk and immediately hot-reloads global config.
    pub fn save_config_doc_path(&mut self, path: &Path) -> Result<(), String> {
        let open_file_id = self
            .files
            .iter()
            .find(|(_, f)| f.path == path)
            .map(|(&id, _)| id);
        let (content, load_failed) = if let Some(fid) = open_file_id {
            self.files
                .get(&fid)
                .map(|f| (f.content.clone(), f.load_failed))
                .ok_or_else(|| "找不到配置标签状态".to_owned())?
        } else {
            self.config_docs
                .get(path)
                .map(|f| (f.content.clone(), f.load_failed))
                .ok_or_else(|| "找不到配置文档状态".to_owned())?
        };
        if load_failed {
            return Err("当前配置文件读取失败，已阻止保存以避免覆盖原文件".to_owned());
        }

        // Guard against writing broken TOML syntax from visual/source edits.
        toml::from_str::<toml::Table>(&content)
            .map_err(|err| format!("TOML 语法错误，未保存: {err}"))?;

        fs::write(path, &content).map_err(|err| format!("保存配置失败: {err}"))?;
        self.failed_config_files.remove(path);

        if let Some(fid) = open_file_id {
            if let Some(f) = self.files.get_mut(&fid) {
                f.saved_content = content.clone();
                f.dirty = false;
                f.error = None;
            }
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| t.kind == TabKind::File(fid))
            {
                tab.dirty = false;
            }
        }
        if let Some(doc) = self.config_docs.get_mut(path) {
            doc.saved_content = content;
            doc.dirty = false;
            doc.error = None;
        }

        self.reload_global_config()?;
        if self.settings_section_for_path(path) == Some(SettingsSection::Ai) {
            self.sync_ai_settings_draft_from_workspace(true);
            self.ai.settings_draft.save_notice = Some("已同步到 ai.toml".to_owned());
        }
        Ok(())
    }

    /// Discards unsaved edits on a `~/.floatsuite/config/*.toml` document.
    pub fn revert_config_doc_path(&mut self, path: &Path) {
        let mut clean_tab_ids = Vec::new();
        for (&fid, file) in &mut self.files {
            if file.path == path {
                file.content = file.saved_content.clone();
                file.bump_content_rev();
                file.dirty = false;
                file.clamp_offsets();
                clean_tab_ids.push(fid);
            }
        }
        for fid in clean_tab_ids {
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|t| t.kind == TabKind::File(fid))
            {
                tab.dirty = false;
            }
        }
        if let Some(doc) = self.config_docs.get_mut(path) {
            doc.content = doc.saved_content.clone();
            doc.bump_content_rev();
            doc.dirty = false;
            doc.clamp_offsets();
        }
        if self.settings_section_for_path(path) == Some(SettingsSection::Ai) {
            self.sync_ai_settings_draft_from_workspace(true);
            self.ai.settings_draft.test_status = AiConnectionTestStatus::Idle;
        }
    }

    /// Tests an AI connection using the current in-memory `ai.toml` text without writing to disk
    /// until the test succeeds.
    pub fn test_ai_connection_from_toml(&mut self, doc_path: &Path, toml_content: &str) {
        self.ai.settings_draft.target_ai_path = Some(doc_path.to_path_buf());
        if let Ok(tbl) = toml::from_str::<toml::Table>(toml_content) {
            if let Some(url) = tbl.get("base_url").and_then(toml::Value::as_str) {
                self.ai.settings_draft.base_url = url.to_owned();
            }
            if let Some(key) = tbl.get("api_key").and_then(toml::Value::as_str) {
                self.ai.settings_draft.api_key = key.to_owned();
            }
            if let Some(mdu) = tbl.get("models_dev_url").and_then(toml::Value::as_str) {
                self.ai.settings_draft.models_dev_url = mdu.to_owned();
            }
            self.ai.settings_draft.dirty_connection = true;
        }
        self.test_ai_connection_from_draft();
    }

    /// Resets any `~/.floatsuite/config/*.toml` file back to defaults (built-in files reset
    /// both values & default `[meta]`/`[layout]`; custom files reset fields with declared `default`).
    pub fn reset_config_path_to_defaults(&mut self, path: &Path) -> Result<(), String> {
        if let Some(section) = self.settings_section_for_path(path) {
            return self.reset_settings_section_to_defaults(section);
        }
        let open_fid = self
            .files
            .iter()
            .find(|(_, f)| f.path == path)
            .map(|(&id, _)| id);
        let raw = if let Some(fid) = open_fid {
            self.files
                .get(&fid)
                .map(|f| f.content.clone())
                .unwrap_or_default()
        } else {
            self.config_docs
                .get(path)
                .map(|f| f.content.clone())
                .unwrap_or_default()
        };
        let mut tbl =
            toml::from_str::<toml::Table>(&raw).map_err(|e| format!("TOML 解析失败: {e}"))?;
        let meta = crate::views::toml_meta::TomlMeta::from_table(&tbl);
        if meta.reset_table_to_defaults(&mut tbl)
            && let Ok(serialized) = toml::to_string_pretty(&tbl)
        {
            if let Some(fid) = open_fid
                && let Some(f) = self.files.get_mut(&fid)
            {
                f.content = serialized.clone();
                f.dirty = true;
            }
            if let Some(doc) = self.config_docs.get_mut(path) {
                doc.content = serialized;
                doc.dirty = true;
            }
            self.save_config_doc_path(path)?;
            self.status_message = Some("配置已恢复默认".to_owned());
        }
        Ok(())
    }

    /// Returns whether `path` is a `.toml` config file inside global `~/.floatsuite/config/`.
    pub fn is_config_toml_path(&self, path: &Path) -> bool {
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
        is_toml && path.starts_with(self.global_dir.config_dir())
    }

    /// Hot-reloads `~/.floatsuite/config/*.toml` and applies changes live.
    pub fn reload_workspace_config(&mut self) -> Result<(), String> {
        self.reload_global_config()
    }

    /// Hot-reloads global `~/.floatsuite/config/*.toml` and applies changes live.
    pub fn reload_global_config(&mut self) -> Result<(), String> {
        let prev = self.effective_config();
        self.global_dir
            .load_config()
            .map_err(|err| format!("配置文件解析失败: {err}"))?;
        self.failed_config_files.clear();
        self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
        self.refresh_config_meta();
        self.apply_effective_config_diff(prev)
    }

    fn apply_effective_config_diff(&mut self, prev: WorkspaceConfig) -> Result<(), String> {
        let next = self.effective_config();

        let addr_changed = prev.listen_addr != next.listen_addr;
        let tls_changed = prev.strict_upstream_tls != next.strict_upstream_tls;
        let intercept_changed = prev.intercept_on_start != next.intercept_on_start;
        let plugins_changed = prev.disabled_plugins != next.disabled_plugins;
        let plugin_runtime_changed = prev.plugin_runtime != next.plugin_runtime;
        let keymap_changed = prev.keymap_preset != next.keymap_preset;
        let ai_source_changed = prev.ai_base_url != next.ai_base_url
            || prev.ai_api_key != next.ai_api_key
            || prev.ai_models_dev_url != next.ai_models_dev_url;
        let ai_model_changed = prev.ai_model != next.ai_model;

        self.proxy.listen_addr_input = next.listen_addr.clone();
        self.proxy.strict_upstream_tls = next.strict_upstream_tls;
        if prev.proxy_rules != next.proxy_rules {
            self.proxy.rules = next.proxy_rules.clone();
            self.backend.update_proxy_rules(self.proxy.rules.clone());
        }
        if intercept_changed {
            self.proxy.intercept_enabled = next.intercept_on_start;
            self.backend
                .set_intercept_enabled(self.proxy.intercept_enabled);
            if !self.proxy.intercept_enabled {
                self.proxy.queue.clear();
                self.proxy.clear_editor();
            }
        }
        if (addr_changed || tls_changed) && (self.proxy.running || self.backend.is_proxy_active()) {
            self.backend.stop_proxy();
            self.proxy.running = false;
            self.proxy.bound_addr = None;
            let cfg = ProxyConfig {
                listen_addr: self.proxy.listen_addr_input.trim().to_owned(),
                strict_upstream_tls: self.proxy.strict_upstream_tls,
                plugin_hook: None,
                rules: self.proxy.rules.clone(),
            };
            if let Err(err) = self.backend.start_proxy(cfg) {
                self.proxy.last_error = Some(err.clone());
                return Err(format!("配置已加载，但重启代理失败: {err}"));
            }
            self.proxy.last_error = None;
        }
        if plugins_changed {
            self.plugins.list = self.backend.set_disabled_plugins(&next.disabled_plugins);
        }
        if plugin_runtime_changed {
            self.backend
                .apply_plugin_runtime_config(next.plugin_runtime.clone());
        }
        self.sync_plugin_ai_config();
        self.sync_plugin_browser_config();
        if keymap_changed {
            let preset = KeymapPreset::from_key(&next.keymap_preset);
            if self.keymap_preset != preset {
                self.keymap_preset = preset;
                self.keymap_needs_sync = true;
            }
        }
        if self.ai_panel_visible {
            if ai_source_changed {
                self.refresh_ai_models();
            }
            if ai_source_changed || ai_model_changed {
                self.ai.model_info = None;
                self.lookup_ai_model_info();
            }
        }
        Ok(())
    }

    /// Resets the specified built-in `~/.floatsuite/config/*.toml` section back to its factory
    /// defaults on disk, hot-reloads live state, and refreshes open editor buffers.
    pub fn reset_settings_section_to_defaults(
        &mut self,
        section: SettingsSection,
    ) -> Result<(), String> {
        let (path, label) = match section {
            SettingsSection::Ai => (
                self.global_dir
                    .reset_ai_config_file()
                    .map_err(|err| format!("重置 ai.toml 失败: {err}"))?,
                "AI 配置已恢复默认",
            ),
            SettingsSection::Proxy => (
                self.global_dir
                    .reset_proxy_config_file()
                    .map_err(|err| format!("重置 proxy.toml 失败: {err}"))?,
                "代理配置已恢复默认",
            ),
            SettingsSection::Browser => (
                self.global_dir
                    .reset_browser_config_file()
                    .map_err(|err| format!("重置 browser.toml 失败: {err}"))?,
                "浏览器配置已恢复默认",
            ),
            SettingsSection::Workbench => (
                self.global_dir
                    .reset_workbench_config_file()
                    .map_err(|err| format!("重置 workbench.toml 失败: {err}"))?,
                "工作台配置已恢复默认",
            ),
            SettingsSection::Plugins => (
                self.global_dir
                    .reset_plugins_config_file()
                    .map_err(|err| format!("重置 plugins.toml 失败: {err}"))?,
                "插件配置已恢复默认",
            ),
        };

        self.failed_config_files.remove(&path);
        self.reload_global_config()?;

        if section == SettingsSection::Ai {
            self.sync_ai_settings_draft_from_workspace(true);
            self.ai.settings_draft.test_status = AiConnectionTestStatus::Idle;
            self.ai.models.clear();
            self.ai.models_key = None;
            self.ai.models_error = None;
            self.ai.model_info = None;
            self.ai.model_info_key = None;
            self.ai.model_info_error = None;
        } else if section == SettingsSection::Browser {
            self.sync_plugin_browser_config();
            self.refresh_detected_browsers();
        }

        // Sync any open source tab and cached config_doc so both reflect the restored defaults.
        if let Ok(fresh) = fs::read_to_string(&path) {
            let mut synced_tab_ids = Vec::new();
            for (&fid, file) in &mut self.files {
                if file.path == path {
                    file.content = fresh.clone();
                    file.saved_content = fresh.clone();
                    file.bump_content_rev();
                    file.dirty = false;
                    file.error = None;
                    file.load_failed = false;
                    file.undo_stack.clear();
                    file.redo_stack.clear();
                    file.clamp_offsets();
                    synced_tab_ids.push(fid);
                }
            }
            for fid in synced_tab_ids {
                if let Some(tab) = self
                    .tabs
                    .iter_mut()
                    .find(|t| t.kind == TabKind::File(fid))
                {
                    tab.dirty = false;
                }
            }
            if let Some(doc) = self.config_docs.get_mut(&path) {
                doc.content = fresh.clone();
                doc.saved_content = fresh;
                doc.bump_content_rev();
                doc.dirty = false;
                doc.error = None;
                doc.load_failed = false;
                doc.undo_stack.clear();
                doc.redo_stack.clear();
                doc.clamp_offsets();
            }
        }

        self.status_message = Some(label.to_owned());
        Ok(())
    }

    /// Lightweight `mtime` check invoked on window focus gain to hot-reload external edits to
    /// `~/.floatsuite/config/*.toml` and refresh any unmodified open editor tabs for those files.
    pub fn check_config_mtime_on_focus(&mut self) {
        let fp = self.global_dir.config_mtime_fingerprint();
        if fp == self.global_config_fingerprint {
            return;
        }
        let cfg_dir = self.global_dir.config_dir();
        for file in self.files.values_mut() {
            if !file.dirty
                && file.path.starts_with(&cfg_dir)
                && let Ok(disk) = fs::read_to_string(&file.path)
            {
                file.content = disk.clone();
                file.saved_content = disk;
                file.error = None;
                file.load_failed = false;
                file.clamp_offsets();
            }
        }
        match self.reload_global_config() {
            Ok(()) => {
                self.status_message = Some("检测到外部配置改动，已自动热重载".to_owned());
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    /// Applies external workspace filesystem changes in real time: refreshes clean open File
    /// and Repeater tabs from disk, re-renders the `.floatsuite/stream.proxy` template, hot-reloads
    /// workspace plugins, and rescans the file tree. Dirty buffers are preserved.
    pub fn sync_workspace_files_changed(&mut self, changed_paths: &[PathBuf]) {
        if changed_paths.is_empty() || self.workspace.is_none() {
            return;
        }
        let global_plugins_dir = self.global_dir.plugins_dir();
        let global_plugins_canon = fs::canonicalize(&global_plugins_dir).ok();
        let (streams_changed, plugins_changed, global_plugins_changed) = {
            let ws = self.workspace.as_ref().expect("checked workspace");
            let ws_plugins_dir = ws.plugins_dir();
            let ws_plugins_canon = fs::canonicalize(&ws_plugins_dir).ok();
            let is_global_plugin = changed_paths.iter().any(|p| {
                p.starts_with(&global_plugins_dir)
                    || global_plugins_canon
                        .as_deref()
                        .is_some_and(|gp| p.starts_with(gp))
            });
            let is_ws_plugin = changed_paths.iter().any(|p| {
                p.starts_with(&ws_plugins_dir)
                    || ws_plugins_canon
                        .as_deref()
                        .is_some_and(|wp| p.starts_with(wp))
            });
            (
                changed_paths.contains(&ws.stream_proxy_path()),
                is_ws_plugin || is_global_plugin,
                is_global_plugin,
            )
        };

        let ws_skills_changed = self.workspace.as_ref().is_some_and(|ws| {
            let fs_skills = ws.floatsuite_dir().join("skills");
            let dot_agents_skills = ws.root.join(".agents").join("skills");
            changed_paths
                .iter()
                .any(|p| p.starts_with(&fs_skills) || p.starts_with(&dot_agents_skills))
        });
        let ws_mcp_changed = self.workspace.as_ref().is_some_and(|ws| {
            let ws_mcp = ws.floatsuite_dir().join("mcp.json");
            changed_paths.iter().any(|p| p == &ws_mcp)
        });

        let site_changed = self.workspace.as_ref().is_some_and(|ws| {
            let sd = ws.site_dir();
            changed_paths.iter().any(|p| p == &sd || p.starts_with(&sd))
        });
        if site_changed && !self.site_tabs.is_empty() {
            let ids: Vec<u64> = self.site_tabs.keys().copied().collect();
            for sid in ids {
                self.refresh_site_node_tab(sid);
            }
        }

        if streams_changed {
            self.refresh_stream_proxy_template();
        }

        // Sync clean open File tabs (including TOML source / visual editors & symlinked global plugins).
        let changed_canon: Vec<PathBuf> = changed_paths
            .iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .collect();
        for file in self.files.values_mut() {
            let file_matched = changed_paths.iter().any(|p| p == &file.path)
                || fs::canonicalize(&file.path)
                    .ok()
                    .is_some_and(|fp| changed_canon.iter().any(|cp| cp == &fp));
            if !file_matched || file.dirty {
                continue;
            }
            if file.rich_preview.is_some() {
                match crate::views::rich_preview::load_rich_file_preview(&file.path) {
                    Ok(prev) => {
                        file.rich_preview = Some(prev);
                        file.error = None;
                        file.load_failed = true;
                    }
                    Err(err) => {
                        file.rich_preview = None;
                        file.error = Some(err);
                        file.load_failed = true;
                    }
                }
                continue;
            }
            match fs::read_to_string(&file.path) {
                Ok(disk) => {
                    if disk != file.content || file.load_failed || file.error.is_some() {
                        file.content = disk.clone();
                        file.saved_content = disk;
                        file.bump_content_rev();
                        file.error = None;
                        file.load_failed = false;
                        file.undo_stack.clear();
                        file.redo_stack.clear();
                        file.toml_array_drafts.clear();
                        file.md_editing_block = None;
                        file.md_editing_draft.clear();
                        file.clamp_offsets();
                    }
                }
                Err(err) => {
                    file.load_failed = true;
                    file.error = Some(format!("文件已在磁盘上删除或不可读: {err}"));
                }
            }
        }

        // Sync clean open Repeater tabs (preserving history and unsaved/in-flight buffers).
        for rep in self.repeaters.values_mut() {
            let Some(path) = rep.path.clone() else {
                continue;
            };
            if !changed_paths.iter().any(|p| p == &path) || rep.dirty || rep.sending {
                continue;
            }
            match fs::read_to_string(&path) {
                Ok(raw) => {
                    if raw == rep.saved_snapshot {
                        continue;
                    }
                    match parse_http_file(&raw) {
                        Ok(doc) => rep.apply_disk_doc(doc),
                        Err(err) => rep.apply_disk_parse_error(
                            raw,
                            format!(".http 文件解析失败（已阻止保存覆盖）: {err}"),
                        ),
                    }
                }
                Err(err) => {
                    rep.error = Some(format!("读取 .http 文件失败: {err}"));
                    rep.error_is_send = false;
                }
            }
        }

        if global_plugins_changed {
            self.refresh_file_tree_async();
        }
        if plugins_changed {
            self.reload_plugins_with_workspace_config();
        }
        if ws_skills_changed {
            self.refresh_loaded_skills();
        }
        if ws_mcp_changed {
            self.refresh_mcp_servers();
        }

        self.refresh_file_tree_async();
    }

    /// Applies external changes inside global `~/.floatsuite` in real time: refreshes clean open
    /// File tabs under `~/.floatsuite` (including workspace symlinks targeting global plugins),
    /// hot-reloads global config and plugins, and refreshes the virtual global tree asynchronously.
    /// Dirty buffers are preserved.
    pub fn sync_global_files_changed(&mut self, changed_paths: &[PathBuf]) {
        if changed_paths.is_empty() {
            return;
        }
        let config_changed = changed_paths
            .iter()
            .any(|p| p.starts_with(self.global_dir.config_dir()));
        let plugins_changed = changed_paths
            .iter()
            .any(|p| p.starts_with(self.global_dir.plugins_dir()));
        let agents_skills_changed = changed_paths
            .iter()
            .any(|p| p.starts_with(self.global_dir.agents_skills_dir()));
        let agents_mcp_changed = changed_paths
            .iter()
            .any(|p| p == &self.global_dir.agents_mcp_path());

        let changed_canon: Vec<PathBuf> = changed_paths
            .iter()
            .filter_map(|p| fs::canonicalize(p).ok())
            .collect();
        for file in self.files.values_mut() {
            let file_matched = changed_paths.iter().any(|p| p == &file.path)
                || fs::canonicalize(&file.path)
                    .ok()
                    .is_some_and(|fp| changed_canon.iter().any(|cp| cp == &fp));
            if !file_matched || file.dirty {
                continue;
            }
            if file.rich_preview.is_some() {
                match crate::views::rich_preview::load_rich_file_preview(&file.path) {
                    Ok(prev) => {
                        file.rich_preview = Some(prev);
                        file.error = None;
                        file.load_failed = true;
                    }
                    Err(err) => {
                        file.rich_preview = None;
                        file.error = Some(err);
                        file.load_failed = true;
                    }
                }
                continue;
            }
            match fs::read_to_string(&file.path) {
                Ok(disk) => {
                    if disk != file.content || file.load_failed || file.error.is_some() {
                        file.content = disk.clone();
                        file.saved_content = disk;
                        file.bump_content_rev();
                        file.error = None;
                        file.load_failed = false;
                        file.undo_stack.clear();
                        file.redo_stack.clear();
                        file.toml_array_drafts.clear();
                        file.md_editing_block = None;
                        file.md_editing_draft.clear();
                        file.clamp_offsets();
                    }
                }
                Err(err) => {
                    file.load_failed = true;
                    file.error = Some(format!("文件已在磁盘上删除或不可读: {err}"));
                }
            }
        }

        if plugins_changed {
            self.reload_plugins_with_workspace_config();
        }
        if agents_skills_changed {
            self.refresh_loaded_skills();
        }
        if agents_mcp_changed {
            self.refresh_mcp_servers();
        }
        if config_changed {
            let fingerprint_changed =
                self.global_dir.config_mtime_fingerprint() != self.global_config_fingerprint;
            if fingerprint_changed {
                match self.reload_global_config() {
                    Ok(()) => {
                        self.status_message =
                            Some("检测到全局配置改动，已自动热重载".to_owned());
                    }
                    Err(err) => {
                        self.status_message = Some(err);
                    }
                }
            } else {
                self.refresh_config_meta();
            }
        }

        self.refresh_file_tree_async();
    }

    /// Toggles a plugin's enabled state, persists `disabled` to `~/.floatsuite/config/plugins.toml`,
    /// and updates the live proxy registry immediately.
    pub fn toggle_plugin_enabled(&mut self, plugin_id: &str) {
        let plugins_cfg = self.global_dir.plugins_config_path();
        if let Err(err) = self.guard_programmatic_config_save(&plugins_cfg) {
            self.status_message = Some(err);
            return;
        }
        if let Some(pos) = self
            .global_dir
            .config
            .disabled_plugins
            .iter()
            .position(|id| id == plugin_id)
        {
            self.global_dir.config.disabled_plugins.remove(pos);
        } else {
            self.global_dir
                .config
                .disabled_plugins
                .push(plugin_id.to_owned());
        }
        if let Err(err) = self.global_dir.save_plugins_config() {
            self.status_message = Some(format!("保存 plugins.toml 失败: {err}"));
        } else {
            self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
        }
        let disabled = self.global_dir.config.disabled_plugins.clone();
        self.plugins.list = self.backend.set_disabled_plugins(&disabled);
    }

    /// Persists the mutated `ai_*` fields into `~/.floatsuite/config/ai.toml`.
    pub fn persist_ai_config(&mut self) -> Result<(), String> {
        let ai_cfg = self.global_dir.ai_config_path();
        self.guard_programmatic_config_save(&ai_cfg)?;
        self.global_dir
            .save_ai_config()
            .map_err(|err| format!("保存 ai.toml 失败: {err}"))?;
        self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
        self.sync_plugin_ai_config();
        self.sync_plugin_browser_config();
        Ok(())
    }

    fn plugin_ai_config_from_workspace(
        eff: &WorkspaceConfig,
        discovered_models: &[String],
    ) -> floatsuite_plugin::PluginAiHostConfig {
        let temperature = eff
            .ai_temperature
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=2.0).contains(v));
        floatsuite_plugin::PluginAiHostConfig {
            base_url: eff.ai_base_url.clone(),
            api_key: eff.ai_api_key.clone(),
            model: eff.ai_model.clone(),
            reasoning_effort: eff.ai_reasoning_effort.clone(),
            temperature,
            max_tokens: eff.ai_max_tokens,
            context_window: eff.ai_context_window,
            max_tool_rounds: eff.ai_max_tool_rounds.min(1000),
            models: eff.ai_models.clone(),
            discovered_models: discovered_models.to_vec(),
        }
    }

    /// Pushes the active user AI settings + discovered models into `PluginManager` so plugins
    /// always see up-to-date model options and borrow live credentials via `floatsuite.ai.*`.
    pub fn sync_plugin_ai_config(&self) {
        let eff = self.effective_config();
        self.backend
            .set_plugin_ai_config(Self::plugin_ai_config_from_workspace(
                &eff,
                &self.ai.models,
            ));
    }

    /// Pushes the detected GUI browsers, Moli snapshot, and active Browser Console CDP session
    /// into `PluginManager` and `BackendBridge` for `floatsuite.browser.*` & AI Agent tools.
    pub fn sync_plugin_browser_config(&self) {
        let eff = self.effective_config();
        let active = self.browser_console_active_ws_and_title();
        let selected_id = self
            .browser_console
            .selected_target()
            .map(|t| t.id.clone());
        let (cdp_url, ws_url, target_title) = match active {
            Some((c, w, t)) => (Some(c), Some(w), t),
            None => (None, None, String::new()),
        };
        self.backend
            .set_active_cdp_session(crate::backend::ActiveCdpSession {
                cdp_http_url: cdp_url.clone(),
                selected_target_id: selected_id.clone(),
                selected_target_ws_url: ws_url.clone(),
                selected_target_title: target_title.clone(),
                engine_label: self.browser_console.engine_label.clone(),
            });
        self.backend
            .set_plugin_browser_config(floatsuite_plugin::PluginBrowserHostConfig {
                browsers: self.browser.detected.clone(),
                preferred_browser: eff.browser.preferred_browser,
                active_cdp_url: cdp_url,
                active_cdp_target_id: selected_id,
                active_cdp_ws_url: ws_url,
                active_cdp_target_title: target_title,
            });
    }

    /// Persists `global_dir.config.browser` to `~/.floatsuite/config/browser.toml` and rescans.
    pub fn persist_browser_config(&mut self) -> Result<(), String> {
        let browser_path = self.global_dir.browser_config_path();
        self.guard_programmatic_config_save(&browser_path)?;
        self.global_dir
            .save_browser_config()
            .map_err(|err| format!("保存 browser.toml 失败: {err}"))?;
        self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
        self.sync_open_config_file_tab(&browser_path);
        self.sync_plugin_browser_config();
        self.refresh_detected_browsers();
        Ok(())
    }

    /// Triggers an asynchronous scan of installed system browsers and Moli.
    pub fn refresh_detected_browsers(&mut self) {
        let eff = self.effective_config();
        self.browser.scanning = true;
        self.backend
            .scan_browsers(eff.browser, self.global_dir.root.clone());
    }

    /// Downloads Moli headless browser on demand into `~/.floatsuite/bin/moli(.exe)`.
    pub fn start_moli_download(&mut self) {
        if self.browser.downloading_moli {
            return;
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.browser.downloading_moli = true;
        self.browser.download_bytes = 0;
        self.browser.download_total = None;
        self.browser.download_stage = "正在准备下载 Moli...".to_owned();
        self.browser.download_cancel = Some(Arc::clone(&cancel));
        self.browser.last_error = None;
        self.browser.status_notice = None;
        let eff = self.effective_config();
        self.backend.download_moli(
            self.global_dir.root.clone(),
            eff.browser.moli_release_base_url,
            eff.proxy_rules,
            cancel,
        );
    }

    /// Cancels an in-flight on-demand Moli download.
    pub fn cancel_moli_download(&mut self) {
        if let Some(cancel) = self.browser.download_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.browser.downloading_moli = false;
        self.browser.download_stage.clear();
        self.browser.status_notice = Some("已取消下载 Moli".to_owned());
    }

    /// Uninstalls FloatSuite's managed `~/.floatsuite/bin/moli(.exe)` binary and rescans.
    pub fn uninstall_managed_moli(&mut self) {
        match floatsuite_core::browser::uninstall_managed_moli(&self.global_dir.root) {
            Ok(true) => {
                self.browser.status_notice = Some("已卸载托管的 Moli 引擎".to_owned());
                self.browser.last_error = None;
                self.refresh_detected_browsers();
            }
            Ok(false) => {
                self.browser.status_notice = Some("未检测到托管的 Moli 文件".to_owned());
            }
            Err(err) => {
                self.browser.last_error = Some(err);
            }
        }
    }

    /// Launches a selected (or preferred) system GUI browser with an isolated temporary profile
    /// pre-wired to FloatSuite's local MITM proxy.
    pub fn launch_gui_browser_with_proxy(
        &mut self,
        requested_browser: Option<&str>,
        url: Option<&str>,
        use_proxy: bool,
    ) -> Result<String, String> {
        let eff = self.effective_config();
        if self.browser.detected.is_empty() && !self.browser.scanning {
            self.browser.detected = floatsuite_core::browser::detect_installed_browsers(
                &eff.browser,
                &self.global_dir.root,
            );
            self.sync_plugin_browser_config();
        }
        let Some(chosen) = floatsuite_core::browser::pick_gui_browser(
            &self.browser.detected,
            requested_browser,
            &eff.browser.preferred_browser,
        )
        .cloned() else {
            let msg = "未检测到可用的本机图形浏览器（Chrome / Edge / Brave / Chromium），请在「设置 → 浏览器」手动指定路径".to_owned();
            self.browser.last_error = Some(msg.clone());
            return Err(msg);
        };

        let proxy_addr = if use_proxy {
            if !self.proxy.running && !self.backend.is_proxy_active() && self.workspace.is_some() {
                self.toggle_proxy();
            }
            let addr = self
                .proxy
                .bound_addr
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| self.proxy.listen_addr_input.trim().to_owned());
            (!addr.is_empty()).then_some(addr)
        } else {
            None
        };

        let info = floatsuite_core::browser::launch_gui_browser(
            &chosen,
            &floatsuite_core::browser::GuiBrowserLaunchOptions {
                url: url.map(ToOwned::to_owned),
                proxy_addr,
                ignore_cert_errors: use_proxy,
                remote_debugging_port: None,
                auto_cdp: true,
            },
        )?;
        let msg = match (info.proxy_url.as_deref(), info.cdp_http_url.as_deref()) {
            (Some(p), Some(cdp)) => format!(
                "已启动 {}（代理 {p} · CDP 自动附着 {cdp}）",
                info.browser_name
            ),
            (Some(p), None) => format!("已启动 {}（已挂载代理 {p}）", info.browser_name),
            (None, Some(cdp)) => format!("已启动 {}（CDP 自动附着 {cdp}）", info.browser_name),
            (None, None) => format!("已启动 {}", info.browser_name),
        };
        if let Some(cdp_url) = info.cdp_http_url.clone() {
            self.browser_console_connect_cdp(cdp_url, info.browser_name.clone(), false);
        }
        self.browser.status_notice = Some(msg.clone());
        self.browser.last_error = None;
        self.set_status_message(msg.clone());
        Ok(msg)
    }

    /// Returns effective metadata for the active AI model by overlaying any user-defined
    /// `AiModelProfile` (`[[models]]` in `ai.toml`) and top-level `context_window` / `max_tokens`
    /// overrides onto `models.dev` metadata.
    pub fn effective_ai_model_info(&self) -> Option<AiModelInfo> {
        let eff = self.effective_config();
        let profile = eff.find_ai_model_profile(&eff.ai_model);
        let base = self.ai.model_info.clone();

        if let Some(prof) = profile {
            let mut info = base.unwrap_or_else(|| AiModelInfo {
                provider: "自定义".to_owned(),
                id: prof.id.clone(),
                name: prof.display_name().to_owned(),
                reasoning: prof.reasoning_enabled,
                reasoning_options: Vec::new(),
                temperature: true,
                tool_call: true,
                limit_context: None,
                limit_output: None,
                cost_input: None,
                cost_output: None,
                modalities_input: Vec::new(),
                modalities_output: vec!["text".to_owned()],
            });
            if !prof.name.trim().is_empty() {
                info.name = prof.name.trim().to_owned();
            }
            if info.provider.is_empty() {
                info.provider = "自定义".to_owned();
            }
            if prof.context_window > 0 {
                info.limit_context = Some(prof.context_window);
            } else if eff.ai_context_window > 0 {
                info.limit_context = Some(eff.ai_context_window);
            }
            if prof.max_output_tokens > 0 {
                info.limit_output = Some(prof.max_output_tokens);
            } else if eff.ai_max_tokens > 0 {
                info.limit_output = Some(eff.ai_max_tokens);
            }
            info.reasoning = prof.reasoning_enabled;
            info.reasoning_options = if prof.reasoning_enabled {
                let mut opts: Vec<String> = prof
                    .reasoning_levels
                    .iter()
                    .map(|m| m.level.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if opts.is_empty() {
                    opts = AiModelProfile::default_reasoning_levels()
                        .into_iter()
                        .map(|m| m.level)
                        .collect();
                }
                opts
            } else {
                Vec::new()
            };
            let mut mods = Vec::new();
            if prof.input_text {
                mods.push("text".to_owned());
            }
            if prof.input_image {
                mods.push("image".to_owned());
            }
            info.modalities_input = mods;
            return Some(info);
        }

        if eff.ai_context_window > 0 || eff.ai_max_tokens > 0 {
            let mut info = base.unwrap_or_else(|| AiModelInfo {
                provider: "自定义".to_owned(),
                id: eff.ai_model.clone(),
                name: eff.ai_model.clone(),
                reasoning: !eff.ai_reasoning_effort.trim().is_empty(),
                reasoning_options: Vec::new(),
                temperature: true,
                tool_call: true,
                limit_context: None,
                limit_output: None,
                cost_input: None,
                cost_output: None,
                modalities_input: vec!["text".to_owned(), "image".to_owned()],
                modalities_output: vec!["text".to_owned()],
            });
            if eff.ai_context_window > 0 {
                info.limit_context = Some(eff.ai_context_window);
            }
            if eff.ai_max_tokens > 0 {
                info.limit_output = Some(eff.ai_max_tokens);
            }
            return Some(info);
        }

        base
    }

    /// Returns whether the currently selected AI model accepts image input attachments.
    /// Defaults to `true` when unknown so users are never blocked on uncatalogued vision models.
    pub fn active_ai_model_supports_image(&self) -> bool {
        let eff = self.effective_config();
        if let Some(prof) = eff.find_ai_model_profile(&eff.ai_model) {
            return prof.input_image;
        }
        self.ai
            .model_info
            .as_ref()
            .filter(|i| !i.modalities_input.is_empty())
            .is_none_or(|i| {
                i.modalities_input
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case("image") || m.eq_ignore_ascii_case("vision"))
            })
    }

    pub fn build_ai_chat_config(&self) -> AiChatConfig {
        let eff = self.effective_config();
        let profile = eff.find_ai_model_profile(&eff.ai_model);
        let eff_info = self.effective_ai_model_info();
        let max_tokens = profile
            .filter(|p| p.max_output_tokens > 0)
            .map(|p| p.max_output_tokens)
            .or_else(|| (eff.ai_max_tokens > 0).then_some(eff.ai_max_tokens))
            .or_else(|| eff_info.as_ref().and_then(|i| i.limit_output))
            .unwrap_or(0);
        let reasoning_effort = if let Some(prof) = profile {
            prof.resolve_reasoning_api_value(&eff.ai_reasoning_effort)
                .unwrap_or_default()
        } else {
            eff.ai_reasoning_effort.clone()
        };
        let temperature = eff
            .ai_temperature
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..=2.0).contains(v));
        AiChatConfig {
            base_url: eff.ai_base_url,
            api_key: eff.ai_api_key,
            model: eff.ai_model,
            max_tokens,
            temperature,
            reasoning_effort,
            max_tool_rounds: eff.ai_max_tool_rounds.min(1000),
            auto_compact_percent: eff.ai_auto_compact_percent.min(95),
            context_limit_tokens: eff_info.and_then(|i| i.limit_context),
        }
    }

    /// Fetches the selectable model ids from `GET {base_url}/models`.
    pub fn refresh_ai_models(&mut self) {
        let cfg = self.build_ai_chat_config();
        let key = format!("{}|{}", cfg.base_url.trim(), cfg.api_key.trim());
        self.ai.models_key = Some(key);
        self.ai.models_loading = true;
        self.ai.models_error = None;
        self.ai.models_request_id = self.ai.models_request_id.saturating_add(1);
        let request_id = self.ai.models_request_id;
        self.backend.fetch_ai_models(request_id, cfg);
    }

    /// Fetches models.dev metadata for the configured `base_url` + `model` (cached per URL in
    /// backend) to auto-fill `max_tokens` / `reasoning_effort` and show parameter hints.
    pub fn lookup_ai_model_info(&mut self) {
        let eff = self.effective_config();
        let models_dev_url = eff.ai_models_dev_url.trim().to_owned();
        let base_url = eff.ai_base_url.trim().to_owned();
        let model = eff.ai_model.trim().to_owned();
        self.ai.model_info_error = None;
        self.ai.model_info_not_found = false;
        if models_dev_url.is_empty() || model.is_empty() {
            self.ai.model_info = None;
            self.ai.model_info_loading = false;
            self.ai.model_info_key = None;
            return;
        }
        self.ai.model_info_key = Some(format!("{base_url}|{model}|{models_dev_url}"));
        self.ai.model_info_loading = true;
        self.ai.model_info_request_id = self.ai.model_info_request_id.saturating_add(1);
        let request_id = self.ai.model_info_request_id;
        self.backend
            .lookup_ai_model_info(request_id, models_dev_url, base_url, model);
    }

    /// Toggles the right-side AI panel; opening it lazily refreshes models + models.dev info
    /// and schedules focus on the composer input.
    pub fn toggle_ai_panel(&mut self) {
        self.ai_panel_visible = !self.ai_panel_visible;
        if self.ai_panel_visible {
            self.ai.focus_input_requested = true;
            self.on_ai_panel_opened();
        }
    }

    /// Called when the AI panel becomes visible: lazily fetches models / model metadata if the
    /// current effective config changed since the last fetch.
    pub fn on_ai_panel_opened(&mut self) {
        let eff = self.effective_config();
        let models_key = format!("{}|{}", eff.ai_base_url.trim(), eff.ai_api_key.trim());
        let info_key = format!(
            "{}|{}|{}",
            eff.ai_base_url.trim(),
            eff.ai_model.trim(),
            eff.ai_models_dev_url.trim()
        );
        if self.ai.models_key.as_deref() != Some(models_key.as_str()) {
            self.refresh_ai_models();
        }
        if self.ai.model_info_key.as_deref() != Some(info_key.as_str()) {
            self.lookup_ai_model_info();
        }
    }

    /// Selects a model returned by the API listing, persists `~/.floatsuite/config/ai.toml`,
    /// and looks up its models.dev metadata + auto-fills reasoning levels / output limit.
    pub fn select_ai_model(&mut self, model: String) {
        let model = model.trim().to_owned();
        if model.is_empty() {
            return;
        }
        if self.global_dir.config.ai_model == model {
            return;
        }
        self.global_dir.config.ai_model = model;
        self.ai.model_info = None;
        self.ai.model_info_not_found = false;
        self.ai.model_info_error = None;
        if let Err(err) = self.persist_ai_config() {
            self.ai.last_error = Some(err);
            return;
        }
        self.lookup_ai_model_info();
    }

    /// Selects a reasoning effort level (advertised by models.dev) and persists `ai.toml`.
    pub fn set_ai_reasoning_effort(&mut self, effort: String) {
        if self.global_dir.config.ai_reasoning_effort == effort {
            return;
        }
        self.global_dir.config.ai_reasoning_effort = effort;
        if let Err(err) = self.persist_ai_config() {
            self.ai.last_error = Some(err);
        }
    }

    /// Applies models.dev metadata: stores the info card and auto-fills `max_tokens` (from
    /// `limit.output`) and `reasoning_effort` (default reasoning level) when unset/incompatible
    /// — unless the active model has an explicit user-defined `AiModelProfile` in `ai.toml`.
    fn apply_ai_model_info(&mut self, info: AiModelInfo) {
        let has_custom_profile = self
            .global_dir
            .config
            .find_ai_model_profile(&self.global_dir.config.ai_model)
            .is_some();
        let mut config_changed = false;
        if !has_custom_profile {
            let target_cfg = &mut self.global_dir.config;
            if info.reasoning_options.is_empty() {
                if !info.reasoning && !target_cfg.ai_reasoning_effort.is_empty() {
                    target_cfg.ai_reasoning_effort.clear();
                    config_changed = true;
                }
            } else if !info
                .reasoning_options
                .iter()
                .any(|level| level == &target_cfg.ai_reasoning_effort)
            {
                let default_level = info
                    .reasoning_options
                    .iter()
                    .find(|level| level.as_str() == "medium")
                    .or_else(|| {
                        info.reasoning_options
                            .iter()
                            .find(|level| level.as_str() == "high")
                    })
                    .or_else(|| {
                        info.reasoning_options
                            .iter()
                            .find(|level| level.as_str() != "none")
                    })
                    .or_else(|| info.reasoning_options.first());
                if let Some(level) = default_level {
                    target_cfg.ai_reasoning_effort = level.clone();
                    config_changed = true;
                }
            }
            if let Some(limit_output) = info.limit_output {
                let limit = limit_output.clamp(1, 1_000_000);
                let previous_auto = self.ai.auto_max_tokens;
                if target_cfg.ai_max_tokens == 0
                    || Some(target_cfg.ai_max_tokens) == previous_auto
                    || target_cfg.ai_max_tokens > limit
                {
                    target_cfg.ai_max_tokens = limit;
                    config_changed = true;
                }
                self.ai.auto_max_tokens = Some(limit);
            }
        }
        self.ai.model_info = Some(info);
        self.ai.model_info_loading = false;
        self.ai.model_info_not_found = false;
        self.ai.model_info_error = None;
        if config_changed && let Err(err) = self.persist_ai_config() {
            self.ai.last_error = Some(err);
        }
    }

    /// Synchronizes `ai.settings_draft` from `~/.floatsuite/config/ai.toml`.
    pub fn sync_ai_settings_draft_from_workspace(&mut self, force: bool) {
        let sync_root = self.global_dir.root.clone();
        if !force
            && self.ai.settings_draft.synced_workspace.as_deref() == Some(sync_root.as_path())
            && self.ai.settings_draft.dirty_connection
        {
            return;
        }
        let eff = self.effective_config();
        let d = &mut self.ai.settings_draft;
        d.synced_workspace = Some(sync_root);
        d.base_url = eff.ai_base_url;
        d.api_key = eff.ai_api_key;
        d.models_dev_url = eff.ai_models_dev_url;
        d.max_tokens_text = eff.ai_max_tokens.to_string();
        d.dirty_connection = false;
        d.host_changed_since_save = false;
    }

    /// Commits the uncommitted AI Settings connection draft (`base_url` / `api_key` / `models_dev_url`)
    /// to `~/.floatsuite/config/ai.toml`, then refreshes `/models`.
    pub fn commit_ai_settings_draft(&mut self, fetch_models: bool) {
        let (base_url, api_key, models_dev_url) = (
            self.ai.settings_draft.base_url.trim().to_owned(),
            self.ai.settings_draft.api_key.trim().to_owned(),
            self.ai.settings_draft.models_dev_url.trim().to_owned(),
        );
        self.global_dir.config.ai_base_url = base_url;
        self.global_dir.config.ai_api_key = api_key;
        self.global_dir.config.ai_models_dev_url = models_dev_url;
        let ai_path = self.global_dir.ai_config_path();
        match self.persist_ai_config() {
            Ok(()) => {
                self.ai.settings_draft.dirty_connection = false;
                self.ai.settings_draft.host_changed_since_save = false;
                self.ai.settings_draft.save_notice = Some("已同步到 ai.toml".to_owned());
                self.sync_open_config_file_tab(&ai_path);
                if fetch_models {
                    self.refresh_ai_models();
                }
                self.lookup_ai_model_info();
            }
            Err(err) => {
                self.ai.last_error = Some(err.clone());
                self.ai.settings_draft.save_notice = Some(err);
            }
        }
    }

    /// Tests connectivity using the current Settings form draft (`base_url` + `api_key`) without
    /// mutating `ai.toml` until the test succeeds.
    pub fn test_ai_connection_from_draft(&mut self) {
        let mut cfg = self.build_ai_chat_config();
        cfg.base_url = self.ai.settings_draft.base_url.trim().to_owned();
        cfg.api_key = self.ai.settings_draft.api_key.trim().to_owned();
        self.ai.settings_draft.test_request_id =
            self.ai.settings_draft.test_request_id.saturating_add(1);
        self.ai.settings_draft.test_status = AiConnectionTestStatus::Testing;
        let req_id = self.ai.settings_draft.test_request_id;
        self.backend.test_ai_connection(req_id, cfg);
    }

    /// Refreshes an already-open, unmodified `TabKind::File` tab (and `config_docs`) if Settings
    /// wrote `path` to disk.
    pub fn sync_open_config_file_tab(&mut self, path: &Path) {
        let Ok(disk) = fs::read_to_string(path) else {
            return;
        };
        for file in self.files.values_mut() {
            if file.path == path && !file.dirty {
                file.content = disk.clone();
                file.saved_content = disk.clone();
                file.clamp_offsets();
            }
        }
        if let Some(doc) = self.config_docs.get_mut(path)
            && !doc.dirty
        {
            doc.content = disk.clone();
            doc.saved_content = disk;
            doc.clamp_offsets();
        }
    }

    /// Returns the tab ID of an open, dirty `TabKind::File` tab for `path`, if any.
    pub fn find_dirty_file_tab(&self, path: &Path) -> Option<u64> {
        self.tabs.iter().find_map(|tab| {
            let TabKind::File(fid) = tab.kind else {
                return None;
            };
            let file = self.files.get(&fid)?;
            (file.path == path && file.dirty).then_some(tab.id)
        })
    }

    /// Returns the index of the latest `AiRole::Compact` checkpoint in `self.ai.messages`, if any.
    pub fn latest_compact_index(&self) -> Option<usize> {
        self.ai
            .messages
            .iter()
            .rposition(|m| m.role == AiRole::Compact)
    }

    /// Returns the number of uncompacted user/assistant messages strictly after the latest
    /// compact checkpoint (or all user/assistant messages when no checkpoint exists).
    pub fn ai_uncompacted_message_count(&self) -> usize {
        let start = self.latest_compact_index().map_or(0, |idx| idx + 1);
        self.ai.messages[start..]
            .iter()
            .filter(|m| m.role != AiRole::Compact)
            .count()
    }

    /// Computes current context token usage in O(1) cached time (using API-reported
    /// `usage.total_tokens` when available for the latest turn, plus cached live estimates for
    /// draft input and attached context).
    ///
    /// When a compact checkpoint exists, only the latest compact summary and messages AFTER it
    /// contribute to `history_tokens` so token counts and the context ring drop immediately.
    pub fn ai_context_usage(&self) -> AiContextUsage {
        static AI_SYSTEM_PROMPT_TOKENS: OnceLock<u64> = OnceLock::new();
        let system_tokens = if self.ai.cached_system_tokens > 0 {
            self.ai.cached_system_tokens
        } else {
            *AI_SYSTEM_PROMPT_TOKENS.get_or_init(|| estimate_tokens(AI_SYSTEM_PROMPT))
        };
        let mut cache = self.ai.token_cache.borrow_mut();

        let active_indices: Vec<usize> = match self.latest_compact_index() {
            Some(cidx) => {
                let tail_start = (cidx + 1).max(self.ai.messages.len().saturating_sub(24));
                let mut indices = Vec::with_capacity(1 + self.ai.messages.len() - tail_start);
                indices.push(cidx);
                for (offset, msg) in self.ai.messages[tail_start..].iter().enumerate() {
                    if msg.role != AiRole::Compact {
                        indices.push(tail_start + offset);
                    }
                }
                indices
            }
            None => {
                let start = self.ai.messages.len().saturating_sub(24);
                (start..self.ai.messages.len()).collect()
            }
        };
        let mut history_tokens = 0u64;
        for idx in active_indices {
            let msg = &self.ai.messages[idx];
            let body = if msg.role == AiRole::User && !msg.wire_content.is_empty() {
                msg.wire_content.as_str()
            } else {
                msg.content.as_str()
            };
            let ptr = body.as_ptr() as usize;
            let len = body.len();
            let text_tok = match cache.msg_tokens.get(&msg.id) {
                Some(&(c_ptr, c_len, tok)) if c_ptr == ptr && c_len == len => tok,
                _ => {
                    let tok = estimate_tokens(body);
                    if cache.msg_tokens.len() > 256 {
                        cache.msg_tokens.clear();
                    }
                    cache.msg_tokens.insert(msg.id, (ptr, len, tok));
                    tok
                }
            };
            history_tokens +=
                text_tok + (msg.images.len() as u64) * ESTIMATED_TOKENS_PER_IMAGE + 4;
        }
        let attached_text_tokens = match self.ai.attached_context.as_ref() {
            Some(c) => {
                let key = (c.payload.as_ptr() as usize, c.payload.len());
                if cache.attached_key != key {
                    cache.attached_key = key;
                    cache.attached_tokens = estimate_tokens(&c.payload);
                }
                cache.attached_tokens
            }
            None => 0,
        };
        let attached_tokens =
            attached_text_tokens + (self.ai.pending_images.len() as u64) * ESTIMATED_TOKENS_PER_IMAGE;
        let queued_tokens: u64 = self
            .ai
            .queued_prompts
            .iter()
            .map(|q| {
                estimate_tokens(q.prompt.trim())
                    + q.attached_context
                        .as_ref()
                        .map_or(0, |c| estimate_tokens(&c.payload))
                    + (q.images.len() as u64) * ESTIMATED_TOKENS_PER_IMAGE
            })
            .sum();
        let trimmed_input = self.ai.input.trim();
        let draft_key = (trimmed_input.as_ptr() as usize, trimmed_input.len());
        let input_tokens = if trimmed_input.is_empty() {
            0
        } else if cache.draft_key == draft_key {
            cache.draft_tokens
        } else {
            let tok = estimate_tokens(trimmed_input);
            cache.draft_key = draft_key;
            cache.draft_tokens = tok;
            tok
        };
        let draft_tokens = input_tokens + queued_tokens;
        static AI_TOOLS_SCHEMA_TOKENS: OnceLock<u64> = OnceLock::new();
        let tools_schema_tokens = *AI_TOOLS_SCHEMA_TOKENS.get_or_init(|| {
            estimate_tokens(&crate::ai_tools::tool_definitions_json().to_string())
        });
        let (base_total, tools_overhead_tokens, from_api) = match self.ai.last_usage_tokens {
            Some(api_total) if self.ai.last_usage_msg_count == self.ai.messages.len() => {
                let overhead = api_total.saturating_sub(system_tokens + history_tokens);
                (api_total, overhead, true)
            }
            _ => {
                let overhead = if self.workspace.is_some() {
                    tools_schema_tokens
                } else {
                    0
                };
                (system_tokens + history_tokens + overhead, overhead, false)
            }
        };
        let total_tokens = base_total + attached_tokens + draft_tokens;
        let limit_tokens = self
            .effective_ai_model_info()
            .and_then(|i| i.limit_context);
        AiContextUsage {
            system_tokens,
            history_tokens,
            tools_overhead_tokens,
            attached_tokens,
            draft_tokens,
            total_tokens,
            limit_tokens,
            from_api,
        }
    }

    /// O(1) allocation-free check for whether an active Repeater, Proxy, or History item can be
    /// attached as AI context (safe to call on UI passes instead of `capture_active_ai_context`).
    pub fn has_active_ai_context(&self) -> bool {
        let active_kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind);
        if let Some(TabKind::Repeater(rep_id)) = active_kind
            && self.repeaters.contains_key(&rep_id)
        {
            return true;
        }
        if let Some(TabKind::Proxy) = active_kind
            && self.proxy.selected_request().is_some()
        {
            return true;
        }
        self.history.selected_detail.is_some()
    }

    /// Builds an [`AiAttachedContext`] from the active Repeater, Proxy, or History selection.
    pub fn capture_active_ai_context(&self) -> Option<AiAttachedContext> {
        const MAX_CTX_CHARS: usize = 6000;
        const MAX_RAW_PREFIX_BYTES: usize = MAX_CTX_CHARS * 4;
        let active_kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind);

        let truncate_ctx = |s: String| -> String {
            if s.chars().count() <= MAX_CTX_CHARS {
                s
            } else {
                let mut out: String = s.chars().take(MAX_CTX_CHARS).collect();
                out.push_str("\n... (上下文已截断)");
                out
            }
        };

        let truncate_label = |s: &str, max_chars: usize| -> String {
            if s.chars().count() <= max_chars {
                s.to_owned()
            } else {
                let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
                out.push('…');
                out
            }
        };

        // 1) Active Repeater tab (pick live `raw_editor` vs `head_text` via `is_inline_editable()`)
        if let Some(TabKind::Repeater(rep_id)) = active_kind
            && let Some(rep) = self.repeaters.get(&rep_id)
        {
            let inline = rep.is_inline_editable();
            let req_src = if inline {
                rep.raw_editor.as_str()
            } else {
                rep.head_text.as_str()
            };
            let first_line = req_src.lines().next().unwrap_or("REQUEST").trim();
            let label = format!("Request · {} {}", rep.host, first_line);
            let mut payload = format!(
                "[当前 Request 请求]\nTarget: {}://{}:{}\n\n{}\n",
                rep.scheme, rep.host, rep.port, req_src
            );
            if !inline && !rep.body_preview_text.is_empty() {
                payload.push_str("\n[不可变 Body 预览]\n");
                payload.push_str(&rep.body_preview_text);
                payload.push('\n');
            }
            if !rep.resp_view_text.is_empty() {
                payload.push_str("\n[最近响应]\n");
                payload.push_str(&rep.resp_view_text);
            }
            return Some(AiAttachedContext {
                label: truncate_label(&label, 42),
                payload: truncate_ctx(payload),
            });
        }

        // 2) Active Proxy intercept item
        if let Some(TabKind::Proxy) = active_kind
            && let Some(item) = self.proxy.selected_request()
        {
            let first_line = item.head_text.lines().next().unwrap_or("REQUEST").trim();
            let label = format!("Proxy · {} {}", item.target.host, first_line);
            let body_preview = if self.proxy.editor_req_id == Some(item.id) {
                if self.proxy.is_inline_editable() && !self.proxy.editor_unified.is_empty() {
                    self.proxy.editor_unified.as_str()
                } else if !self.proxy.editor_head.is_empty() {
                    self.proxy.editor_head.as_str()
                } else {
                    item.head_text.as_str()
                }
            } else {
                item.head_text.as_str()
            };
            let payload = format!(
                "[当前 Proxy 拦截请求]\nTarget: {}://{}:{}\n\n{}",
                item.target.scheme, item.target.host, item.target.port, body_preview
            );
            return Some(AiAttachedContext {
                label: truncate_label(&label, 42),
                payload: truncate_ctx(payload),
            });
        }

        // 3) Selected History record (works from any tab as fallback; cap raw prefix bytes before decoding)
        if let Some(detail) = self.history.selected_detail.as_ref() {
            let s = &detail.summary;
            let status_part = if s.status_code > 0 {
                format!(" · {}", s.status_code)
            } else {
                String::new()
            };
            let label = format!("{} {}{}{}", s.method, s.host, s.path, status_part);
            let req_slice =
                &detail.request_raw[..detail.request_raw.len().min(MAX_RAW_PREFIX_BYTES)];
            let resp_slice =
                &detail.response_raw[..detail.response_raw.len().min(MAX_RAW_PREFIX_BYTES)];
            let req_text = String::from_utf8_lossy(req_slice);
            let resp_text = String::from_utf8_lossy(resp_slice);
            let payload = format!(
                "[当前 History 流量]\nURL: {}://{}:{}{}\nStatus: {}\n\n--- Request ---\n{}\n\n--- Response ---\n{}",
                s.scheme, s.host, s.port, s.path, s.status_code, req_text, resp_text
            );
            return Some(AiAttachedContext {
                label: truncate_label(&label, 42),
                payload: truncate_ctx(payload),
            });
        }

        None
    }

    /// Toggles attaching the active HTTP flow / Repeater context to the next AI message.
    pub fn toggle_attach_ai_context(&mut self) {
        if self.ai.attached_context.is_some() {
            self.ai.attached_context = None;
            return;
        }
        if let Some(ctx) = self.capture_active_ai_context() {
            self.ai.attached_context = Some(ctx);
        } else {
            self.status_message = Some("请先在 History / Proxy / Request 中选中一条请求".to_owned());
        }
    }

    /// Returns `true` when the AI composer has non-empty text or at least one attached image.
    pub fn ai_composer_has_content(&self) -> bool {
        !self.ai.input.trim().is_empty() || !self.ai.pending_images.is_empty()
    }

    /// Attaches a clipboard screenshot/image (PNG) to the AI composer draft.
    pub fn attach_ai_clipboard_image(&mut self, image: cpui::ClipboardImage) -> bool {
        if self.ai.pending_images.len() >= MAX_AI_MESSAGE_IMAGES {
            self.ai.last_error = Some(format!("单条消息最多附带 {MAX_AI_MESSAGE_IMAGES} 张图片"));
            return false;
        }
        let (width, height) = image.size();
        let png = image.into_png();
        if png.len() > MAX_AI_IMAGE_BYTES {
            self.ai.last_error = Some(format!(
                "粘贴的图片超过 {} MiB 上限",
                MAX_AI_IMAGE_BYTES / (1024 * 1024)
            ));
            return false;
        }
        let bitmap = cpui::Bitmap::from_png(&png).ok();
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
        let size_bytes = png.len();
        self.ai.next_attachment_id = self.ai.next_attachment_id.saturating_add(1);
        let id = self.ai.next_attachment_id;
        self.ai.pending_images.push(AiImageAttachment {
            id,
            label: format!("剪贴板图片 {width}×{height}"),
            mime: "image/png".to_owned(),
            width,
            height,
            size_bytes,
            data_url: format!("data:image/png;base64,{encoded}"),
            bitmap,
        });
        self.ai.last_error = None;
        true
    }

    /// Attaches a local image file chosen from the system file dialog to the AI composer draft.
    pub fn attach_ai_image_file(&mut self, path: &Path) {
        if self.ai.pending_images.len() >= MAX_AI_MESSAGE_IMAGES {
            self.ai.last_error = Some(format!("单条消息最多附带 {MAX_AI_MESSAGE_IMAGES} 张图片"));
            return;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        let mime = match ext.as_deref() {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            Some("gif") => "image/gif",
            _ => {
                self.ai.last_error = Some("仅支持 PNG / JPG / WebP / GIF 图片".to_owned());
                return;
            }
        };
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(err) => {
                self.ai.last_error = Some(format!("读取图片失败: {err}"));
                return;
            }
        };
        if meta.len() > MAX_AI_IMAGE_BYTES as u64 {
            self.ai.last_error = Some(format!(
                "所选图片超过 {} MiB 上限",
                MAX_AI_IMAGE_BYTES / (1024 * 1024)
            ));
            return;
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                self.ai.last_error = Some(format!("读取图片失败: {err}"));
                return;
            }
        };
        let bitmap = if mime == "image/png" {
            cpui::Bitmap::from_png(&bytes).ok()
        } else {
            None
        };
        let (width, height) = bitmap.as_ref().map_or((0, 0), cpui::Bitmap::size);
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("image")
            .to_owned();
        self.ai.next_attachment_id = self.ai.next_attachment_id.saturating_add(1);
        let id = self.ai.next_attachment_id;
        self.ai.pending_images.push(AiImageAttachment {
            id,
            label,
            mime: mime.to_owned(),
            width,
            height,
            size_bytes: bytes.len(),
            data_url: format!("data:{mime};base64,{encoded}"),
            bitmap,
        });
        self.ai.last_error = None;
    }

    /// Removes one pending image attachment from the AI composer.
    pub fn remove_pending_ai_image(&mut self, image_id: u64) {
        self.ai.pending_images.retain(|img| img.id != image_id);
    }

    /// Sends the current AI sidebar input (with optional attached HTTP context and images).
    ///
    /// Supports the `/compact [focus hint]` slash command when idle. While a reply is actively
    /// streaming, this queues the follow-up prompt so the current turn finishes cleanly before
    /// automatically sending the queued prompt.
    pub fn send_ai_message(&mut self) {
        if self.ai.compacting {
            self.set_status_message("正在压缩上下文，请稍候…");
            return;
        }
        if self.ai.sending {
            self.queue_ai_message();
            return;
        }
        let prompt = self.ai.input.trim().to_owned();
        if self.ai.pending_images.is_empty()
            && self.ai.attached_context.is_none()
            && (prompt == "/compact" || prompt.starts_with("/compact "))
        {
            let focus_hint = prompt
                .strip_prefix("/compact")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            self.ai.input.clear();
            self.compact_ai_context(focus_hint);
            return;
        }
        let images = std::mem::take(&mut self.ai.pending_images);
        let mentions = std::mem::take(&mut self.ai.attached_mentions);
        if prompt.is_empty() && images.is_empty() {
            self.ai.attached_mentions = mentions;
            return;
        }
        let attached = self.ai.attached_context.take();
        self.send_ai_prompt_with_attachments(prompt, attached, mentions, images);
    }

    /// Queues the current composer input (text/images/context) to run automatically after the
    /// active streaming reply finishes.
    pub fn queue_ai_message(&mut self) {
        if !self.ai_composer_has_content() {
            return;
        }
        if self.workspace.is_none() {
            self.ai.last_error = Some("请先打开一个工作区，再使用 AI 助手".to_owned());
            return;
        }
        if !self.ai.sending {
            self.send_ai_message();
            return;
        }
        let prompt = self.ai.input.trim().to_owned();
        let attached = self.ai.attached_context.take();
        let mentions = std::mem::take(&mut self.ai.attached_mentions);
        let images = std::mem::take(&mut self.ai.pending_images);
        self.ai.input.clear();
        self.ai.next_attachment_id = self.ai.next_attachment_id.saturating_add(1);
        let id = self.ai.next_attachment_id;
        self.ai.queued_prompts.push(AiQueuedPrompt {
            id,
            prompt,
            attached_context: attached,
            attached_mentions: mentions,
            images,
        });
        self.ai.last_error = None;
    }

    /// Immediately interrupts any in-flight AI stream (preserving partial output marked as
    /// interrupted) and sends the current composer input — or the next queued prompt when the
    /// composer is empty — to steer the conversation right away.
    pub fn steer_ai_message(&mut self) {
        if self.workspace.is_none() {
            self.ai.last_error = Some("请先打开一个工作区，再使用 AI 助手".to_owned());
            return;
        }
        if self.ai_composer_has_content() {
            let prompt = self.ai.input.trim().to_owned();
            let attached = self.ai.attached_context.take();
            let mentions = std::mem::take(&mut self.ai.attached_mentions);
            let images = std::mem::take(&mut self.ai.pending_images);
            self.ai.input.clear();
            if self.ai.sending {
                self.stop_ai_chat();
            }
            self.send_ai_prompt_with_attachments(prompt, attached, mentions, images);
        } else if !self.ai.queued_prompts.is_empty() {
            let queued = self.ai.queued_prompts.remove(0);
            if self.ai.sending {
                self.stop_ai_chat();
            }
            self.send_ai_prompt_with_attachments(
                queued.prompt,
                queued.attached_context,
                queued.attached_mentions,
                queued.images,
            );
        }
    }

    /// Interrupts any in-flight AI stream and immediately sends a specific queued follow-up item.
    pub fn steer_queued_ai_message(&mut self, queued_id: u64) {
        let Some(pos) = self.ai.queued_prompts.iter().position(|q| q.id == queued_id) else {
            return;
        };
        let queued = self.ai.queued_prompts.remove(pos);
        if self.ai.sending {
            self.stop_ai_chat();
        }
        self.send_ai_prompt_with_attachments(
            queued.prompt,
            queued.attached_context,
            queued.attached_mentions,
            queued.images,
        );
    }

    /// Removes a queued follow-up prompt without sending it.
    pub fn remove_queued_ai_message(&mut self, queued_id: u64) {
        self.ai.queued_prompts.retain(|q| q.id != queued_id);
    }

    /// Sends an explicit prompt (used by starter prompt chips and [`Self::send_ai_message`]).
    pub fn send_ai_prompt(&mut self, prompt: String, attached: Option<AiAttachedContext>) {
        self.send_ai_prompt_with_images(prompt, attached, Vec::new());
    }

    /// Builds a workspace context snapshot for AI agent tools (`get_active_context` + file jail).
    pub fn build_ai_workspace_context(&self) -> Option<AiWorkspaceContext> {
        let ws = self.workspace.as_ref()?;
        let mut lines = Vec::new();
        if let Some(tab) = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
        {
            match tab.kind {
                TabKind::File(fid) => {
                    if let Some(file) = self.files.get(&fid) {
                        if file.is_scratch {
                            lines.push(format!("active_tab: scratch buffer ({})", tab.title));
                        } else {
                            let rel = file
                                .path
                                .strip_prefix(&ws.root)
                                .unwrap_or(&file.path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            lines.push(format!("active_tab: file ({rel})"));
                            if let Some(info) = self.plugin_info_for_path(&file.path) {
                                lines.push(format!("active_plugin_id: {}", info.manifest.id));
                                if let PluginStatus::Error(err) = &info.status {
                                    lines.push(format!("active_plugin_compile_error: {err}"));
                                }
                                if let Some(render_err) = self
                                    .plugin_pages
                                    .get(&info.manifest.id)
                                    .and_then(|st| st.error.as_deref())
                                {
                                    lines.push(format!("active_plugin_render_error: {render_err}"));
                                }
                            }
                        }
                    }
                }
                TabKind::Plugin(pid) => {
                    if let Some(pt) = self.plugin_tabs.get(&pid) {
                        let rel = pt
                            .entry_path
                            .strip_prefix(&ws.root)
                            .unwrap_or(&pt.entry_path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        lines.push(format!("active_tab: plugin ({rel})"));
                        if let Some(info) = self.plugin_info_for_path(&pt.bundle_dir) {
                            lines.push(format!("active_plugin_id: {}", info.manifest.id));
                            if let PluginStatus::Error(err) = &info.status {
                                lines.push(format!("active_plugin_compile_error: {err}"));
                            }
                            if let Some(render_err) = self
                                .plugin_pages
                                .get(&info.manifest.id)
                                .and_then(|st| st.error.as_deref())
                            {
                                lines.push(format!("active_plugin_render_error: {render_err}"));
                            }
                        }
                    }
                }
                TabKind::Repeater(rid) => {
                    if let Some(rep) = self.repeaters.get(&rid) {
                        if let Some(path) = rep.path.as_deref() {
                            let rel = path
                                .strip_prefix(&ws.root)
                                .unwrap_or(path)
                                .to_string_lossy()
                                .replace('\\', "/");
                            lines.push(format!("active_tab: repeater ({rel})"));
                        } else {
                            lines.push("active_tab: repeater (unsaved)".to_owned());
                        }
                    }
                }
                TabKind::Database(did) => {
                    if let Some(db) = self.databases.get(&did) {
                        let rel = db
                            .path
                            .strip_prefix(&ws.root)
                            .unwrap_or(&db.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let tbl = db.selected_table.as_deref().unwrap_or("(none)");
                        lines.push(format!("active_tab: sqlite ({rel}, table={tbl})"));
                    }
                }
                TabKind::SiteNode(sid) => {
                    if let Some(st) = self.site_tabs.get(&sid) {
                        let rel = st
                            .path
                            .strip_prefix(&ws.root)
                            .unwrap_or(&st.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        lines.push(format!("active_tab: site ({rel})"));
                    }
                }
                TabKind::History => lines.push("active_tab: history.flow".to_owned()),
                TabKind::Proxy => lines.push("active_tab: stream.proxy".to_owned()),
                TabKind::BrowserConsole => lines.push("active_tab: console.browser".to_owned()),
                TabKind::Plugins => lines.push("active_tab: plugins".to_owned()),
                TabKind::Settings => lines.push("active_tab: settings".to_owned()),
                TabKind::ReleaseNotes => lines.push("active_tab: release_notes".to_owned()),
                TabKind::Terminal(_) => lines.push("active_tab: terminal".to_owned()),
                TabKind::AiChat(cid) => {
                    if let Some(Some(p)) = self.ai_chat_tabs.get(&cid) {
                        lines.push(format!("active_tab: ai_chat ({})", p.display()));
                    } else {
                        lines.push("active_tab: ai_chat".to_owned());
                    }
                }
            }
        }
        if let Some(flow) = self.capture_active_ai_context() {
            lines.push(format!("active_flow: {}", flow.label));
        }
        let plugin_render_errors = self
            .plugin_pages
            .iter()
            .filter_map(|(id, st)| st.error.as_ref().map(|err| (id.clone(), err.clone())))
            .collect();
        Some(AiWorkspaceContext {
            workspace_root: ws.root.clone(),
            global_root: Some(self.global_dir.root.clone()),
            active_tab_summary: lines.join("\n"),
            plugin_manager: Some(Arc::clone(self.backend.plugin_manager())),
            plugin_render_errors,
            global_write_approver: None,
            notice_sink: None,
            allow_workspace_writes: self.workspace_trusted,
            permission_mode: self.ai.permission_mode,
            live_permission_mode: Some(Arc::clone(&self.ai.live_permission_mode)),
        })
    }

    /// Switches the active AI tool permission mode (`仅可查看` / `工作区内修改` / `完全权限`).
    /// Takes effect immediately even for an already-running AI turn, and auto-approves any
    /// pending confirmation dialog when switching to `FullAccess`.
    pub fn set_ai_permission_mode(&mut self, mode: crate::ai_tools::AiPermissionMode) {
        self.ai.permission_mode = mode;
        self.ai
            .live_permission_mode
            .store(mode.as_u8(), std::sync::atomic::Ordering::Release);
        if mode == crate::ai_tools::AiPermissionMode::FullAccess
            && self.ai.pending_write_approval.is_some()
        {
            self.resolve_ai_write_approval(crate::ai_tools::AiWriteApprovalDecision::AllowSession);
        }
        self.status_message = Some(format!("AI 权限模式已切换为「{}」", mode.label()));
    }

    /// Opens the AI assistant panel and dispatches a targeted repair request for a broken plugin
    /// (compile error or `render(ctx)` error) so the agent can read, edit, and `check_plugin` it.
    pub fn ask_ai_to_fix_plugin(&mut self, file_path: &Path, error: &str) {
        self.ai_panel_visible = true;
        self.ai.focus_input_requested = true;
        let rel = self
            .workspace
            .as_ref()
            .and_then(|ws| file_path.strip_prefix(&ws.root).ok())
            .unwrap_or(file_path)
            .to_string_lossy()
            .replace('\\', "/");
        let prompt = format!(
            "请修复插件 `{rel}` 的报错：\n```\n{error}\n```\n请先读取该文件，定位问题后直接修改并用 check_plugin 校验通过。"
        );
        if self.ai.sending {
            self.ai.input = prompt;
            self.status_message = Some(
                "AI 正在生成中，已将修复指令填入输入框（可按 Enter 排队或 ⌘Enter 打断插入）"
                    .to_owned(),
            );
            return;
        }
        self.send_ai_prompt_with_images(prompt, None, Vec::new());
    }

    fn next_ai_request_id(&mut self) -> u64 {
        self.ai_request_seq = self.ai_request_seq.max(self.ai.request_id).saturating_add(1);
        self.ai.request_id = self.ai_request_seq;
        self.ai_request_seq
    }

    fn bump_ai_session_gen(&mut self) {
        self.ai_session_gen_seq = self.ai_session_gen_seq.saturating_add(1);
        self.ai.session_gen = self.ai_session_gen_seq;
        self.ai.save_in_flight = false;
        self.ai.save_pending = false;
    }

    fn finalize_incomplete_ai_tool_calls(messages: &mut [AiChatMessage]) {
        for msg in messages {
            for tc in &mut msg.tool_calls {
                if !tc.done {
                    tc.done = true;
                    tc.ok = false;
                    if tc.output_preview.is_empty() {
                        tc.output_preview = "已中断".to_owned();
                    }
                }
            }
        }
    }

    /// Starts a fresh empty AI conversation session while preserving any running agent turn
    /// in `background_sessions` (so opening a new chat never cancels live work).
    pub fn new_ai_session(&mut self) {
        self.park_active_ai_session_if_busy();
        self.ai.global_write_approved_for_session = false;
        self.ai.external_read_approved_for_session = false;
        self.ai.active_session_id = None;
        self.ai.active_chat_path = None;
        self.bump_ai_session_gen();
        self.ai.messages.clear();
        self.ai.input.clear();
        self.ai.attached_context = None;
        self.ai.attached_mentions.clear();
        self.ai.pending_images.clear();
        self.ai.queued_prompts.clear();
        self.ai.last_error = None;
        self.ai.plugin_draft = None;
        self.ai.sending = false;
        self.ai.thinking_started_at = None;
        self.ai.last_usage_tokens = None;
        self.ai.last_usage_msg_count = 0;
        self.ai.compacting = false;
        self.ai.compact_earlier_expanded = false;
        self.ai.compact_notice = None;
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.ai.pending_after_compact = None;
        self.ai.last_checkpoint_at = None;
        self.ai.focus_input_requested = true;
        self.next_ai_request_id();
        // If the active main tab is an AiChat tab, reset it to a fresh unsaved slot bound to
        // this new session_gen.
        if let Some(tid) = self.active_tab_id
            && let Some(slot) = self.ai_chat_tabs.get_mut(&tid)
        {
            *slot = None;
            self.ai_chat_tab_gens.insert(tid, self.ai.session_gen);
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
                tab.title = "AI 对话".to_owned();
            }
        }
    }

    /// Switches to a persisted historical AI session by ID, loading its `.chat` JSONL messages
    /// asynchronously (or restoring it live from `background_sessions` if running).
    pub fn select_ai_session(&mut self, session_id: i64) {
        let Some(path) = self.ai.session_paths.get(&session_id).cloned() else {
            return;
        };
        self.select_ai_chat_file(path.clone());
        if let Some(tid) = self.active_tab_id
            && let Some(slot) = self.ai_chat_tabs.get_mut(&tid)
        {
            *slot = Some(path.clone());
            self.ai_chat_tab_gens.insert(tid, self.ai.session_gen);
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tid) {
                tab.title = title_from_chat_path(&path);
            }
        }
    }

    /// Deletes a persisted `.chat` JSONL AI session file from `<workspace>/.floatsuite/chat/`.
    pub fn delete_ai_session(&mut self, session_id: i64) {
        let path = self.ai.session_paths.remove(&session_id);
        let mut cancel_reqs = Vec::new();
        self.ai.background_sessions.retain(|bg| {
            let matches = bg.active_session_id == Some(session_id)
                || path
                    .as_deref()
                    .is_some_and(|p| bg.active_chat_path.as_deref() == Some(p));
            if matches {
                cancel_reqs.push(bg.request_id);
                false
            } else {
                true
            }
        });
        for req_id in cancel_reqs {
            self.backend.cancel_ai_chat_request(req_id);
            if self
                .ai
                .pending_write_approval
                .as_ref()
                .is_some_and(|p| p.request_id == req_id)
            {
                self.resolve_ai_write_approval(crate::ai_tools::AiWriteApprovalDecision::Deny);
            }
        }
        if self.ai.active_session_id == Some(session_id) {
            let active_req = self.ai.request_id;
            self.backend.cancel_ai_chat_request(active_req);
            if self
                .ai
                .pending_write_approval
                .as_ref()
                .is_some_and(|p| p.request_id == active_req)
            {
                self.resolve_ai_write_approval(crate::ai_tools::AiWriteApprovalDecision::Deny);
            }
            self.ai.sending = false;
            self.ai.compacting = false;
            self.ai.save_in_flight = false;
            self.ai.save_pending = false;
            self.new_ai_session();
        }
        self.ai.sessions.retain(|s| s.id != session_id);
        if let Some(p) = path {
            self.ai.chat_files.retain(|f| f.path != p);
            self.close_tabs_under(&p);
            self.backend.delete_ai_session(p);
        }
    }

    fn derive_ai_session_title_from(messages: &[AiChatMessage]) -> String {
        if let Some(first_user) = messages.iter().find(|m| m.role == AiRole::User) {
            let clean = first_user
                .content
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            if !clean.is_empty() {
                let mut title: String = clean.chars().take(28).collect();
                if clean.chars().count() > 28 {
                    title.push('…');
                }
                return title;
            }
            if !first_user.images.is_empty() {
                return "图片对话".to_owned();
            }
        }
        "新会话".to_owned()
    }

    fn derive_ai_session_title(&self) -> String {
        Self::derive_ai_session_title_from(&self.ai.messages)
    }

    fn serialize_persisted_ai_messages(
        messages: &[AiChatMessage],
        mark_in_flight_interrupted: bool,
    ) -> Vec<PersistedAiMessage> {
        let last_idx = messages.len().saturating_sub(1);
        messages
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.role == AiRole::User
                    || m.role == AiRole::Compact
                    || !m.content.trim().is_empty()
                    || !m.reasoning.trim().is_empty()
                    || !m.tool_calls.is_empty()
            })
            .map(|(idx, m)| PersistedAiMessage {
                role: match m.role {
                    AiRole::User => "user".to_owned(),
                    AiRole::Assistant => "assistant".to_owned(),
                    AiRole::Compact => "compact".to_owned(),
                },
                content: m.content.clone(),
                reasoning: m.reasoning.clone(),
                thinking_secs: m.thinking_secs,
                context_label: m.context_label.clone(),
                wire_content: m.wire_content.clone(),
                images: m
                    .images
                    .iter()
                    .map(|img| PersistedAiImage {
                        id: img.id,
                        label: img.label.clone(),
                        mime: img.mime.clone(),
                        width: img.width,
                        height: img.height,
                        size_bytes: img.size_bytes,
                        data_url: img.data_url.clone(),
                    })
                    .collect(),
                tool_calls: m
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        let done = if mark_in_flight_interrupted { true } else { tc.done };
                        let ok = if mark_in_flight_interrupted && !tc.done {
                            false
                        } else {
                            tc.ok
                        };
                        let output_preview =
                            if mark_in_flight_interrupted && !tc.done && tc.output_preview.is_empty()
                            {
                                "已中断".to_owned()
                            } else {
                                tc.output_preview.clone()
                            };
                        PersistedAiToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            summary: tc.summary.clone(),
                            output_preview,
                            output_detail: tc.output_detail.clone(),
                            ok,
                            done,
                        }
                    })
                    .collect(),
                interrupted: m.interrupted
                    || (mark_in_flight_interrupted && idx == last_idx && m.role == AiRole::Assistant),
                compacted_count: m.compacted_count,
                created_at: m.created_at,
            })
            .collect()
    }

    fn persist_current_ai_session(&mut self) {
        if self.workspace.is_none() || self.ai.messages.is_empty() {
            return;
        }
        if self.ai.save_in_flight {
            // Coalesce overlapping saves until the active create/save returns with its `session_id`
            // so rapid calls never create duplicate files for the same fresh session.
            self.ai.save_pending = true;
            return;
        }
        let persisted = Self::serialize_persisted_ai_messages(&self.ai.messages, false);
        if persisted.is_empty() {
            return;
        }
        if let Some(active_path) = self.ai.active_chat_path.as_ref()
            && self.ai.corrupt_chat_paths.contains(active_path)
        {
            self.set_status_message(
                "当前对话文件存在损坏行，已阻止自动覆写以防数据丢失，请新建对话或手动修复",
            );
            return;
        }
        let title = self.derive_ai_session_title();
        self.ai.save_in_flight = true;
        self.ai.save_pending = false;
        self.ai.last_checkpoint_at = Some(Instant::now());
        self.backend.save_ai_session(
            self.ai.active_chat_path.clone(),
            self.ai.session_gen,
            title,
            persisted,
        );
    }

    fn persist_parked_ai_session(&mut self, idx: usize) {
        if self.workspace.is_none() {
            return;
        }
        let Some(bg) = self.ai.background_sessions.get_mut(idx) else {
            return;
        };
        if bg.messages.is_empty() {
            return;
        }
        if bg.save_in_flight {
            bg.save_pending = true;
            return;
        }
        if let Some(active_path) = bg.active_chat_path.as_ref()
            && self.ai.corrupt_chat_paths.contains(active_path)
        {
            return;
        }
        let persisted = Self::serialize_persisted_ai_messages(&bg.messages, false);
        if persisted.is_empty() {
            return;
        }
        let title = Self::derive_ai_session_title_from(&bg.messages);
        let existing_path = bg.active_chat_path.clone();
        let session_gen = bg.session_gen;
        bg.save_in_flight = true;
        bg.save_pending = false;
        bg.last_checkpoint_at = Some(Instant::now());
        self.backend
            .save_ai_session(existing_path, session_gen, title, persisted);
    }

    /// Writes a throttled incremental `.chat` checkpoint during live streaming so closing the
    /// window/app mid-turn preserves tool calls, thinking, and partial assistant output.
    fn maybe_checkpoint_active_ai_session(&mut self, force: bool) {
        if !force
            && self
                .ai
                .last_checkpoint_at
                .is_some_and(|t| t.elapsed() < AI_LIVE_CHECKPOINT_INTERVAL)
        {
            return;
        }
        self.persist_current_ai_session();
    }

    fn maybe_checkpoint_parked_ai_session(&mut self, idx: usize, force: bool) {
        let due = force
            || self
                .ai
                .background_sessions
                .get(idx)
                .and_then(|bg| bg.last_checkpoint_at)
                .is_none_or(|t| t.elapsed() >= AI_LIVE_CHECKPOINT_INTERVAL);
        if due {
            self.persist_parked_ai_session(idx);
        }
    }

    /// Synchronously flushes any active or background running AI session to disk right before
    /// app shutdown (`Drop`) or workspace switch (`open_workspace`).
    pub fn flush_all_running_ai_sessions_sync(&mut self) {
        let Some(chat_dir) = self.workspace.as_ref().map(|ws| ws.chat_dir()) else {
            return;
        };
        if (self.ai.sending || self.ai.compacting || self.ai.save_in_flight || self.ai.save_pending)
            && !self.ai.messages.is_empty()
            && self
                .ai
                .active_chat_path
                .as_ref()
                .is_none_or(|p| !self.ai.corrupt_chat_paths.contains(p))
        {
            let persisted = Self::serialize_persisted_ai_messages(
                &self.ai.messages,
                self.ai.sending,
            );
            if !persisted.is_empty() {
                let title = self.derive_ai_session_title();
                let _ = BackendBridge::save_ai_session_to_disk(
                    &chat_dir,
                    self.ai.active_chat_path.as_deref(),
                    &title,
                    persisted,
                );
            }
        }
        for bg in &self.ai.background_sessions {
            if (bg.is_busy() || bg.has_pending_io())
                && !bg.messages.is_empty()
                && bg
                    .active_chat_path
                    .as_ref()
                    .is_none_or(|p| !self.ai.corrupt_chat_paths.contains(p))
            {
                let persisted =
                    Self::serialize_persisted_ai_messages(&bg.messages, bg.sending);
                if !persisted.is_empty() {
                    let title = Self::derive_ai_session_title_from(&bg.messages);
                    let _ = BackendBridge::save_ai_session_to_disk(
                        &chat_dir,
                        bg.active_chat_path.as_deref(),
                        &title,
                        persisted,
                    );
                }
            }
        }
    }

    fn warn_corrupt_chat_file(&mut self, path: &Path, corrupt_lines: usize) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let msg = format!(
            "对话文件 {name} 存在 {corrupt_lines} 行损坏记录，已跳过损坏行并阻止自动覆写以防数据丢失"
        );
        self.set_status_message(msg.clone());
        let click_target = self
            .workspace
            .as_ref()
            .and_then(|ws| path.strip_prefix(&ws.root).ok())
            .map(|rel| NoticeActionTarget::OpenFile {
                rel_path: rel.to_string_lossy().replace('\\', "/"),
            });
        self.push_notice_item(
            Some(format!("corrupt_chat:{}", path.display())),
            None,
            None,
            "AI 对话".to_owned(),
            "对话文件存在损坏行".to_owned(),
            msg,
            NoticeTone::Warning,
            Some("AI".to_owned()),
            None,
            Vec::new(),
            click_target,
            false,
            Some(8_000),
            true,
        );
    }

    fn hydrate_persisted_ai_messages(&mut self, rows: Vec<PersistedAiMessage>) {
        self.ai.messages.clear();
        let mut next_id = self.ai.next_msg_id;
        let mut next_att = self.ai.next_attachment_id;
        for row in rows {
            next_id = next_id.saturating_add(1);
            let role = if row.role.eq_ignore_ascii_case("user") {
                AiRole::User
            } else if row.role.eq_ignore_ascii_case("compact") {
                AiRole::Compact
            } else {
                AiRole::Assistant
            };
            let images: Vec<AiImageAttachment> = row
                .images
                .into_iter()
                .map(|img| {
                    next_att = next_att.max(img.id).saturating_add(1);
                    let bitmap = if img.mime == "image/png" {
                        img.data_url
                            .strip_prefix("data:image/png;base64,")
                            .and_then(|b64| {
                                base64::Engine::decode(
                                    &base64::engine::general_purpose::STANDARD,
                                    b64,
                                )
                                .ok()
                            })
                            .and_then(|bytes| cpui::Bitmap::from_png(&bytes).ok())
                    } else {
                        None
                    };
                    AiImageAttachment {
                        id: img.id,
                        label: img.label,
                        mime: img.mime,
                        width: img.width,
                        height: img.height,
                        size_bytes: img.size_bytes,
                        data_url: img.data_url,
                        bitmap,
                    }
                })
                .collect();
            let tool_calls: Vec<AiToolCallStep> = row
                .tool_calls
                .into_iter()
                .map(|tc| {
                    let ok = if tc.done { tc.ok } else { false };
                    let output_preview = if !tc.done && tc.output_preview.is_empty() {
                        "已中断".to_owned()
                    } else {
                        tc.output_preview
                    };
                    AiToolCallStep {
                        id: tc.id,
                        name: tc.name,
                        summary: tc.summary,
                        output_preview,
                        output_detail: tc.output_detail,
                        ok,
                        done: true,
                    }
                })
                .collect();
            self.ai.messages.push(AiChatMessage {
                id: next_id,
                role,
                content: row.content,
                reasoning: row.reasoning,
                thinking_secs: row.thinking_secs,
                reasoning_expanded: false,
                context_label: row.context_label,
                wire_content: row.wire_content,
                images,
                tool_calls,
                interrupted: row.interrupted,
                compacted_count: row.compacted_count,
                compact_expanded: false,
                created_at: row.created_at,
            });
        }
        self.ai.next_msg_id = next_id;
        self.ai.next_attachment_id = next_att;
        self.ai.compact_earlier_expanded = false;
        self.ai.scroll_to_bottom_requested = true;
    }

    /// Sends an explicit prompt with optional attached HTTP context and image attachments.
    ///
    /// If `auto_compact_percent > 0` and the projected context usage reaches the configured
    /// threshold with at least 6 uncompacted messages, automatically compacts earlier turns
    /// first and then seamlessly dispatches the pending user turn.
    pub fn send_ai_prompt_with_images(
        &mut self,
        prompt: String,
        attached: Option<AiAttachedContext>,
        images: Vec<AiImageAttachment>,
    ) {
        self.send_ai_prompt_with_attachments(prompt, attached, Vec::new(), images);
    }

    /// Sends an explicit prompt with optional attached HTTP context, `@` file/folder mentions,
    /// and image attachments.
    pub fn send_ai_prompt_with_attachments(
        &mut self,
        prompt: String,
        attached: Option<AiAttachedContext>,
        attached_mentions: Vec<String>,
        images: Vec<AiImageAttachment>,
    ) {
        if self.ai.sending || self.ai.compacting {
            return;
        }
        self.ai.compact_notice = None;
        let eff = self.effective_config();
        let auto_pct = eff.ai_auto_compact_percent.min(95);
        if auto_pct > 0 && self.ai_uncompacted_message_count() >= 6 {
            let usage = self.ai_context_usage();
            let limit = usage.limit_tokens.unwrap_or(128_000).max(1);
            let threshold = limit.saturating_mul(u64::from(auto_pct)) / 100;
            let extra_tokens = estimate_tokens(&prompt)
                + attached
                    .as_ref()
                    .map_or(0, |c| estimate_tokens(&c.payload))
                + (images.len() as u64) * ESTIMATED_TOKENS_PER_IMAGE;
            let projected = usage.total_tokens.saturating_add(extra_tokens);
            if projected >= threshold {
                self.ai.input.clear();
                self.ai.pending_after_compact = Some(PendingAiTurnAfterCompact {
                    prompt,
                    attached_context: attached,
                    attached_mentions,
                    images,
                });
                self.start_ai_compaction(None, true);
                return;
            }
        }
        self.send_ai_prompt_with_images_inner(prompt, attached, attached_mentions, images);
    }

    fn send_ai_prompt_with_images_inner(
        &mut self,
        prompt: String,
        attached: Option<AiAttachedContext>,
        attached_mentions: Vec<String>,
        images: Vec<AiImageAttachment>,
    ) {
        if self.ai.sending {
            return;
        }
        let cfg = self.build_ai_chat_config();
        let (invoked_skills, prompt_after_skill) = if prompt.contains("/skill:") {
            self.refresh_loaded_skills();
            let ws_root = self.workspace.as_ref().map(|w| w.root.as_path());
            match floatsuite_core::agent_resources::expand_skill_commands(
                &prompt,
                &self.ai.loaded_skills,
                &self.global_dir.root,
                ws_root,
            ) {
                Some((skill_names, expanded)) => (skill_names, expanded),
                None => (Vec::new(), prompt.clone()),
            }
        } else {
            (Vec::new(), prompt.clone())
        };
        let prompt_for_wire = match self.workspace.as_ref() {
            Some(ws) if !attached_mentions.is_empty() || prompt_after_skill.contains('@') => {
                crate::ai_tools::expand_prompt_file_mentions_with_attached(
                    &ws.root,
                    Some(&self.global_dir.root),
                    &attached_mentions,
                    &prompt_after_skill,
                )
            }
            _ => prompt_after_skill,
        };
        let mention_label = (!attached_mentions.is_empty()).then(|| {
            attached_mentions
                .iter()
                .map(|m| {
                    let is_dir = m.ends_with('/');
                    let t = m.trim_end_matches('/');
                    let base = t.rsplit('/').next().unwrap_or(t);
                    if is_dir {
                        format!("@{base}/")
                    } else {
                        format!("@{base}")
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
        });
        let skill_label = (!invoked_skills.is_empty())
            .then(|| format!("技能: {}", invoked_skills.join(", ")));
        let (context_label, wire_content) = match attached {
            Some(ctx) => {
                let wire = if prompt_for_wire.is_empty() {
                    ctx.payload
                } else {
                    format!("{}\n\n{}", ctx.payload, prompt_for_wire)
                };
                let mut parts = vec![ctx.label];
                if let Some(sl) = skill_label {
                    parts.push(sl);
                }
                if let Some(ml) = mention_label {
                    parts.push(ml);
                }
                (Some(parts.join("  ·  ")), wire)
            }
            None => {
                let mut parts = Vec::new();
                if let Some(sl) = skill_label {
                    parts.push(sl);
                }
                if let Some(ml) = mention_label {
                    parts.push(ml);
                }
                let label = (!parts.is_empty()).then(|| parts.join("  ·  "));
                (label, prompt_for_wire)
            }
        };
        self.ai.next_msg_id = self.ai.next_msg_id.saturating_add(1);
        let user_id = self.ai.next_msg_id;
        self.ai.messages.push(AiChatMessage {
            id: user_id,
            role: AiRole::User,
            content: prompt,
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label,
            wire_content,
            images,
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        self.ai.input.clear();
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.persist_current_ai_session();
        self.dispatch_ai_stream(cfg);
    }

    /// Sends a concise follow-up turn to continue work after hitting `max_tool_rounds` or
    /// `finish_reason == "length"`.
    pub fn continue_ai_after_limit(&mut self) {
        if self.ai.sending || self.ai.compacting {
            return;
        }
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.send_ai_prompt(
            "请继续执行未完成的步骤，直到任务完成并给出简洁总结。".to_owned(),
            None,
        );
    }

    /// Manually triggers AI context compaction (`/compact` command or context popover button).
    pub fn compact_ai_context(&mut self, focus_hint: Option<String>) {
        if self.ai.sending || self.ai.compacting {
            return;
        }
        if self.workspace.is_none() {
            self.ai.last_error = Some("请先打开一个工作区，再压缩对话上下文".to_owned());
            return;
        }
        if self.ai_uncompacted_message_count() < 2 {
            self.set_status_message("当前未压缩消息不足 2 条，无需压缩上下文");
            return;
        }
        self.start_ai_compaction(focus_hint, false);
    }

    /// Toggles expand/collapse of a specific `AiRole::Compact` summary card.
    pub fn toggle_ai_compact_summary(&mut self, msg_id: u64) {
        if let Some(msg) = self
            .ai
            .messages
            .iter_mut()
            .find(|m| m.id == msg_id && m.role == AiRole::Compact)
        {
            msg.compact_expanded = !msg.compact_expanded;
        }
    }

    /// Toggles visibility of messages strictly before the latest compact checkpoint.
    pub fn toggle_ai_compact_earlier(&mut self) {
        self.ai.compact_earlier_expanded = !self.ai.compact_earlier_expanded;
    }

    fn start_ai_compaction(&mut self, focus_hint: Option<String>, auto: bool) {
        let uncompacted = self.ai_uncompacted_message_count();
        if uncompacted < 2 {
            if let Some(pending) = self.ai.pending_after_compact.take() {
                self.send_ai_prompt_with_images_inner(
                    pending.prompt,
                    pending.attached_context,
                    pending.attached_mentions,
                    pending.images,
                );
            }
            return;
        }

        // Keep 2–4 recent tail messages when >= 6 uncompacted messages exist; when manually
        // compacting a shorter conversation (2..6 messages), compact all of them cleanly.
        let mut keep_tail = if uncompacted >= 8 {
            4
        } else if uncompacted >= 6 || auto {
            2
        } else {
            0
        };
        if keep_tail > 0 {
            let cut = self.ai.messages.len().saturating_sub(keep_tail);
            // Prefer starting the kept tail on a User message when adjacent.
            if cut > 0
                && self.ai.messages.get(cut).is_some_and(|m| m.role == AiRole::Assistant)
                && self.ai.messages.get(cut - 1).is_some_and(|m| m.role == AiRole::User)
                && keep_tail + 1 < uncompacted
            {
                keep_tail += 1;
            }
        }
        let cut_idx = self.ai.messages.len().saturating_sub(keep_tail);
        let slice_start = self.latest_compact_index().unwrap_or(0);
        if cut_idx <= slice_start {
            if let Some(pending) = self.ai.pending_after_compact.take() {
                self.send_ai_prompt_with_images_inner(
                    pending.prompt,
                    pending.attached_context,
                    pending.attached_mentions,
                    pending.images,
                );
            }
            return;
        }

        let to_summarize = &self.ai.messages[slice_start..cut_idx];
        let compacted_total_count = self.ai.messages[..cut_idx]
            .iter()
            .filter(|m| m.role != AiRole::Compact)
            .count();

        let mut transcript = String::new();
        let mut tokens_before = 0u64;
        for msg in to_summarize {
            let body = if msg.role == AiRole::User && !msg.wire_content.is_empty() {
                msg.wire_content.as_str()
            } else {
                msg.content.as_str()
            };
            tokens_before += estimate_tokens(body) + (msg.images.len() as u64) * ESTIMATED_TOKENS_PER_IMAGE + 4;
            let role_tag = match msg.role {
                AiRole::User => "用户",
                AiRole::Assistant => "助手",
                AiRole::Compact => "先前上下文摘要",
            };
            transcript.push_str(&format!("### {role_tag}\n"));
            if !msg.tool_calls.is_empty() {
                let tools: Vec<String> = msg
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        let status = if tc.ok { "ok" } else { "err" };
                        format!("{} ({status})", tc.summary)
                    })
                    .collect();
                transcript.push_str(&format!("工具调用: {}\n", tools.join("; ")));
            }
            let snippet: String = body.chars().take(4_000).collect();
            transcript.push_str(&snippet);
            if body.chars().count() > 4_000 {
                transcript.push_str("\n...(已截断)");
            }
            transcript.push_str("\n\n");
        }

        let fallback_summary = Self::build_local_compact_summary(to_summarize, compacted_total_count);
        let mut user_prompt = String::from(
            "请将以下较早的对话内容压缩为一份精炼、结构化的中文上下文摘要，供后续对话无损续接：\n\
             必须保留：\n\
             1. 用户核心目标与约束\n\
             2. 已修改或创建的文件/插件路径与关键改动\n\
             3. 已做出的技术决策与发现的根因/报错\n\
             4. 尚未完成的下一步事项\n\
             请直接输出 Markdown 摘要正文，不要寒暄。",
        );
        if let Some(hint) = focus_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            user_prompt.push_str(&format!("\n\n额外重点关注：{hint}"));
        }
        user_prompt.push_str("\n\n---\n\n");
        user_prompt.push_str(&transcript);

        let summarize_messages = vec![
            AiWireMessage {
                role: "system".to_owned(),
                text: "你是 FloatSuite 的上下文压缩专家。输出紧凑、准确、可直接用于续接工程与抓包调试任务的结构化中文摘要。".to_owned(),
                images: Vec::new(),
            },
            AiWireMessage {
                role: "user".to_owned(),
                text: user_prompt,
                images: Vec::new(),
            },
        ];

        self.ai.compact_request_id = self.ai.compact_request_id.saturating_add(1);
        let req_id = self.ai.compact_request_id;
        let session_gen = self.ai.session_gen;
        let cfg = self.build_ai_chat_config();
        self.ai.compacting = true;
        self.ai.last_error = None;
        self.backend.compact_ai_context(
            req_id,
            session_gen,
            cfg,
            summarize_messages,
            fallback_summary,
            auto,
            compacted_total_count,
            keep_tail,
            tokens_before,
        );
    }

    fn build_local_compact_summary(slice: &[AiChatMessage], compacted_count: usize) -> String {
        let mut lines = vec![
            format!("### 上下文摘要（本地整理 · 覆盖 {compacted_count} 条消息）"),
        ];
        for msg in slice {
            let tag = match msg.role {
                AiRole::User => "用户",
                AiRole::Assistant => "助手",
                AiRole::Compact => "先前摘要",
            };
            let first = msg
                .content
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            if !first.is_empty() {
                let snippet: String = first.chars().take(140).collect();
                lines.push(format!("- **{tag}**: {snippet}"));
            }
            for tc in msg.tool_calls.iter().take(4) {
                lines.push(format!(
                    "  - 工具 `{}`: {} ({})",
                    tc.name,
                    tc.summary,
                    if tc.ok { "成功" } else { "失败" }
                ));
            }
            if lines.len() >= 18 {
                break;
            }
        }
        lines.join("\n")
    }

    /// Regenerates the last assistant turn using the preceding conversation history.
    pub fn regenerate_last_ai_message(&mut self) {
        if self.ai.sending || self.ai.compacting {
            return;
        }
        if matches!(self.ai.messages.last(), Some(m) if m.role == AiRole::Assistant) {
            self.ai.messages.pop();
        }
        if !matches!(self.ai.messages.last(), Some(m) if m.role == AiRole::User) {
            return;
        }
        let cfg = self.build_ai_chat_config();
        self.ai.hit_tool_round_limit = false;
        self.ai.last_rounds_used = 0;
        self.ai.truncated_by_length = false;
        self.dispatch_ai_stream(cfg);
    }

    /// Builds the OpenAI-compatible wire message list for the current conversation.
    ///
    /// When a compact checkpoint exists, includes ONLY the latest compact summary (as a
    /// structured context handoff message) plus messages AFTER it — never resending messages
    /// prior to the checkpoint.
    pub fn build_ai_wire_messages(&mut self) -> Vec<AiWireMessage> {
        let system_prompt = self.active_ai_system_prompt();
        let mut api_messages: Vec<AiWireMessage> = Vec::new();
        api_messages.push(AiWireMessage {
            role: "system".to_owned(),
            text: system_prompt,
            images: Vec::new(),
        });

        let tail_slice: &[AiChatMessage] = match self.latest_compact_index() {
            Some(cidx) => {
                let compact_msg = &self.ai.messages[cidx];
                api_messages.push(AiWireMessage {
                    role: "system".to_owned(),
                    text: format!(
                        "[较早对话上下文压缩摘要（已压缩 {} 条消息，请基于此上下文继续）]\n\n{}",
                        compact_msg.compacted_count, compact_msg.content
                    ),
                    images: Vec::new(),
                });
                let tail_start = (cidx + 1).max(self.ai.messages.len().saturating_sub(24));
                &self.ai.messages[tail_start..]
            }
            None => {
                let start = self.ai.messages.len().saturating_sub(24);
                &self.ai.messages[start..]
            }
        };

        for msg in tail_slice {
            let role = match msg.role {
                AiRole::User => "user",
                AiRole::Assistant => "assistant",
                AiRole::Compact => continue,
            };
            let text = if msg.role == AiRole::User && !msg.wire_content.is_empty() {
                msg.wire_content.clone()
            } else {
                msg.content.clone()
            };
            let images = msg
                .images
                .iter()
                .map(|img| AiWireImage {
                    data_url: img.data_url.clone(),
                })
                .collect();
            api_messages.push(AiWireMessage {
                role: role.to_owned(),
                text,
                images,
            });
        }
        api_messages
    }

    fn dispatch_ai_stream(&mut self, cfg: AiChatConfig) {
        let api_messages = self.build_ai_wire_messages();
        self.ai.next_msg_id = self.ai.next_msg_id.saturating_add(1);
        let assistant_id = self.ai.next_msg_id;
        self.ai.messages.push(AiChatMessage {
            id: assistant_id,
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: true,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        self.ai.last_error = None;
        self.ai.plugin_draft = None;
        self.ai.sending = true;
        self.ai.scroll_to_bottom_requested = true;
        self.ai.thinking_started_at = Some(std::time::Instant::now());
        let request_id = self.next_ai_request_id();
        let workspace_ctx = self.build_ai_workspace_context();
        self.backend
            .send_ai_chat(request_id, cfg, api_messages, workspace_ctx);
    }

    /// Resolves any pending global-plugin write or external-read confirmation dialog, waking the
    /// waiting AI tool.
    pub fn resolve_ai_write_approval(
        &mut self,
        decision: crate::ai_tools::AiWriteApprovalDecision,
    ) {
        self.ai.write_approval_dialog_open_pending = false;
        if let Some(pending) = self.ai.pending_write_approval.take() {
            if decision == crate::ai_tools::AiWriteApprovalDecision::AllowSession {
                let is_ext_read =
                    pending.request.kind == crate::ai_tools::AiApprovalKind::ExternalRead;
                if pending.request_id == self.ai.request_id {
                    if is_ext_read {
                        self.ai.external_read_approved_for_session = true;
                    } else {
                        self.ai.global_write_approved_for_session = true;
                    }
                } else if let Some(bg) = self
                    .ai
                    .background_sessions
                    .iter_mut()
                    .find(|b| b.request_id == pending.request_id)
                {
                    if is_ext_read {
                        bg.external_read_approved_for_session = true;
                    } else {
                        bg.global_write_approved_for_session = true;
                    }
                }
            }
            let _ = pending.reply_tx.send(decision);
        }
    }

    /// Stops an in-flight AI streaming response immediately, keeping any partial output received.
    pub fn stop_ai_chat(&mut self) {
        let active_req_id = self.ai.request_id;
        if self
            .ai
            .pending_write_approval
            .as_ref()
            .is_some_and(|p| p.request_id == active_req_id)
        {
            self.resolve_ai_write_approval(crate::ai_tools::AiWriteApprovalDecision::Deny);
        }
        if !self.ai.sending {
            return;
        }
        self.backend.cancel_ai_chat_request(active_req_id);
        self.ai.sending = false;
        let thinking_elapsed = self
            .ai
            .thinking_started_at
            .take()
            .map(|t| t.elapsed().as_secs_f32());
        self.next_ai_request_id();
        Self::finalize_incomplete_ai_tool_calls(&mut self.ai.messages);
        if let Some(last) = self.ai.messages.last()
            && last.role == AiRole::Assistant
            && last.content.trim().is_empty()
            && last.reasoning.trim().is_empty()
            && last.tool_calls.is_empty()
        {
            self.ai.messages.pop();
        } else if let Some(last) = self.ai.messages.last_mut()
            && last.role == AiRole::Assistant
        {
            last.interrupted = true;
            if !last.reasoning.is_empty() && last.thinking_secs.is_none() {
                last.thinking_secs = thinking_elapsed;
                last.reasoning_expanded = false;
            }
            self.ai.plugin_draft = extract_ai_plugin_draft(&last.content);
        }
        self.persist_current_ai_session();
    }

    /// Clears the current AI conversation (starts a fresh unsaved session while preserving older
    /// saved sessions unless explicitly deleted in the history popover).
    pub fn clear_ai_chat(&mut self) {
        self.new_ai_session();
    }

    /// Saves a specific AI-generated plugin file into `.floatsuite/plugins/`, opens it in the
    /// editor, and hot-reloads workspace plugins.
    pub fn save_ai_plugin_code(&mut self, file_name: &str, source: &str) {
        let result = match self.workspace.as_ref() {
            Some(ws) => ws
                .write_workspace_plugin(file_name, source)
                .map(|path| (path, ws.plugins_dir())),
            None => {
                self.ai.last_error = Some("请先打开一个工作区，再保存插件".to_owned());
                return;
            }
        };
        match result {
            Ok((path, plugin_dir)) => {
                self.ai.plugin_draft = None;
                self.ai.last_error = None;
                self.refresh_file_tree();
                self.tree_expanded.insert(plugin_dir);
                self.reload_plugins();
                if let Some(bundle) = bundle_dir_for_entry(&path) {
                    self.open_plugin_bundle_tab(bundle);
                } else {
                    self.open_file_tab(path.clone());
                }
                self.status_message = Some(format!(
                    "已保存 AI 插件并热重载: {}",
                    bundle_dir_for_entry(&path)
                        .as_deref()
                        .map(file_label)
                        .unwrap_or_else(|| file_label(&path))
                ));
            }
            Err(err) => {
                self.ai.last_error = Some(format!("保存 AI 插件失败: {err}"));
            }
        }
    }

    /// Saves the plugin code block from the latest AI reply into `.floatsuite/plugins/`, opens it
    /// in the editor, and hot-reloads workspace plugins.
    pub fn save_ai_plugin_draft(&mut self) {
        let Some(draft) = self.ai.plugin_draft.clone() else {
            return;
        };
        self.save_ai_plugin_code(&draft.file_name, &draft.source);
    }

    /// Creates a new `.plugin/` bundle from `builtin_templates()[template_idx]` inside
    /// `.floatsuite/plugins/` (or global dir), opens it, and triggers hot-reload.
    pub fn create_plugin_from_template(&mut self, template_idx: usize) {
        let Some(tpl) = builtin_templates().get(template_idx) else {
            return;
        };
        let target_dir = if let Some(ws) = &self.workspace {
            ws.plugins_dir()
        } else {
            self.backend.plugin_manager().global_dir().to_path_buf()
        };
        if let Err(err) = fs::create_dir_all(&target_dir) {
            self.status_message = Some(format!("创建插件目录失败: {err}"));
            return;
        }
        let mut dest = target_dir.join(&tpl.bundle_name);
        if dest.exists() {
            let stem = tpl
                .bundle_name
                .strip_suffix(".plugin")
                .unwrap_or(&tpl.id);
            for idx in 2u32..=1000 {
                let candidate = target_dir.join(format!("{stem}-{idx}.plugin"));
                if !candidate.exists() {
                    dest = candidate;
                    break;
                }
            }
        }
        let override_id = dest
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| *s != tpl.id)
            .map(ToOwned::to_owned);
        if let Err(err) = extract_builtin_plugin(tpl, &dest, override_id.as_deref()) {
            self.status_message = Some(format!("写入插件模板失败: {err}"));
            return;
        }
        self.refresh_file_tree();
        self.tree_expanded.insert(target_dir);
        self.open_path(dest.clone());
        self.reload_plugins();
        self.status_message = Some(format!("已创建插件模板: {}", file_label(&dest)));
    }

    /// Restores missing built-in global plugins into `~/.floatsuite/plugins/` without overwriting
    /// user-modified bundles, then refreshes the global tree and plugin catalog.
    pub fn restore_builtin_plugins(&mut self) {
        match self.global_dir.restore_builtin_plugins(false) {
            Ok(report) => {
                self.refresh_file_tree();
                self.reload_plugins();
                let mut parts = Vec::new();
                if !report.restored.is_empty() {
                    parts.push(format!("已恢复 {}", report.restored.join("、")));
                }
                if !report.upgraded.is_empty() {
                    parts.push(format!("已更新 {}", report.upgraded.join("、")));
                }
                if !report.skipped_modified.is_empty() {
                    parts.push(format!(
                        "已保留本地修改 {}",
                        report.skipped_modified.join("、")
                    ));
                }
                let msg = if parts.is_empty() {
                    "所有出厂插件均已是最新版本".to_owned()
                } else {
                    parts.join("；")
                };
                self.set_status_message(msg);
            }
            Err(err) => {
                self.set_status_message(format!("恢复出厂插件失败: {err}"));
            }
        }
    }

    /// Imports an external `.plugin/` directory bundle into `.floatsuite/plugins/` (or global dir)
    /// and reloads.
    pub fn import_plugin_file(&mut self, src: &Path) {
        if !is_plugin_bundle_dir(src) {
            self.status_message = Some("仅支持导入 .plugin 目录包插件（需包含 index.js）".to_owned());
            return;
        }
        let Some(bundle_name) = src.file_name() else {
            return;
        };
        let target_dir = if let Some(ws) = &self.workspace {
            ws.plugins_dir()
        } else {
            self.backend.plugin_manager().global_dir().to_path_buf()
        };
        if let Err(err) = fs::create_dir_all(&target_dir) {
            self.status_message = Some(format!("创建插件目录失败: {err}"));
            return;
        }
        let dest = target_dir.join(bundle_name);
        if dest != src
            && let Err(err) = copy_dir_recursive(src, &dest)
        {
            self.status_message = Some(format!("导入插件包失败: {err}"));
            return;
        }
        self.refresh_file_tree();
        self.tree_expanded.insert(target_dir);
        self.reload_plugins();
        self.status_message = Some(format!("已导入插件包: {}", file_label(&dest)));
    }

    /// Refreshes cached log entries for the currently selected plugin in the Plugins tab.
    pub fn refresh_selected_plugin_logs(&mut self) {
        self.plugins.logs = self
            .plugins
            .selected_id
            .as_deref()
            .map(|id| self.backend.plugin_logs(id))
            .unwrap_or_default();
    }

    /// Clears recorded logs for the currently selected plugin.
    pub fn clear_selected_plugin_logs(&mut self) {
        if let Some(id) = self.plugins.selected_id.clone() {
            self.backend.clear_plugin_logs(&id);
            self.plugins.logs.clear();
        }
    }

    /// Returns resolved context-menu actions for enabled loaded plugins supporting `target`.
    pub fn plugin_actions_for_target(&self, target: ActionTarget) -> Vec<ResolvedPluginMenuAction> {
        self.backend.plugin_manager().actions_for_target(target)
    }

    /// Triggers a plugin right-click action on a History row or its Request/Response inspector,
    /// loading its detail asynchronously if needed.
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_history_plugin_action(
        &mut self,
        history_id: i64,
        target: ActionTarget,
        selection: Option<String>,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let pending = PendingHistoryPluginAction {
            history_id,
            target,
            selection,
            plugin_id,
            plugin_name,
            action_id,
            action_title,
        };
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == history_id)
            .cloned()
        {
            self.dispatch_history_plugin_action_with_detail(&detail, pending);
        } else {
            self.plugins.pending_history_action = Some(pending);
            self.backend.load_history_detail(history_id);
        }
    }

    fn dispatch_history_plugin_action_with_detail(
        &mut self,
        detail: &HistoryDetail,
        pending: PendingHistoryPluginAction,
    ) {
        let (req_head_raw, req_body_raw) =
            split_head_and_body(&detail.request_raw).unwrap_or((&detail.request_raw, &[]));
        let req_headers = parse_raw_header_pairs(req_head_raw);
        let (resp_head_raw, resp_body_raw) =
            split_head_and_body(&detail.response_raw).unwrap_or((&detail.response_raw, &[]));
        let resp_headers = parse_raw_header_pairs(resp_head_raw);
        let reason = parse_status_reason(resp_head_raw);

        let ctx = ActionContext {
            target: pending.target,
            history: Some(ActionHistoryData {
                id: detail.summary.id,
                note: detail.summary.note.clone(),
                tags: detail.summary.tags.clone(),
            }),
            request: Some(ActionRequestData {
                scheme: detail.summary.scheme.clone(),
                host: detail.summary.host.clone(),
                port: detail.summary.port,
                method: detail.summary.method.clone(),
                path: detail.summary.path.clone(),
                query: detail.summary.query.clone(),
                headers: req_headers,
                body: std::sync::Arc::from(req_body_raw),
            }),
            response: (!detail.response_raw.is_empty()).then(|| ActionResponseData {
                status: detail.summary.status_code,
                reason,
                headers: resp_headers,
                body: std::sync::Arc::from(resp_body_raw),
                content_encoding: detail.response_content_encoding.clone(),
            }),
            file: None,
            folder: None,
            selection: pending.selection,
        };
        self.backend.run_plugin_action(
            pending.plugin_id,
            pending.plugin_name,
            pending.action_id,
            pending.action_title,
            None,
            None,
            None,
            ctx,
        );
    }

    /// Triggers a plugin right-click / toolbar action on an open Repeater tab (request or response).
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_repeater_plugin_action(
        &mut self,
        tab_id: u64,
        rep_id: u64,
        target: ActionTarget,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
        inline_head_only: bool,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let Some(rep) = self.repeaters.get(&rep_id) else {
            return;
        };
        let doc = rep.to_doc();
        let (method, target_str) = parse_request_start_line(&doc.head_text);
        let (path, query) = match target_str.split_once('?') {
            Some((p, q)) => (p.to_owned(), q.to_owned()),
            None => (target_str, String::new()),
        };
        let headers = parse_raw_header_pairs(doc.head_text.as_bytes());
        let body_bytes: std::sync::Arc<[u8]> = match &doc.body {
            RequestBody::Utf8(s) => std::sync::Arc::from(s.as_bytes()),
            RequestBody::RawBytes(b) => std::sync::Arc::from(b.as_slice()),
        };

        let response = rep
            .history_index
            .and_then(|idx| rep.history.get(idx))
            .and_then(|item| item.raw_response.as_ref())
            .map(|r| ActionResponseData {
                status: r.status_code,
                reason: r.reason.clone(),
                headers: parse_raw_header_pairs(&r.raw_head),
                body: std::sync::Arc::from(r.body.as_slice()),
                content_encoding: r.content_encoding.clone(),
            });

        let selection_target = if target == ActionTarget::Repeater {
            selection_range.and_then(|range| {
                selection.as_ref().map(|expected| PluginSelectionTarget {
                    kind: if inline_head_only {
                        PluginSelectionTargetKind::RepeaterHead { tab_id, rep_id }
                    } else {
                        PluginSelectionTargetKind::RepeaterInline { tab_id, rep_id }
                    },
                    range,
                    expected_text: expected.clone(),
                })
            })
        } else {
            None
        };

        let ctx = ActionContext {
            target,
            history: None,
            request: Some(ActionRequestData {
                scheme: doc.target.scheme,
                host: doc.target.host,
                port: doc.target.port,
                method,
                path,
                query,
                headers,
                body: body_bytes,
            }),
            response,
            file: None,
            folder: None,
            selection,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            Some(tab_id),
            None,
            selection_target,
            ctx,
        );
    }

    /// Triggers a plugin right-click action on a Proxy intercept queue row or its Request/Response
    /// editor panes (supporting both intercepted Requests and intercepted Responses).
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_proxy_plugin_action(
        &mut self,
        req_id: u64,
        target: ActionTarget,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
        head_only: bool,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let Some(queued) = self.proxy.queue.iter().find(|r| r.id == req_id) else {
            return;
        };
        let is_response = queued.direction == InterceptDirection::Response;

        // Resolve the live edited buffer (if this item is currently active in the Proxy editor).
        let (live_head, live_body): (String, std::sync::Arc<[u8]>) =
            if self.proxy.editor_req_id == Some(req_id) && self.proxy.editor_dirty {
                if self.proxy.is_inline_editable() {
                    let normalized = self.proxy.editor_unified.replace("\r\n", "\n");
                    let (h, b) = match normalized.split_once("\n\n") {
                        Some((head, body)) => (head.to_owned(), body.as_bytes().to_vec()),
                        None => (normalized, Vec::new()),
                    };
                    (h, std::sync::Arc::from(b.into_boxed_slice()))
                } else {
                    let b = match &self.proxy.editor_body {
                        RequestBody::Utf8(s) => std::sync::Arc::from(s.as_bytes()),
                        RequestBody::RawBytes(bytes) => std::sync::Arc::from(bytes.as_slice()),
                    };
                    (self.proxy.editor_head.clone(), b)
                }
            } else {
                let b = match &queued.body {
                    RequestBody::Utf8(s) => std::sync::Arc::from(s.as_bytes()),
                    RequestBody::RawBytes(bytes) => std::sync::Arc::from(bytes.as_slice()),
                };
                (queued.head_text.clone(), b)
            };

        let (request, response) = if is_response {
            let assoc_req = queued.associated_request.as_deref().map(|raw| {
                let (req_head, req_body) = split_head_and_body_str(raw);
                let (method, target_str) = parse_request_start_line(&req_head);
                let (path, query) = match target_str.split_once('?') {
                    Some((p, q)) => (p.to_owned(), q.to_owned()),
                    None => (target_str, String::new()),
                };
                let headers = parse_raw_header_pairs(req_head.as_bytes());
                ActionRequestData {
                    scheme: queued.target.scheme.clone(),
                    host: queued.target.host.clone(),
                    port: queued.target.port,
                    method,
                    path,
                    query,
                    headers,
                    body: std::sync::Arc::from(req_body.into_bytes()),
                }
            });
            let resp_headers = parse_raw_header_pairs(live_head.as_bytes());
            let content_encoding = resp_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
                .map(|(_, v)| v.clone());
            let status = parse_status_code_from_head(live_head.as_bytes())
                .or(queued.status_code)
                .unwrap_or(200);
            let reason = parse_status_reason(live_head.as_bytes());
            let resp_data = ActionResponseData {
                status,
                reason,
                headers: resp_headers,
                body: live_body,
                content_encoding,
            };
            (assoc_req, Some(resp_data))
        } else {
            let (method, target_str) = parse_request_start_line(&live_head);
            let (path, query) = match target_str.split_once('?') {
                Some((p, q)) => (p.to_owned(), q.to_owned()),
                None => (target_str, String::new()),
            };
            let headers = parse_raw_header_pairs(live_head.as_bytes());
            let req_data = ActionRequestData {
                scheme: queued.target.scheme.clone(),
                host: queued.target.host.clone(),
                port: queued.target.port,
                method,
                path,
                query,
                headers,
                body: live_body,
            };
            (Some(req_data), None)
        };

        let selection_target = selection_range.and_then(|range| {
            selection.as_ref().map(|expected| PluginSelectionTarget {
                kind: if head_only {
                    PluginSelectionTargetKind::ProxyHead { req_id }
                } else {
                    PluginSelectionTargetKind::ProxyInline { req_id }
                },
                range,
                expected_text: expected.clone(),
            })
        });
        let ctx = ActionContext {
            target,
            history: None,
            request,
            response,
            file: None,
            folder: None,
            selection,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            Some(req_id),
            selection_target,
            ctx,
        );
    }

    /// Triggers a plugin right-click action on a Site node's active Request/Response sample.
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_site_sample_plugin_action(
        &mut self,
        tab_id: u64,
        target: ActionTarget,
        selection: Option<String>,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let Some(st) = self.site_tabs.get(&tab_id) else {
            return;
        };
        let Some(snap) = st.snapshot.as_ref() else {
            return;
        };
        let Some(sample) = snap
            .own_methods
            .iter()
            .find(|m| m.method == st.selected_method)
            .or_else(|| snap.own_methods.first())
        else {
            return;
        };

        let fallback_target = snap.meta.as_ref().map(|m| TargetEndpoint {
            scheme: if m.scheme.is_empty() {
                if m.port == 443 {
                    "https".to_owned()
                } else {
                    "http".to_owned()
                }
            } else {
                m.scheme.clone()
            },
            host: m.host.clone(),
            port: if m.port > 0 { m.port } else { 443 },
        });
        let request = parse_raw_http_request_to_doc(&sample.request_text, fallback_target)
            .map(|doc| http_doc_to_action_request(&doc));
        let response = (!sample.response_raw.is_empty())
            .then(|| parse_raw_http_response_to_action_data(&sample.response_raw))
            .flatten();

        let ctx = ActionContext {
            target,
            history: None,
            request,
            response,
            file: None,
            folder: None,
            selection,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            None,
            ctx,
        );
    }

    /// Triggers a plugin right-click action on a Site descendant endpoint row (async via History
    /// when `flow_id` is available, or synthesized directly from endpoint metadata).
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_site_endpoint_plugin_action(
        &mut self,
        ep: floatsuite_core::site::SiteEndpointSummary,
        target: ActionTarget,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        if let Some(fid) = ep.flow_id {
            self.trigger_history_plugin_action(
                fid,
                target,
                None,
                plugin_id,
                plugin_name,
                action_id,
                action_title,
            );
            return;
        }
        let scheme = if ep.scheme.is_empty() {
            if ep.port == 443 {
                "https".to_owned()
            } else {
                "http".to_owned()
            }
        } else {
            ep.scheme
        };
        let port = if ep.port > 0 {
            ep.port
        } else if scheme == "http" {
            80
        } else {
            443
        };
        let method = if ep.primary_method.is_empty() {
            "GET".to_owned()
        } else {
            ep.primary_method
        };
        let (path, query) = match ep.url_path.split_once('?') {
            Some((p, q)) => (p.to_owned(), q.to_owned()),
            None => (
                if ep.url_path.is_empty() {
                    "/".to_owned()
                } else {
                    ep.url_path
                },
                String::new(),
            ),
        };
        let host_hdr = if (scheme == "https" && port == 443) || (scheme == "http" && port == 80) {
            ep.host.clone()
        } else {
            format!("{}:{port}", ep.host)
        };
        let ctx = ActionContext {
            target,
            history: None,
            request: Some(ActionRequestData {
                scheme,
                host: ep.host,
                port,
                method,
                path,
                query,
                headers: vec![("Host".to_owned(), host_hdr)],
                body: std::sync::Arc::from(Vec::<u8>::new()),
            }),
            response: None,
            file: None,
            folder: None,
            selection: None,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            None,
            ctx,
        );
    }

    /// Sends the active Site endpoint sample (`{METHOD}.http`) to a brand-new Repeater tab
    /// without mutating the archived `.floatsuite/site/` sample file.
    pub fn send_site_sample_to_repeater(&mut self, tab_id: u64) {
        let Some((request_text, fallback_target)) = self.site_tabs.get(&tab_id).and_then(|st| {
            let snap = st.snapshot.as_ref()?;
            let sample = snap
                .own_methods
                .iter()
                .find(|m| m.method == st.selected_method)
                .or_else(|| snap.own_methods.first())?;
            let target = snap.meta.as_ref().map(|m| TargetEndpoint {
                scheme: if m.scheme.is_empty() {
                    if m.port == 443 {
                        "https".to_owned()
                    } else {
                        "http".to_owned()
                    }
                } else {
                    m.scheme.clone()
                },
                host: m.host.clone(),
                port: if m.port > 0 { m.port } else { 443 },
            });
            Some((sample.request_text.clone(), target))
        }) else {
            return;
        };
        self.send_raw_http_text_to_repeater(&request_text, fallback_target);
    }

    /// Sends a Site descendant endpoint row to a new Repeater tab (using its recorded History
    /// flow when available, or synthesizing a clean request from its metadata).
    pub fn send_site_endpoint_to_repeater(
        &mut self,
        ep: floatsuite_core::site::SiteEndpointSummary,
    ) {
        if let Some(fid) = ep.flow_id {
            self.send_history_to_repeater(fid);
            return;
        }
        let scheme = if ep.scheme.is_empty() {
            if ep.port == 443 {
                "https".to_owned()
            } else {
                "http".to_owned()
            }
        } else {
            ep.scheme
        };
        let port = if ep.port > 0 {
            ep.port
        } else if scheme == "http" {
            80
        } else {
            443
        };
        let method = if ep.primary_method.is_empty() {
            "GET".to_owned()
        } else {
            ep.primary_method
        };
        let path = if ep.url_path.is_empty() {
            "/".to_owned()
        } else {
            ep.url_path
        };
        let host_hdr = if (scheme == "https" && port == 443) || (scheme == "http" && port == 80) {
            ep.host.clone()
        } else {
            format!("{}:{port}", ep.host)
        };
        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme,
                host: ep.host,
                port,
            },
            auto_content_length: true,
            head_text: format!("{method} {path} HTTP/1.1\nHost: {host_hdr}"),
            body: RequestBody::Utf8(String::new()),
        };
        self.create_and_open_repeater_doc(doc);
    }

    /// Duplicates an open Repeater tab's live request into a brand-new Repeater `.http` tab.
    pub fn duplicate_repeater_tab(&mut self, rep_id: u64) {
        let Some(doc) = self.repeaters.get(&rep_id).map(|rep| rep.to_doc()) else {
            return;
        };
        self.create_and_open_repeater_doc(doc);
    }

    /// Parses raw HTTP request or `.http` file text and opens it in a new Repeater tab.
    pub fn send_raw_http_text_to_repeater(
        &mut self,
        raw_text: &str,
        fallback_target: Option<TargetEndpoint>,
    ) {
        if let Some(doc) = parse_raw_http_request_to_doc(raw_text, fallback_target) {
            self.create_and_open_repeater_doc(doc);
        } else {
            self.status_message = Some("当前内容不是有效的 HTTP 请求报文".to_owned());
        }
    }

    /// Sends a `.http` (or `.resp` with a sibling `.http`) file on disk to a new Repeater tab.
    pub fn send_http_path_to_repeater(&mut self, path: PathBuf) {
        let target_path = if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("resp"))
        {
            path.with_extension("http")
        } else {
            path
        };
        match fs::read_to_string(&target_path) {
            Ok(content) => self.send_raw_http_text_to_repeater(&content, None),
            Err(err) => {
                self.status_message = Some(format!("读取 HTTP 报文文件失败: {err}"));
            }
        }
    }

    /// Sends an open code editor tab (e.g. `.http` opened as source, `.resp` with a sibling
    /// `.http`, or any buffer containing a raw HTTP request) to a new Repeater tab.
    pub fn send_file_tab_to_repeater(&mut self, file_id: u64) {
        let Some((path, content)) = self
            .files
            .get(&file_id)
            .map(|f| (f.path.clone(), f.content.clone()))
        else {
            return;
        };
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("resp"))
        {
            let sibling_http = path.with_extension("http");
            if let Ok(req_text) = fs::read_to_string(&sibling_http) {
                self.send_raw_http_text_to_repeater(&req_text, None);
                return;
            }
        }
        self.send_raw_http_text_to_repeater(&content, None);
    }

    /// Triggers a plugin right-click action on a workspace file asynchronously (never reads on UI thread).
    pub fn trigger_file_plugin_action(
        &mut self,
        path: PathBuf,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let relative_path = self
            .workspace
            .as_ref()
            .and_then(|ws| path.strip_prefix(&ws.root).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_label(&path));
        let name = file_label(&path);
        self.backend
            .run_file_plugin_action(crate::backend::FilePluginActionRequest {
                path,
                relative_path,
                name,
                plugin_id,
                plugin_name,
                action_id,
                action_title,
            });
    }

    /// Triggers a plugin right-click action on a workspace folder asynchronously.
    pub fn trigger_folder_plugin_action(
        &mut self,
        path: PathBuf,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let relative_path = self
            .workspace
            .as_ref()
            .and_then(|ws| path.strip_prefix(&ws.root).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_label(&path));
        let name = file_label(&path);
        let ctx = ActionContext {
            target: ActionTarget::Folder,
            history: None,
            request: None,
            response: None,
            file: None,
            folder: Some(ActionFolderData {
                path,
                relative_path,
                name,
            }),
            selection: None,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            None,
            ctx,
        );
    }

    /// Triggers a plugin right-click action from the Winc code editor canvas, passing the live
    /// in-memory buffer, optional selected text (`ctx.selection`), and parsed HTTP request/response
    /// payload whenever the buffer holds an HTTP message (`.http` / `.resp` / raw HTTP text).
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_editor_plugin_action(
        &mut self,
        tab_id: u64,
        file_id: u64,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let Some(file) = self.files.get(&file_id) else {
            return;
        };
        let path = file.path.clone();
        let relative_path = self
            .workspace
            .as_ref()
            .and_then(|ws| path.strip_prefix(&ws.root).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| file_label(&path));
        let name = file_label(&path);
        let bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(file.content.as_bytes());
        let is_resp_ext = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("resp"));
        let is_http_req = crate::views::file_editor::looks_like_http_request_text(&file.content);
        let is_http_resp =
            is_resp_ext || crate::views::file_editor::looks_like_http_response_text(&file.content);
        let request = if is_http_req {
            parse_raw_http_request_to_doc(&file.content, None)
                .map(|doc| http_doc_to_action_request(&doc))
        } else {
            None
        };
        let response = if is_http_resp {
            parse_raw_http_response_to_action_data(file.content.as_bytes())
        } else {
            None
        };
        let target = if request.is_some() {
            ActionTarget::HistoryRequest
        } else if response.is_some() {
            ActionTarget::HistoryResponse
        } else {
            ActionTarget::Editor
        };
        let selection_target = selection_range.and_then(|range| {
            selection.as_ref().map(|expected| PluginSelectionTarget {
                kind: PluginSelectionTargetKind::EditorFile { tab_id, file_id },
                range,
                expected_text: expected.clone(),
            })
        });
        let ctx = ActionContext {
            target,
            history: None,
            request,
            response,
            file: Some(ActionFileData {
                path,
                relative_path,
                name,
                bytes,
            }),
            folder: None,
            selection,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            selection_target,
            ctx,
        );
    }

    fn plugin_display_name(&self, plugin_id: &str) -> String {
        self.plugins
            .list
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .map(|p| p.manifest.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| plugin_id.to_owned())
    }

    /// Pushes (or updates in-place by `dedup_key`) a notification into the bottom-right Notice Center.
    #[allow(clippy::too_many_arguments)]
    pub fn push_notice_item(
        &mut self,
        dedup_key: Option<String>,
        raw_key: Option<String>,
        source_plugin_id: Option<String>,
        source_label: String,
        title: String,
        message: String,
        tone: NoticeTone,
        badge: Option<String>,
        progress: Option<f64>,
        actions: Vec<NoticeAction>,
        on_click: Option<NoticeActionTarget>,
        sticky: bool,
        duration_ms: Option<u64>,
        count_unread: bool,
    ) -> u64 {
        let duration_ms = duration_ms
            .unwrap_or(DEFAULT_NOTICE_DURATION_MS)
            .clamp(1_500, 30_000);
        let should_popup = !self.notices.do_not_disturb && !self.notices.panel_open;
        let popup_expires_at = if should_popup && !sticky {
            let dur = Duration::from_millis(duration_ms);
            self.backend.schedule_wake_after(dur + Duration::from_millis(40));
            Some(Instant::now() + dur)
        } else {
            None
        };
        let timestamp_label = format_local_hms_now();

        if let Some(dk) = dedup_key.as_deref()
            && let Some(pos) = self
                .notices
                .items
                .iter()
                .position(|n| n.dedup_key.as_deref() == Some(dk))
        {
            let mut existing = self.notices.items.remove(pos).expect("valid pos");
            existing.title = title;
            existing.message = message;
            existing.tone = tone;
            existing.badge = badge;
            existing.progress = progress;
            existing.actions = actions;
            existing.on_click = on_click;
            existing.sticky = sticky;
            existing.duration_ms = duration_ms;
            existing.timestamp_label = timestamp_label;
            if count_unread {
                existing.unread = true;
            }
            existing.popup_visible = should_popup;
            existing.popup_expires_at = popup_expires_at;
            let id = existing.id;
            self.notices.items.push_front(existing);
            return id;
        }

        self.notices.next_id = self.notices.next_id.saturating_add(1);
        let id = self.notices.next_id;
        self.notices.items.push_front(NoticeItem {
            id,
            dedup_key,
            raw_key,
            source_plugin_id,
            source_label,
            title,
            message,
            tone,
            badge,
            progress,
            actions,
            on_click,
            unread: count_unread,
            sticky,
            popup_visible: should_popup,
            popup_expires_at,
            duration_ms,
            timestamp_label,
        });
        while self.notices.items.len() > MAX_NOTICES {
            self.notices.items.pop_back();
        }
        id
    }

    fn parse_settings_section_name(raw: Option<&str>) -> SettingsSection {
        match raw
            .unwrap_or("workbench")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "ai" => SettingsSection::Ai,
            "proxy" => SettingsSection::Proxy,
            "browser" | "moli" => SettingsSection::Browser,
            "plugins" | "plugin" => SettingsSection::Plugins,
            _ => SettingsSection::Workbench,
        }
    }

    fn resolve_plugin_notice_target(
        owner_plugin_id: &str,
        target: PluginNoticeTarget,
    ) -> Option<NoticeActionTarget> {
        match target {
            PluginNoticeTarget::None => None,
            PluginNoticeTarget::Plugin {
                plugin_id,
                event,
                payload,
            } => Some(NoticeActionTarget::OpenPluginPage {
                plugin_id: plugin_id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| owner_plugin_id.to_owned()),
                event_id: event.filter(|s| !s.trim().is_empty()),
                payload,
            }),
            PluginNoticeTarget::History {
                id,
                search,
                method,
                status_class,
            } => Some(NoticeActionTarget::OpenHistory {
                flow_id: id,
                search,
                method,
                status_class,
            }),
            PluginNoticeTarget::Proxy => Some(NoticeActionTarget::OpenProxy),
            PluginNoticeTarget::Plugins { plugin_id } => Some(NoticeActionTarget::OpenPlugins {
                plugin_id: plugin_id.filter(|s| !s.trim().is_empty()),
            }),
            PluginNoticeTarget::Site { path } => Some(NoticeActionTarget::OpenSite {
                rel_path: path.filter(|s| !s.trim().is_empty()),
            }),
            PluginNoticeTarget::File { path } => {
                let trimmed = path.trim();
                (!trimmed.is_empty()).then(|| NoticeActionTarget::OpenFile {
                    rel_path: trimmed.to_owned(),
                })
            }
            PluginNoticeTarget::Database { path, table } => {
                Some(NoticeActionTarget::OpenDatabase {
                    rel_path: path.filter(|s| !s.trim().is_empty()),
                    table: table.filter(|s| !s.trim().is_empty()),
                })
            }
            PluginNoticeTarget::Settings { section } => Some(NoticeActionTarget::OpenSettings(
                Self::parse_settings_section_name(section.as_deref()),
            )),
            PluginNoticeTarget::Event {
                action_id,
                payload,
                open_page,
            } => {
                let trimmed = action_id.trim();
                (!trimmed.is_empty()).then(|| NoticeActionTarget::PluginEvent {
                    plugin_id: owner_plugin_id.to_owned(),
                    action_id: trimmed.to_owned(),
                    payload,
                    open_page,
                })
            }
        }
    }

    fn map_plugin_notice_actions(
        owner_plugin_id: &str,
        actions: Vec<PluginNoticeAction>,
    ) -> Vec<NoticeAction> {
        actions
            .into_iter()
            .take(3)
            .map(|a| {
                let target = a
                    .target
                    .and_then(|t| Self::resolve_plugin_notice_target(owner_plugin_id, t))
                    .unwrap_or_else(|| NoticeActionTarget::PluginEvent {
                        plugin_id: owner_plugin_id.to_owned(),
                        action_id: a.id.clone(),
                        payload: a.payload,
                        open_page: false,
                    });
                NoticeAction {
                    id: a.id,
                    label: a.label,
                    variant: a.variant,
                    dismiss_popup: a.dismiss,
                    remove_notice: a.remove,
                    target,
                }
            })
            .collect()
    }

    /// Pushes a rich interactive notice created by a plugin (`fs.notice.push` or `ActionEffects.notice`).
    pub fn push_plugin_notice(&mut self, plugin_id: &str, spec: PluginNoticeSpec) -> u64 {
        let source_label = self.plugin_display_name(plugin_id);
        let title = spec
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| source_label.clone());
        let raw_key = spec.key.filter(|s| !s.trim().is_empty());
        let dedup_key = raw_key
            .as_ref()
            .map(|k| format!("plugin:{plugin_id}:{k}"));
        let actions = Self::map_plugin_notice_actions(plugin_id, spec.actions);
        let on_click = match spec.on_click {
            Some(target) => Self::resolve_plugin_notice_target(plugin_id, target),
            None => Some(NoticeActionTarget::OpenPluginPage {
                plugin_id: plugin_id.to_owned(),
                event_id: None,
                payload: serde_json::Value::Null,
            }),
        };
        self.push_notice_item(
            dedup_key,
            raw_key,
            Some(plugin_id.to_owned()),
            source_label,
            title,
            spec.message,
            NoticeTone::from(spec.tone),
            spec.badge,
            spec.progress,
            actions,
            on_click,
            spec.sticky,
            spec.duration_ms,
            spec.count_unread,
        )
    }

    /// Applies a partial in-place update (`fs.notice.update`) to an existing plugin notice.
    pub fn update_plugin_notice(&mut self, plugin_id: &str, key: &str, patch: PluginNoticePatch) {
        let dk = format!("plugin:{plugin_id}:{key}");
        let mut schedule_dur: Option<Duration> = None;
        if let Some(item) = self
            .notices
            .items
            .iter_mut()
            .find(|n| n.dedup_key.as_deref() == Some(dk.as_str()))
        {
            if let Some(title) = patch.title {
                item.title = title;
            }
            if let Some(message) = patch.message {
                item.message = message;
            }
            if let Some(tone) = patch.tone {
                item.tone = NoticeTone::from(tone);
            }
            if let Some(sticky) = patch.sticky {
                item.sticky = sticky;
                if sticky {
                    item.popup_expires_at = None;
                }
            }
            if let Some(ms) = patch.duration_ms {
                item.duration_ms = ms.clamp(1_500, 30_000);
            }
            if patch.clear_progress {
                item.progress = None;
            } else if let Some(progress) = patch.progress {
                item.progress = Some(progress.clamp(0.0, 1.0));
            }
            if patch.clear_badge {
                item.badge = None;
            } else if let Some(badge) = patch.badge {
                item.badge = Some(badge);
            }
            if let Some(actions) = patch.actions {
                item.actions = Self::map_plugin_notice_actions(plugin_id, actions);
            }
            if patch.clear_on_click {
                item.on_click = None;
            } else if let Some(target) = patch.on_click {
                item.on_click = Self::resolve_plugin_notice_target(plugin_id, target);
            }
            item.timestamp_label = format_local_hms_now();
            if patch.reopen_popup && !self.notices.do_not_disturb && !self.notices.panel_open {
                item.popup_visible = true;
            }
            if item.popup_visible && !item.sticky {
                let dur = Duration::from_millis(item.duration_ms);
                item.popup_expires_at = Some(Instant::now() + dur);
                schedule_dur = Some(dur + Duration::from_millis(40));
            }
        }
        if let Some(dur) = schedule_dur {
            self.backend.schedule_wake_after(dur);
        }
    }

    /// Removes a plugin notice by key (`fs.notice.dismiss`).
    pub fn dismiss_plugin_notice(&mut self, plugin_id: &str, key: &str) {
        let dk = format!("plugin:{plugin_id}:{key}");
        self.notices
            .items
            .retain(|n| n.dedup_key.as_deref() != Some(dk.as_str()));
    }

    /// Removes a system notice by dedup key.
    pub fn dismiss_system_notice(&mut self, key: &str) {
        self.notices
            .items
            .retain(|n| n.dedup_key.as_deref() != Some(key));
    }

    /// Removes all notices belonging to `plugin_id` (`fs.notice.clear`).
    pub fn clear_plugin_notices(&mut self, plugin_id: &str) {
        self.notices
            .items
            .retain(|n| n.source_plugin_id.as_deref() != Some(plugin_id));
    }

    /// Hides a single floating notice popup (keeping it in Notice Center history) and marks it read.
    pub fn dismiss_notice_popup(&mut self, id: u64) {
        if let Some(item) = self.notices.items.iter_mut().find(|n| n.id == id) {
            item.popup_visible = false;
            item.popup_expires_at = None;
            item.unread = false;
        }
    }

    /// Removes a notice completely from the Notice Center.
    pub fn remove_notice(&mut self, id: u64) {
        self.notices.items.retain(|n| n.id != id);
    }

    /// Marks one notice as read.
    pub fn mark_notice_read(&mut self, id: u64) {
        if let Some(item) = self.notices.items.iter_mut().find(|n| n.id == id) {
            item.unread = false;
        }
    }

    /// Marks every notice in the Notice Center as read.
    pub fn mark_all_notices_read(&mut self) {
        for item in &mut self.notices.items {
            item.unread = false;
        }
    }

    /// Clears all notices from the Notice Center.
    pub fn clear_all_notices(&mut self) {
        self.notices.items.clear();
    }

    /// Toggles the bottom-right Notice Center popover; opening it hides any overlapping floating popups.
    pub fn toggle_notice_panel(&mut self) {
        self.notices.panel_open = !self.notices.panel_open;
        if self.notices.panel_open {
            for item in &mut self.notices.items {
                item.popup_visible = false;
                item.popup_expires_at = None;
            }
        }
    }

    /// Auto-hides expired non-sticky floating popups while preserving them in Notice Center history.
    pub fn expire_notice_popups(&mut self) {
        let now = Instant::now();
        for item in &mut self.notices.items {
            if item.popup_visible
                && !item.sticky
                && let Some(exp) = item.popup_expires_at
                && now >= exp
            {
                item.popup_visible = false;
                item.popup_expires_at = None;
            }
        }
    }

    /// Pauses/extends auto-hide while the user hovers over a floating notice popup.
    pub fn extend_notice_popup_hover(&mut self, id: u64) {
        let mut schedule_dur: Option<Duration> = None;
        if let Some(item) = self.notices.items.iter_mut().find(|n| n.id == id)
            && item.popup_visible
            && !item.sticky
        {
            let extend = Duration::from_millis(3_000);
            let target = Instant::now() + extend;
            // Throttle reschedules to >= 500ms deltas so hovering at 60fps never spawns a
            // Tokio sleep timer task on every frame.
            let should_extend = match item.popup_expires_at {
                None => true,
                Some(cur) => target.saturating_duration_since(cur) >= Duration::from_millis(500),
            };
            if should_extend {
                item.popup_expires_at = Some(target);
                schedule_dur = Some(extend + Duration::from_millis(40));
            }
        }
        if let Some(dur) = schedule_dur {
            self.backend.schedule_wake_after(dur);
        }
    }

    /// Handles clicking a notice card (either floating popup or Notice Center row):
    /// marks read, dismisses popup / closes Notice Center, and navigates to `on_click`.
    pub fn click_notice(&mut self, notice_id: u64) {
        let Some((raw_key, on_click)) = self
            .notices
            .items
            .iter()
            .find(|n| n.id == notice_id)
            .map(|n| (n.raw_key.clone(), n.on_click.clone()))
        else {
            return;
        };
        if on_click.is_some() {
            self.dismiss_notice_popup(notice_id);
        } else {
            self.mark_notice_read(notice_id);
        }
        if let Some(target) = on_click {
            self.execute_notice_target(notice_id, raw_key, target);
        }
    }

    /// Executes an interactive action button on notice `notice_id`.
    pub fn trigger_notice_action(&mut self, notice_id: u64, action_index: usize) {
        let Some((raw_key, action)) = self
            .notices
            .items
            .iter()
            .find(|n| n.id == notice_id)
            .and_then(|n| {
                n.actions
                    .get(action_index)
                    .cloned()
                    .map(|a| (n.raw_key.clone(), a))
            })
        else {
            return;
        };

        if action.remove_notice {
            self.remove_notice(notice_id);
        } else if action.dismiss_popup {
            self.dismiss_notice_popup(notice_id);
        } else {
            self.mark_notice_read(notice_id);
        }

        self.execute_notice_target(notice_id, raw_key, action.target);
    }

    fn execute_notice_target(
        &mut self,
        notice_id: u64,
        raw_key: Option<String>,
        target: NoticeActionTarget,
    ) {
        match target {
            NoticeActionTarget::PluginEvent {
                plugin_id,
                action_id,
                payload,
                open_page,
            } => {
                let loaded = self.workspace_trusted
                    && self.plugins.list.iter().any(|p| {
                        p.manifest.id.eq_ignore_ascii_case(&plugin_id)
                            && p.enabled
                            && matches!(p.status, PluginStatus::Loaded)
                    });
                if !loaded {
                    self.status_message = Some(format!(
                        "插件 {plugin_id} 未加载或当前工作区未信任，无法执行通知操作"
                    ));
                    return;
                }
                if open_page {
                    self.notices.panel_open = false;
                    self.open_plugin_notice_page(&plugin_id);
                }
                let event_id = format!("notice:{action_id}");
                let wrapped = serde_json::json!({
                    "noticeId": notice_id,
                    "key": raw_key,
                    "actionId": action_id,
                    "payload": payload,
                });
                self.dispatch_plugin_page_event(&plugin_id, &event_id, wrapped);
            }
            NoticeActionTarget::OpenPluginPage {
                plugin_id,
                event_id,
                payload,
            } => {
                self.notices.panel_open = false;
                let info = self
                    .plugins
                    .list
                    .iter()
                    .find(|p| p.manifest.id.eq_ignore_ascii_case(&plugin_id))
                    .cloned();
                let Some(info) = info else {
                    self.open_plugins_tab();
                    self.status_message = Some(format!("插件 {plugin_id} 未找到或尚未加载"));
                    return;
                };
                let target_id = info.manifest.id.clone();
                if let Some(ev) = event_id.filter(|s| !s.trim().is_empty()) {
                    let loaded = self.workspace_trusted
                        && info.enabled
                        && matches!(info.status, PluginStatus::Loaded);
                    if !loaded {
                        self.open_plugins_tab();
                        self.plugins.selected_id = Some(target_id);
                        self.refresh_selected_plugin_logs();
                        self.status_message = Some(format!(
                            "插件 {plugin_id} 未加载或当前工作区未信任，无法派发通知事件"
                        ));
                        return;
                    }
                    self.open_plugin_notice_page(&target_id);
                    self.dispatch_plugin_page_event(&target_id, &ev, payload);
                } else {
                    self.open_plugin_notice_page(&target_id);
                }
            }
            NoticeActionTarget::OpenHistory {
                flow_id,
                search,
                method,
                status_class,
            } => {
                self.notices.panel_open = false;
                if search.is_some() || method.is_some() || status_class.is_some() {
                    self.apply_open_history_spec(OpenHistorySpec {
                        search,
                        method,
                        status_class,
                    });
                } else {
                    self.open_history_tab();
                }
                if let Some(id) = flow_id {
                    self.select_history_row(id);
                }
            }
            NoticeActionTarget::OpenPlugins { plugin_id } => {
                self.notices.panel_open = false;
                self.open_plugins_tab();
                if let Some(pid) = plugin_id
                    && let Some(found) = self
                        .plugins
                        .list
                        .iter()
                        .find(|p| p.manifest.id.eq_ignore_ascii_case(&pid))
                        .map(|p| p.manifest.id.clone())
                {
                    self.plugins.selected_id = Some(found);
                    self.refresh_selected_plugin_logs();
                }
            }
            NoticeActionTarget::OpenProxy => {
                self.notices.panel_open = false;
                self.open_proxy_tab();
            }
            NoticeActionTarget::OpenSite { rel_path } => {
                self.notices.panel_open = false;
                let Some(ws) = self.workspace.as_ref() else {
                    self.status_message = Some("请先打开工作区".to_owned());
                    return;
                };
                let site_dir = ws.site_dir();
                let Some(raw) = rel_path.filter(|s| !s.trim().is_empty()) else {
                    self.open_site_node_tab(site_dir);
                    return;
                };
                let normalized = raw.trim().replace('\\', "/");
                let trimmed = normalized
                    .trim_start_matches('/')
                    .strip_prefix(".floatsuite/site/")
                    .or_else(|| normalized.trim_start_matches('/').strip_prefix("site/"))
                    .unwrap_or(normalized.trim_start_matches('/'));
                let ws_rel = if trimmed.is_empty() || trimmed == ".floatsuite/site" || trimmed == "site" {
                    ".floatsuite/site".to_owned()
                } else {
                    format!(".floatsuite/site/{trimmed}")
                };
                match resolve_safe_workspace_file(&ws.root, &ws_rel) {
                    Ok(full) => {
                        if full.is_dir() {
                            self.open_site_node_tab(full);
                        } else if full.exists() {
                            self.open_path(full);
                        } else {
                            self.open_site_node_tab(site_dir);
                            self.status_message = Some(format!("站点路径不存在：{ws_rel}"));
                        }
                    }
                    Err(err) => {
                        self.status_message = Some(format!("通知打开站点被拒绝: {err}"));
                    }
                }
            }
            NoticeActionTarget::OpenFile { rel_path } => {
                self.notices.panel_open = false;
                let Some(ws) = self.workspace.as_ref() else {
                    self.status_message = Some("请先打开工作区再打开文件".to_owned());
                    return;
                };
                match resolve_safe_workspace_file(&ws.root, &rel_path) {
                    Ok(full) => self.open_path(full),
                    Err(err) => {
                        self.status_message = Some(format!("通知打开文件被拒绝: {err}"));
                    }
                }
            }
            NoticeActionTarget::OpenDatabase { rel_path, table } => {
                self.notices.panel_open = false;
                if let Some(rp) = rel_path.filter(|s| !s.trim().is_empty()) {
                    let Some(ws) = self.workspace.as_ref() else {
                        self.status_message = Some("请先打开工作区".to_owned());
                        return;
                    };
                    match resolve_safe_workspace_file(&ws.root, &rp) {
                        Ok(full) if Self::is_sqlite_file_path(&full) => {
                            self.open_database_tab(full.clone());
                            if let Some(tbl) = table.filter(|t| !t.trim().is_empty())
                                && let Some((&db_id, _)) =
                                    self.databases.iter().find(|(_, st)| st.path == full)
                            {
                                self.select_database_table(db_id, tbl);
                            }
                        }
                        Ok(_) => {
                            self.status_message = Some(format!("目标文件不是 SQLite 数据库：{rp}"));
                        }
                        Err(err) => {
                            self.status_message = Some(format!("通知打开数据库被拒绝: {err}"));
                        }
                    }
                } else {
                    self.apply_open_database_spec(OpenDatabaseSpec { table });
                }
            }
            NoticeActionTarget::OpenAiChat {
                tab_id,
                chat_path,
                session_gen,
            } => {
                self.notices.panel_open = false;
                self.navigate_to_ai_chat_notice(tab_id, chat_path, session_gen);
            }
            NoticeActionTarget::OpenSettings(sec) => {
                self.notices.panel_open = false;
                self.open_settings_tab(sec);
            }
        }
    }

    fn navigate_to_ai_chat_notice(
        &mut self,
        tab_id: Option<u64>,
        chat_path: Option<PathBuf>,
        session_gen: u64,
    ) {
        // Resolve the latest known path for `session_gen` in case the chat file was saved/renamed
        // after the notification was emitted.
        let latest_path = if self.ai.session_gen == session_gen {
            self.ai.active_chat_path.clone().or(chat_path)
        } else if let Some(bg) = self
            .ai
            .background_sessions
            .iter()
            .find(|b| b.session_gen == session_gen)
        {
            bg.active_chat_path.clone().or(chat_path)
        } else {
            chat_path
        };

        // 1) Prefer an existing open `TabKind::AiChat` tab bound to this session/path.
        let matched_tab_id = tab_id
            .filter(|tid| {
                self.ai_chat_tabs.contains_key(tid)
                    && (self.ai_chat_tab_gens.get(tid).copied() == Some(session_gen)
                        || latest_path.as_deref().is_some_and(|p| {
                            self.ai_chat_tabs.get(tid).and_then(|o| o.as_deref()) == Some(p)
                        }))
            })
            .or_else(|| {
                self.ai_chat_tab_gens
                    .iter()
                    .find(|(tid, g)| **g == session_gen && self.ai_chat_tabs.contains_key(tid))
                    .map(|(&tid, _)| tid)
            })
            .or_else(|| {
                let p = latest_path.as_deref()?;
                self.ai_chat_tabs
                    .iter()
                    .find(|(_, opt)| opt.as_deref() == Some(p))
                    .map(|(&tid, _)| tid)
            });

        if let Some(tid) = matched_tab_id {
            self.activate_tab(tid);
            self.ai.scroll_to_bottom_requested = true;
            self.ai.focus_input_requested = true;
            return;
        }

        // 2) If this session is parked in `background_sessions` (e.g. its tab was closed while
        //    still running), restore it and open a main tab for it.
        if let Some(bg_idx) = self.find_parked_ai_session_by_gen(session_gen) {
            self.restore_parked_ai_session(bg_idx);
            self.promote_ai_to_main_tab();
            return;
        }

        // 3) If it is the currently active session with no main tab (right sidebar session),
        //    open and focus the right AI sidebar.
        if self.ai.session_gen == session_gen && tab_id.is_none() {
            self.ai_panel_visible = true;
            self.ai.scroll_to_bottom_requested = true;
            self.ai.focus_input_requested = true;
            return;
        }

        // 4) Otherwise reopen its persisted `.chat` file in a main tab if available.
        if let Some(p) = latest_path
            && p.exists()
        {
            self.open_ai_chat_tab(Some(p));
            return;
        }

        if self.ai.session_gen == session_gen {
            self.promote_ai_to_main_tab();
        } else {
            self.open_ai_chat_tab(None);
        }
    }

    fn ai_notice_route_for_request(&self, request_id: u64) -> Option<AiNoticeRoute> {
        if request_id == self.ai.request_id {
            let sgen = self.ai.session_gen;
            let path = self.ai.active_chat_path.clone();
            let tab_id = self
                .ai_chat_tab_gens
                .iter()
                .find(|(tid, g)| **g == sgen && self.ai_chat_tabs.contains_key(tid))
                .map(|(&tid, _)| tid)
                .or_else(|| {
                    let p = path.as_deref()?;
                    self.ai_chat_tabs
                        .iter()
                        .find(|(_, opt)| opt.as_deref() == Some(p))
                        .map(|(&tid, _)| tid)
                });
            let active_is_this_tab = tab_id.is_some() && self.active_tab_id == tab_id;
            let active_is_other_ai_tab = self
                .active_tab_id
                .and_then(|id| self.tabs.iter().find(|t| t.id == id))
                .is_some_and(|t| matches!(t.kind, TabKind::AiChat(cid) if Some(cid) != tab_id));
            let is_visible = active_is_this_tab
                || (tab_id.is_none() && self.ai_panel_visible && !active_is_other_ai_tab);
            let title = tab_id
                .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
                .map(|t| t.title.clone())
                .or_else(|| path.as_deref().map(title_from_chat_path))
                .or_else(|| (!self.ai.messages.is_empty()).then(|| self.derive_ai_session_title()))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "AI 对话".to_owned());
            return Some(AiNoticeRoute {
                session_gen: sgen,
                tab_id,
                chat_path: path,
                title,
                is_visible,
            });
        }

        let bg = self
            .ai
            .background_sessions
            .iter()
            .find(|b| b.request_id == request_id)?;
        let sgen = bg.session_gen;
        let path = bg.active_chat_path.clone();
        let tab_id = self
            .ai_chat_tab_gens
            .iter()
            .find(|(tid, g)| **g == sgen && self.ai_chat_tabs.contains_key(tid))
            .map(|(&tid, _)| tid)
            .or_else(|| {
                let p = path.as_deref()?;
                self.ai_chat_tabs
                    .iter()
                    .find(|(_, opt)| opt.as_deref() == Some(p))
                    .map(|(&tid, _)| tid)
            });
        let title = tab_id
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .map(|t| t.title.clone())
            .or_else(|| path.as_deref().map(title_from_chat_path))
            .or_else(|| {
                bg.messages
                    .iter()
                    .find(|m| m.role == AiRole::User && !m.content.trim().is_empty())
                    .map(|m| m.content.lines().next().unwrap_or("").trim().chars().take(24).collect())
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "AI 对话".to_owned());
        Some(AiNoticeRoute {
            session_gen: sgen,
            tab_id,
            chat_path: path,
            title,
            is_visible: false,
        })
    }

    fn summarize_ai_notice_body(raw: &str) -> String {
        let collapsed: String = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let trimmed = collapsed.trim();
        let mut chars = trimmed.chars();
        let snippet: String = chars.by_ref().take(96).collect();
        if chars.next().is_some() {
            format!("{snippet}…")
        } else {
            snippet
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_ai_chat_notice(
        &mut self,
        dedup_key: Option<String>,
        session_gen: u64,
        tab_id: Option<u64>,
        chat_path: Option<PathBuf>,
        title: String,
        message: String,
        tone: NoticeTone,
        duration_ms: u64,
        count_unread: bool,
    ) {
        self.push_notice_item(
            dedup_key,
            None,
            None,
            "AI 助手".to_owned(),
            title,
            message,
            tone,
            None,
            None,
            Vec::new(),
            Some(NoticeActionTarget::OpenAiChat {
                tab_id,
                chat_path,
                session_gen,
            }),
            false,
            Some(duration_ms),
            count_unread,
        );
    }

    fn open_plugin_notice_page(&mut self, plugin_id: &str) {
        let Some(info) = self
            .plugins
            .list
            .iter()
            .find(|p| p.manifest.id.eq_ignore_ascii_case(plugin_id))
            .cloned()
        else {
            self.open_plugins_tab();
            return;
        };
        let target_id = info.manifest.id.clone();
        if let Some(bundle) = info
            .bundle_dir
            .clone()
            .or_else(|| bundle_dir_for_entry(&info.path))
            && info.has_render_hook
        {
            self.open_plugin_bundle_tab(bundle);
            self.request_plugin_page_render(&target_id);
        } else {
            self.open_plugins_tab();
            self.plugins.selected_id = Some(target_id);
            self.refresh_selected_plugin_logs();
        }
    }

    /// Applies a live [`PluginHostEvent`] emitted by a plugin (`fs.notice`, `fs.notify`,
    /// `fs.clipboard`, `fs.repeater.open`, `fs.terminal.run`, `fs.history` mutations) on the UI thread.
    pub fn apply_plugin_host_event(&mut self, event: PluginHostEvent) {
        match event {
            PluginHostEvent::Notify {
                plugin_id,
                message,
                tone,
            } => {
                self.push_plugin_notice(
                    &plugin_id,
                    PluginNoticeSpec {
                        key: None,
                        title: None,
                        message: message.clone(),
                        tone,
                        sticky: false,
                        duration_ms: None,
                        progress: None,
                        badge: None,
                        count_unread: true,
                        actions: Vec::new(),
                        on_click: None,
                    },
                );
                self.status_message = Some(message);
            }
            PluginHostEvent::NoticePush { plugin_id, spec } => {
                let status_line = spec
                    .title
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .map(|t| format!("{t}: {}", spec.message))
                    .unwrap_or_else(|| spec.message.clone());
                self.push_plugin_notice(&plugin_id, spec);
                self.status_message = Some(status_line);
            }
            PluginHostEvent::NoticeUpdate {
                plugin_id,
                key,
                patch,
            } => {
                self.update_plugin_notice(&plugin_id, &key, patch);
            }
            PluginHostEvent::NoticeDismiss { plugin_id, key } => {
                self.dismiss_plugin_notice(&plugin_id, &key);
            }
            PluginHostEvent::NoticeClear { plugin_id } => {
                self.clear_plugin_notices(&plugin_id);
            }
            PluginHostEvent::SetBadge { plugin_id, badge } => match badge {
                Some(spec) => {
                    self.plugin_badges.insert(
                        plugin_id,
                        SidebarBadge {
                            text: spec.text,
                            tone: spec.tone.into(),
                        },
                    );
                }
                None => {
                    self.plugin_badges.remove(&plugin_id);
                }
            },
            PluginHostEvent::CopyClipboard { text } => {
                self.plugins.pending_clipboard_text = Some(text);
            }
            PluginHostEvent::OpenRepeater(spec) => {
                self.apply_plugin_action_effects(
                    "插件",
                    "保存为 Request",
                    None,
                    None,
                    ActionEffects {
                        open_repeater: Some(spec),
                        ..Default::default()
                    },
                );
            }
            PluginHostEvent::RunTerminal(spec) => {
                self.apply_plugin_action_effects(
                    "插件",
                    "发送到终端",
                    None,
                    None,
                    ActionEffects {
                        send_to_terminal: Some(spec),
                        ..Default::default()
                    },
                );
            }
            PluginHostEvent::OpenWorkspaceFile { relative_path } => {
                self.refresh_file_tree();
                self.apply_plugin_action_effects(
                    "插件",
                    "打开工作区文件",
                    None,
                    None,
                    ActionEffects {
                        open_file: Some(floatsuite_plugin::OpenFileSpec { relative_path }),
                        ..Default::default()
                    },
                );
            }
            PluginHostEvent::OpenBrowser {
                url,
                browser,
                use_proxy,
            } => {
                if let Err(err) = self.launch_gui_browser_with_proxy(
                    browser.as_deref(),
                    url.as_deref(),
                    use_proxy,
                ) {
                    self.set_status_message(err);
                }
            }
            PluginHostEvent::BrowserConsoleLog {
                source_label,
                target_title,
                code,
                result_text,
                ok,
                elapsed_ms,
            } => {
                let source = if source_label.starts_with("AI Agent") {
                    crate::backend::BrowserConsoleSource::Agent
                } else {
                    crate::backend::BrowserConsoleSource::Plugin
                };
                self.browser_console_push_entry(crate::backend::BrowserConsoleEntry {
                    id: 0,
                    timestamp_ms: crate::backend::now_unix_ms(),
                    source,
                    source_label,
                    target_title,
                    code_or_summary: code,
                    result_text,
                    value_type: if ok { "string" } else { "error" }.to_owned(),
                    console_logs: Vec::new(),
                    dialogs: Vec::new(),
                    ok,
                    elapsed_ms,
                });
            }
            PluginHostEvent::HistoryChanged => {
                self.refresh_history_query();
            }
        }
    }

    /// Applies structured [`ActionEffects`] returned by a plugin action on the UI thread.
    pub fn apply_plugin_action_effects(
        &mut self,
        plugin_name: &str,
        action_title: &str,
        repeater_tab_id: Option<u64>,
        proxy_req_id: Option<u64>,
        effects: ActionEffects,
    ) {
        self.apply_plugin_action_effects_with_selection(
            plugin_name,
            action_title,
            repeater_tab_id,
            proxy_req_id,
            None,
            effects,
        );
    }

    /// Applies structured [`ActionEffects`] returned by a plugin action on the UI thread,
    /// including optional exact-range in-place selection replacement (`replaceSelection`).
    pub fn apply_plugin_action_effects_with_selection(
        &mut self,
        plugin_name: &str,
        action_title: &str,
        repeater_tab_id: Option<u64>,
        proxy_req_id: Option<u64>,
        selection_target: Option<PluginSelectionTarget>,
        effects: ActionEffects,
    ) {
        let mut summary_parts: Vec<String> = Vec::new();

        if let Some(copy_text) = effects.copy {
            self.plugins.pending_clipboard_text = Some(copy_text);
            summary_parts.push("已复制到剪贴板".to_owned());
        }

        if let Some(replacement) = effects.replace_selection {
            match selection_target {
                None => {
                    summary_parts.push("当前视图为只读或无有效选区，已跳过替换".to_owned());
                }
                Some(target) => {
                    let applied = match target.kind {
                        PluginSelectionTargetKind::EditorFile { tab_id, file_id } => {
                            let mut dirty_out: Option<bool> = None;
                            let ok = if let Some(file) = self.files.get_mut(&file_id) {
                                if file.content.get(target.range.clone())
                                    == Some(target.expected_text.as_str())
                                {
                                    if file.undo_stack.len() >= 200 {
                                        file.undo_stack.remove(0);
                                    }
                                    file.undo_stack.push(EditorSnapshot {
                                        content: file.content.clone(),
                                        cursor: file.cursor,
                                        anchor: file.anchor,
                                    });
                                    file.redo_stack.clear();
                                    let norm = replacement
                                        .replace("\r\n", "\n")
                                        .replace('\r', "\n");
                                    file.content.replace_range(target.range.clone(), &norm);
                                    file.anchor = target.range.start;
                                    file.cursor = target.range.start + norm.len();
                                    file.preferred_col = None;
                                    file.find.cache_valid = false;
                                    file.pending_focus_editor = true;
                                    file.dirty = file.content != file.saved_content;
                                    dirty_out = Some(file.dirty);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if let Some(dirty) = dirty_out {
                                self.set_tab_dirty(tab_id, dirty);
                            }
                            ok
                        }
                        PluginSelectionTargetKind::RepeaterInline { tab_id, rep_id } => {
                            let mut dirty_out: Option<bool> = None;
                            let ok = if let Some(rep) = self.repeaters.get_mut(&rep_id) {
                                if !rep.parse_failed
                                    && apply_selection_replace_on_buffer(
                                        &mut rep.raw_editor,
                                        &mut rep.req_canvas,
                                        &target.range,
                                        &target.expected_text,
                                        &replacement,
                                    )
                                {
                                    rep.dirty = rep.compute_dirty();
                                    dirty_out = Some(rep.dirty);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if let Some(dirty) = dirty_out {
                                self.set_tab_dirty(tab_id, dirty);
                            }
                            ok
                        }
                        PluginSelectionTargetKind::RepeaterHead { tab_id, rep_id } => {
                            let mut dirty_out: Option<bool> = None;
                            let ok = if let Some(rep) = self.repeaters.get_mut(&rep_id) {
                                if !rep.parse_failed
                                    && apply_selection_replace_on_buffer(
                                        &mut rep.head_text,
                                        &mut rep.req_canvas,
                                        &target.range,
                                        &target.expected_text,
                                        &replacement,
                                    )
                                {
                                    rep.dirty = rep.compute_dirty();
                                    dirty_out = Some(rep.dirty);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if let Some(dirty) = dirty_out {
                                self.set_tab_dirty(tab_id, dirty);
                            }
                            ok
                        }
                        PluginSelectionTargetKind::ProxyInline { req_id } => {
                            if self.proxy.editor_req_id == Some(req_id)
                                && apply_selection_replace_on_buffer(
                                    &mut self.proxy.editor_unified,
                                    &mut self.proxy.editor_canvas,
                                    &target.range,
                                    &target.expected_text,
                                    &replacement,
                                )
                            {
                                self.proxy.editor_dirty = true;
                                self.proxy.pretty_dirty = true;
                                self.proxy.hex_dirty = true;
                                self.proxy.resp_rendered_dirty = true;
                                true
                            } else {
                                false
                            }
                        }
                        PluginSelectionTargetKind::ProxyHead { req_id } => {
                            if self.proxy.editor_req_id == Some(req_id)
                                && apply_selection_replace_on_buffer(
                                    &mut self.proxy.editor_head,
                                    &mut self.proxy.editor_canvas,
                                    &target.range,
                                    &target.expected_text,
                                    &replacement,
                                )
                            {
                                self.proxy.editor_dirty = true;
                                self.proxy.pretty_dirty = true;
                                self.proxy.hex_dirty = true;
                                self.proxy.resp_rendered_dirty = true;
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if applied {
                        summary_parts.push("已原地替换选区".to_owned());
                    } else {
                        summary_parts.push("目标内容已变更，已跳过选区替换".to_owned());
                    }
                }
            }
        }

        if let Some(mutation) = effects.replace_proxy
            && let Some(req_id) = proxy_req_id
        {
            let queued_dir = self
                .proxy
                .queue
                .iter()
                .find(|r| r.id == req_id)
                .map(|r| r.direction);
            if let Some(direction) = queued_dir {
                let is_response = direction == InterceptDirection::Response;
                if self.proxy.editor_req_id != Some(req_id) && self.proxy.editor_dirty {
                    summary_parts.push("当前拦截请求有未保存修改，已跳过 replaceProxy".to_owned());
                } else {
                    if self.proxy.editor_req_id != Some(req_id) {
                        self.select_intercept(req_id);
                    }
                    if self.proxy.editor_req_id == Some(req_id) {
                        let prev_buf = if self.proxy.is_inline_editable() {
                            self.proxy.editor_unified.clone()
                        } else {
                            self.proxy.editor_head.clone()
                        };
                        if self.proxy.editor_canvas.undo_stack.len() >= 200 {
                            self.proxy.editor_canvas.undo_stack.remove(0);
                        }
                        self.proxy.editor_canvas.undo_stack.push(EditorSnapshot {
                            content: prev_buf,
                            cursor: self.proxy.editor_canvas.cursor,
                            anchor: self.proxy.editor_canvas.anchor,
                        });
                        self.proxy.editor_canvas.redo_stack.clear();
                        self.proxy.editor_canvas.find.cache_valid = false;
                        self.proxy.editor_canvas.pending_focus_editor = true;
                        if let Some(auto_cl) = mutation.auto_content_length {
                            self.proxy.auto_content_length = auto_cl;
                        }
                        if let Some(raw_text) = mutation.raw {
                            let (new_head, new_body_text) = split_head_and_body_str(&raw_text);
                            self.proxy.editor_head = new_head;
                            self.proxy.editor_body = RequestBody::Utf8(new_body_text);
                        } else {
                            let (cur_head, cur_body) = if self.proxy.is_inline_editable() {
                                let normalized = self.proxy.editor_unified.replace("\r\n", "\n");
                                match normalized.split_once("\n\n") {
                                    Some((h, b)) => {
                                        (h.to_owned(), RequestBody::Utf8(b.to_owned()))
                                    }
                                    None => (normalized, RequestBody::Utf8(String::new())),
                                }
                            } else {
                                (
                                    self.proxy.editor_head.clone(),
                                    self.proxy.editor_body.clone(),
                                )
                            };
                            let mut headers = parse_raw_header_pairs(cur_head.as_bytes());
                            if let Some(hdr_edit) = mutation.headers {
                                apply_header_edit(&mut headers, hdr_edit);
                            }
                            let mut new_head = if is_response {
                                cur_head
                                    .lines()
                                    .next()
                                    .filter(|l| !l.trim().is_empty())
                                    .unwrap_or("HTTP/1.1 200 OK")
                                    .trim()
                                    .to_owned()
                            } else {
                                let (cur_method, cur_target) = parse_request_start_line(&cur_head);
                                let (cur_path, cur_query) = match cur_target.split_once('?') {
                                    Some((p, q)) => (p.to_owned(), q.to_owned()),
                                    None => (cur_target, String::new()),
                                };
                                let new_method = mutation.method.unwrap_or(cur_method);
                                let (new_path, new_query) = resolve_updated_target(
                                    &cur_path,
                                    &cur_query,
                                    mutation.path.as_deref(),
                                    mutation.query.as_deref(),
                                );
                                let target_combined =
                                    combine_path_and_query(&new_path, &new_query);
                                format!("{new_method} {target_combined} HTTP/1.1")
                            };
                            for (k, v) in &headers {
                                new_head.push_str("\r\n");
                                new_head.push_str(k);
                                new_head.push_str(": ");
                                new_head.push_str(v);
                            }
                            self.proxy.editor_head = new_head;
                            self.proxy.editor_body = if let Some(new_body_bytes) = mutation.body {
                                match String::from_utf8(new_body_bytes) {
                                    Ok(text) => RequestBody::Utf8(text),
                                    Err(e) => RequestBody::RawBytes(e.into_bytes()),
                                }
                            } else {
                                cur_body
                            };
                        }
                        let inline = self.proxy.is_inline_editable();
                        self.proxy.editor_unified = match &self.proxy.editor_body {
                            RequestBody::Utf8(b) if inline && b.is_empty() => {
                                self.proxy.editor_head.clone()
                            }
                            RequestBody::Utf8(b) if inline => {
                                format!("{}\n\n{b}", self.proxy.editor_head)
                            }
                            _ => self.proxy.editor_head.clone(),
                        };
                        if !inline {
                            let (preview, notice) =
                                format_body_protection_preview(&self.proxy.editor_body);
                            self.proxy.editor_body_preview = preview;
                            self.proxy.editor_body_notice = notice;
                        } else {
                            self.proxy.editor_body_preview.clear();
                            self.proxy.editor_body_notice = None;
                        }
                        self.proxy.editor_dirty = true;
                        self.proxy.pretty_dirty = true;
                        self.proxy.hex_dirty = true;
                        self.proxy.resp_rendered_dirty = true;
                        summary_parts.push(if is_response {
                            "已更新拦截响应".to_owned()
                        } else {
                            "已更新拦截请求".to_owned()
                        });
                    }
                }
            } else {
                summary_parts.push("目标拦截请求已放行或丢弃".to_owned());
            }
        }

        if let Some(mutation) = effects.replace_repeater
            && let Some(tab_id) = repeater_tab_id
            && let Some(rep) = self.repeaters.get_mut(&tab_id)
        {
            let prev_buf = if rep.is_inline_editable() {
                rep.raw_editor.clone()
            } else {
                rep.head_text.clone()
            };
            if rep.req_canvas.undo_stack.len() >= 200 {
                rep.req_canvas.undo_stack.remove(0);
            }
            rep.req_canvas.undo_stack.push(EditorSnapshot {
                content: prev_buf,
                cursor: rep.req_canvas.cursor,
                anchor: rep.req_canvas.anchor,
            });
            rep.req_canvas.redo_stack.clear();
            rep.req_canvas.find.cache_valid = false;
            rep.req_canvas.pending_focus_editor = true;
            if let Some(raw_text) = mutation.raw {
                if let Ok(parsed_doc) = parse_http_file(&raw_text) {
                    rep.scheme = mutation.scheme.unwrap_or(parsed_doc.target.scheme);
                    rep.host = mutation.host.unwrap_or(parsed_doc.target.host);
                    rep.port = mutation
                        .port
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| parsed_doc.target.port.to_string());
                    rep.auto_content_length = mutation
                        .auto_content_length
                        .unwrap_or(parsed_doc.auto_content_length);
                    rep.head_text = parsed_doc.head_text;
                    rep.body = parsed_doc.body;
                } else {
                    if let Some(scheme) = mutation.scheme {
                        rep.scheme = scheme;
                    }
                    if let Some(host) = mutation.host {
                        rep.host = host;
                    }
                    if let Some(port) = mutation.port {
                        rep.port = port.to_string();
                    }
                    if let Some(auto_cl) = mutation.auto_content_length {
                        rep.auto_content_length = auto_cl;
                    }
                    let (new_head, new_body_text) = split_head_and_body_str(&raw_text);
                    rep.head_text = new_head;
                    rep.body = RequestBody::Utf8(new_body_text);
                }
            } else {
                if let Some(scheme) = mutation.scheme {
                    rep.scheme = scheme;
                }
                if let Some(host) = mutation.host {
                    rep.host = host;
                }
                if let Some(port) = mutation.port {
                    rep.port = port.to_string();
                }
                if let Some(auto_cl) = mutation.auto_content_length {
                    rep.auto_content_length = auto_cl;
                }

                let cur_doc = rep.to_doc();
                let (cur_method, cur_target) = parse_request_start_line(&cur_doc.head_text);
                let (cur_path, cur_query) = match cur_target.split_once('?') {
                    Some((p, q)) => (p.to_owned(), q.to_owned()),
                    None => (cur_target, String::new()),
                };
                let new_method = mutation.method.unwrap_or(cur_method);
                let (new_path, new_query) = resolve_updated_target(
                    &cur_path,
                    &cur_query,
                    mutation.path.as_deref(),
                    mutation.query.as_deref(),
                );
                let mut headers = parse_raw_header_pairs(cur_doc.head_text.as_bytes());
                if let Some(hdr_edit) = mutation.headers {
                    apply_header_edit(&mut headers, hdr_edit);
                }
                let target_combined = combine_path_and_query(&new_path, &new_query);
                let mut new_head = format!("{new_method} {target_combined} HTTP/1.1");
                for (k, v) in &headers {
                    new_head.push_str("\r\n");
                    new_head.push_str(k);
                    new_head.push_str(": ");
                    new_head.push_str(v);
                }
                rep.head_text = new_head;

                if let Some(new_body_bytes) = mutation.body {
                    rep.body = match String::from_utf8(new_body_bytes) {
                        Ok(text) => RequestBody::Utf8(text),
                        Err(e) => RequestBody::RawBytes(e.into_bytes()),
                    };
                } else {
                    // Preserve unsaved live inline body edits parsed into `cur_doc.body`.
                    rep.body = cur_doc.body;
                }
            }
            let inline = rep.is_inline_editable();
            rep.raw_editor = match &rep.body {
                RequestBody::Utf8(b) if inline && b.is_empty() => rep.head_text.clone(),
                RequestBody::Utf8(b) if inline => format!("{}\n\n{b}", rep.head_text),
                _ => rep.head_text.clone(),
            };
            if !inline {
                let (preview, notice) = format_body_protection_preview(&rep.body);
                rep.body_preview_text = preview;
                rep.body_preview_notice = notice;
            } else {
                rep.body_preview_text.clear();
                rep.body_preview_notice = None;
            }
            rep.parse_failed = false;
            let dirty = rep.compute_dirty();
            rep.dirty = dirty;
            self.set_tab_dirty(tab_id, dirty);
            summary_parts.push("已更新 Request".to_owned());
        }

        if let Some(spec) = effects.open_repeater {
            let target_combined = combine_path_and_query(&spec.path, &spec.query);
            let mut head = format!("{} {target_combined} HTTP/1.1", spec.method);
            let mut has_host = false;
            for (k, v) in &spec.headers {
                if k.eq_ignore_ascii_case("host") {
                    has_host = true;
                }
                head.push_str("\r\n");
                head.push_str(k);
                head.push_str(": ");
                head.push_str(v);
            }
            if !has_host {
                head.push_str("\r\nHost: ");
                head.push_str(&spec.host);
            }
            let body = match String::from_utf8(spec.body) {
                Ok(text) => RequestBody::Utf8(text),
                Err(e) => RequestBody::RawBytes(e.into_bytes()),
            };
            let doc = HttpFileDoc {
                target: TargetEndpoint {
                    scheme: spec.scheme,
                    host: spec.host,
                    port: spec.port,
                },
                head_text: head,
                body,
                auto_content_length: true,
            };
            let slug = spec.name.as_deref().unwrap_or("plugin-request");
            let path = self
                .workspace
                .as_ref()
                .and_then(|ws| ws.create_repeater_file(slug, &doc).ok());
            let title = path
                .as_deref()
                .map(file_label)
                .unwrap_or_else(|| format!("{slug}.http"));
            let id = self.alloc_tab_id();
            self.repeaters
                .insert(id, RepeaterTabState::from_doc(path.clone(), doc));
            self.tabs
                .push(TabEntry::new(id, TabKind::Repeater(id), title, false));
            self.active_tab_id = Some(id);
            if path.is_some() {
                self.refresh_file_tree();
            }
            summary_parts.push("已打开新 Request".to_owned());
        }

        if let Some(save_spec) = effects.save_file {
            if let Some(ws) = &self.workspace {
                match ws.save_plugin_file(
                    &save_spec.relative_path,
                    &save_spec.bytes,
                    save_spec.overwrite,
                ) {
                    Ok(saved_path) => {
                        self.refresh_file_tree();
                        if save_spec.open {
                            self.open_path(saved_path.clone());
                        }
                        summary_parts.push(format!("已保存 {}", file_label(&saved_path)));
                    }
                    Err(err) => {
                        self.status_message = Some(format!(
                            "插件「{plugin_name}」保存文件被拒绝: {err}"
                        ));
                        return;
                    }
                }
            } else {
                self.status_message = Some("请先打开工作区再保存插件输出文件".to_owned());
                return;
            }
        }

        if let Some(ai_spec) = effects.send_to_ai {
            self.apply_send_to_ai_spec(ai_spec);
            summary_parts.push("已发送到 AI 助手".to_owned());
        }

        if let Some(term_spec) = effects.send_to_terminal {
            self.apply_send_to_terminal_spec(term_spec);
            summary_parts.push("已发送到终端".to_owned());
        }

        if let Some(hist_spec) = effects.open_history {
            self.apply_open_history_spec(hist_spec);
            summary_parts.push("已切换到 History".to_owned());
        }

        if let Some(file_spec) = effects.open_file {
            if let Some(ws) = &self.workspace {
                match resolve_safe_workspace_file(&ws.root, &file_spec.relative_path) {
                    Ok(full) => {
                        self.open_path(full.clone());
                        summary_parts.push(format!("已打开 {}", file_label(&full)));
                    }
                    Err(err) => {
                        self.status_message =
                            Some(format!("插件「{plugin_name}」打开文件被拒绝: {err}"));
                        return;
                    }
                }
            } else {
                self.status_message = Some("请先打开工作区再打开文件".to_owned());
                return;
            }
        }

        if let Some(db_spec) = effects.open_database {
            self.apply_open_database_spec(db_spec);
            summary_parts.push("已打开数据表".to_owned());
        }

        if let Some(plugin_spec) = effects.open_plugin {
            if let Some(target_name) = self.apply_open_plugin_spec(plugin_spec) {
                summary_parts.push(format!("已发送到插件「{target_name}」"));
            } else {
                summary_parts.push("目标插件未找到".to_owned());
            }
        }

        if let Some(notice_spec) = effects.notice {
            let owner_id = self
                .plugins
                .list
                .iter()
                .find(|p| p.manifest.name == plugin_name || p.manifest.id == plugin_name)
                .map(|p| p.manifest.id.clone())
                .unwrap_or_else(|| plugin_name.to_owned());
            self.push_plugin_notice(&owner_id, notice_spec);
        }

        if let Some(notify) = effects.notify {
            self.status_message = Some(notify);
        } else if !summary_parts.is_empty() {
            self.status_message = Some(format!(
                "插件「{plugin_name}」· {action_title}：{}",
                summary_parts.join("，")
            ));
        } else {
            self.status_message = Some(format!("插件「{plugin_name}」· {action_title} 已完成"));
        }
    }

    fn apply_send_to_ai_spec(&mut self, spec: SendToAiSpec) {
        self.ai_panel_visible = true;
        self.ai.focus_input_requested = true;
        let attached = spec
            .context
            .filter(|c| !c.trim().is_empty())
            .map(|payload| AiAttachedContext {
                label: spec
                    .context_label
                    .filter(|l| !l.trim().is_empty())
                    .unwrap_or_else(|| "插件上下文".to_owned()),
                payload,
            });
        if spec.auto_send && !self.ai.sending {
            let prompt = if spec.prompt.trim().is_empty() {
                "请分析附带的插件数据。".to_owned()
            } else {
                spec.prompt
            };
            self.send_ai_prompt(prompt, attached);
        } else {
            if let Some(att) = attached {
                self.ai.attached_context = Some(att);
            }
            if !spec.prompt.trim().is_empty() {
                self.ai.input = spec.prompt;
            }
        }
    }

    fn apply_send_to_terminal_spec(&mut self, spec: SendToTerminalSpec) {
        self.bottom_terminal_open = true;
        if spec.new_tab || self.bottom_terminals.is_empty() {
            self.add_bottom_terminal();
        }
        let idx = self
            .active_bottom_terminal
            .min(self.bottom_terminals.len().saturating_sub(1));
        if let Some(term) = self.bottom_terminals.get(idx)
            && let Some(session) = term.session.as_ref()
        {
            let mut bytes = spec.command.into_bytes();
            if spec.run && !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            let _ = session.write_bytes(&bytes);
        }
    }

    fn apply_open_history_spec(&mut self, spec: OpenHistorySpec) {
        self.open_history_tab();
        if let Some(search) = spec.search {
            self.history.filter.search = search;
        }
        if let Some(method) = spec.method {
            let trimmed = method.trim().to_ascii_uppercase();
            if trimmed.is_empty() || trimmed == "*" || trimmed == "ALL" {
                self.history.filter.method = None;
                self.history.method_filter = "ALL".to_owned();
            } else {
                self.history.filter.method = Some(trimmed.clone());
                self.history.method_filter = trimmed;
            }
        }
        if let Some(sc) = spec.status_class {
            let trimmed = sc.trim().to_ascii_lowercase();
            let (cls, label) = match trimmed.as_str() {
                "2xx" | "2" => (Some(2), "2xx"),
                "3xx" | "3" => (Some(3), "3xx"),
                "4xx" | "4" => (Some(4), "4xx"),
                "5xx" | "5" => (Some(5), "5xx"),
                _ => (None, "ALL"),
            };
            self.history.filter.status_class = cls;
            self.history.status_filter = label.to_owned();
        }
        self.active_history_req_id = self.backend.query_history(self.history.filter.clone());
    }

    fn is_sqlite_file_path(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                e.eq_ignore_ascii_case("db")
                    || e.eq_ignore_ascii_case("sqlite")
                    || e.eq_ignore_ascii_case("sqlite3")
            })
    }

    fn apply_open_database_spec(&mut self, spec: OpenDatabaseSpec) {
        let Some(ws) = &self.workspace else {
            return;
        };
        let data_dir = ws.data_dir();
        let mut found_db: Option<PathBuf> = None;
        if let Ok(entries) = fs::read_dir(&data_dir) {
            'outer: for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && Self::is_sqlite_file_path(&p) {
                    found_db = Some(p);
                    break;
                }
                if p.is_dir()
                    && let Ok(sub) = fs::read_dir(&p)
                {
                    for s in sub.flatten() {
                        let sp = s.path();
                        if sp.is_file() && Self::is_sqlite_file_path(&sp) {
                            found_db = Some(sp);
                            break 'outer;
                        }
                    }
                }
            }
        }
        let Some(db_path) = found_db else {
            self.set_status_message("当前 .floatsuite/data/ 目录下尚无 SQLite 数据库文件");
            return;
        };
        self.open_database_tab(db_path.clone());
        if let Some(table) = spec.table.filter(|t| !t.trim().is_empty())
            && let Some((&db_id, _)) = self.databases.iter().find(|(_, st)| st.path == db_path)
        {
            self.select_database_table(db_id, table);
        }
    }

    fn apply_open_plugin_spec(&mut self, spec: OpenPluginSpec) -> Option<String> {
        let info = self
            .plugins
            .list
            .iter()
            .find(|p| p.manifest.id.eq_ignore_ascii_case(&spec.plugin_id))
            .cloned()?;
        let target_id = info.manifest.id.clone();
        let target_name = info.manifest.name.clone();
        if let Some(bundle) = info.bundle_dir.clone().or_else(|| bundle_dir_for_entry(&info.path)) {
            self.open_plugin_bundle_tab(bundle);
        } else {
            self.open_path(info.path.clone());
        }
        if let Some(event_id) = spec.event_id.filter(|s| !s.trim().is_empty()) {
            self.dispatch_plugin_page_event(&target_id, &event_id, spec.payload);
        } else {
            self.request_plugin_page_render(&target_id);
        }
        Some(target_name)
    }

    /// Opens a plugin page row/node [`PluginUiItemContext`] directly in a new Repeater tab.
    pub fn open_plugin_context_in_repeater(&mut self, ctx: PluginUiItemContext) {
        let Some(req) = ctx.request else {
            return;
        };
        let spec = request_ref_to_repeater_spec(&req);
        let effects = ActionEffects {
            open_repeater: Some(spec),
            ..Default::default()
        };
        self.apply_plugin_action_effects("插件页", "保存为 Request", None, None, effects);
    }

    /// Forwards a plugin page row/node [`PluginUiItemContext`]'s request to a downstream proxy.
    pub fn forward_plugin_context_to_downstream(
        &mut self,
        ctx: PluginUiItemContext,
        downstream_name: Option<&str>,
    ) {
        let Some(req) = ctx.request else {
            return;
        };
        let spec = request_ref_to_repeater_spec(&req);
        let scheme = if spec.scheme.trim().is_empty() {
            "http".to_owned()
        } else {
            spec.scheme.trim().to_ascii_lowercase()
        };
        let host = spec.host;
        if host.trim().is_empty() {
            self.status_message = Some("插件报文缺少目标 Host，无法发送到下游".to_owned());
            return;
        }
        let port = if spec.port > 0 {
            spec.port
        } else if scheme == "https" {
            443
        } else {
            80
        };
        let target = TargetEndpoint { scheme, host, port };
        let method = if spec.method.trim().is_empty() {
            "GET".to_owned()
        } else {
            spec.method.trim().to_ascii_uppercase()
        };
        let path = if spec.path.is_empty() {
            "/".to_owned()
        } else {
            spec.path
        };
        let target_path = if spec.query.is_empty() {
            path
        } else {
            format!("{path}?{}", spec.query)
        };
        let mut head = format!("{method} {target_path} HTTP/1.1\n");
        let mut has_host = false;
        for (k, v) in &spec.headers {
            if k.eq_ignore_ascii_case("host") {
                has_host = true;
            }
            head.push_str(&format!("{k}: {v}\n"));
        }
        if !has_host {
            let host_hdr = if (target.scheme == "https" && target.port == 443)
                || (target.scheme == "http" && target.port == 80)
            {
                target.host.clone()
            } else {
                format!("{}:{}", target.host, target.port)
            };
            head.push_str(&format!("Host: {host_hdr}\n"));
        }
        let body = match std::str::from_utf8(&spec.body) {
            Ok(s) if !spec.body.contains(&0) => RequestBody::Utf8(s.to_owned()),
            _ => RequestBody::RawBytes(spec.body),
        };
        let doc = HttpFileDoc {
            target: target.clone(),
            auto_content_length: true,
            head_text: head,
            body,
        };
        let raw_wire = doc.to_wire_bytes();
        self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
    }

    /// Sends a plugin page row/node [`PluginUiItemContext`] to the AI assistant sidebar.
    pub fn send_plugin_context_to_ai(&mut self, ctx: PluginUiItemContext) {
        let (label, payload) = format_plugin_item_context_for_ai(&ctx);
        self.apply_send_to_ai_spec(SendToAiSpec {
            prompt: String::new(),
            context: Some(payload),
            context_label: Some(label),
            auto_send: false,
        });
        self.status_message = Some("已附带到 AI 助手".to_owned());
    }

    /// Sends a cURL (or raw command/URL) built from [`PluginUiItemContext`] to the floating terminal.
    pub fn send_plugin_context_to_terminal(&mut self, ctx: PluginUiItemContext) {
        let command = if let Some(req) = ctx.request.as_ref() {
            build_curl_from_request_ref(req)
        } else if let Some(text) = ctx.text.as_deref().filter(|s| !s.trim().is_empty()) {
            text.to_owned()
        } else if let Some(url) = ctx.url.as_deref().filter(|s| !s.trim().is_empty()) {
            format!("curl -i '{url}'")
        } else {
            return;
        };
        self.apply_send_to_terminal_spec(SendToTerminalSpec {
            command,
            run: false,
            new_tab: false,
        });
        self.status_message = Some("已发送到终端".to_owned());
    }

    /// Switches to History and filters by the host/URL from [`PluginUiItemContext`].
    pub fn filter_history_by_plugin_context(&mut self, ctx: PluginUiItemContext) {
        let search = ctx
            .host
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ctx.request
                    .as_ref()
                    .and_then(|r| r.host.clone())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| ctx.url.filter(|s| !s.trim().is_empty()))
            .unwrap_or_default();
        self.apply_open_history_spec(OpenHistorySpec {
            search: Some(search),
            method: None,
            status_class: None,
        });
        self.status_message = Some("已在 History 中筛选".to_owned());
    }

    /// Executes another installed plugin's `onAction` using request/response data from a plugin page row or HTTP view.
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_plugin_page_cross_action(
        &mut self,
        target: ActionTarget,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        ctx: PluginUiItemContext,
    ) {
        let request = ctx.request.as_ref().map(request_ref_to_action_data);
        let response = ctx.response.as_ref().map(|r| {
            let headers = flatten_json_headers(&r.headers);
            let content_encoding = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
                .map(|(_, v)| v.clone());
            ActionResponseData {
                status: r.status.unwrap_or(200),
                reason: r
                    .reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "OK".to_owned()),
                headers,
                body: std::sync::Arc::from(r.body.as_deref().unwrap_or("").as_bytes().to_vec()),
                content_encoding,
            }
        });
        let action_ctx = ActionContext {
            target,
            history: None,
            request,
            response,
            file: None,
            folder: None,
            selection: ctx.text,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            None,
            action_ctx,
        );
    }

    /// Opens a `.http` file as a Repeater tab (or focuses it if already open).
    pub fn open_repeater_file(&mut self, path: PathBuf) {
        self.tree_selected = Some(path.clone());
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
        let req_path_for_cache = state.path.clone();
        self.repeaters.insert(id, state);
        self.tabs
            .push(TabEntry::new(id, TabKind::Repeater(id), title, false));
        self.active_tab_id = Some(id);
        if let (Some(ws_root), Some(req_path)) = (
            self.workspace.as_ref().map(|w| w.root.clone()),
            req_path_for_cache,
        ) {
            self.backend
                .load_fuzz_results_async(self.workspace_gen, id, ws_root, req_path);
        }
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
            let fs_dir = ws.floatsuite_dir();
            let repeater_dir = ws.repeater_dir();
            self.refresh_file_tree();
            self.tree_expanded.insert(fs_dir);
            self.tree_expanded.insert(repeater_dir);
            self.open_repeater_file(path);
            return;
        }
        let id = self.alloc_tab_id();
        self.repeaters
            .insert(id, RepeaterTabState::from_doc(None, doc));
        self.tabs.push(TabEntry::new(
            id,
            TabKind::Repeater(id),
            "untitled.http".to_owned(),
            true,
        ));
        self.active_tab_id = Some(id);
    }

    /// Opens a new Terminal tab running a shell in the workspace directory.
    pub fn open_terminal_tab(&mut self) {
        let cwd = self.terminal_cwd();
        let id = self.alloc_tab_id();
        let term = self.create_terminal_state(id, "Terminal".to_owned(), cwd);
        let title = term.display_label().to_owned();
        self.terminals.insert(id, term);
        self.tabs
            .push(TabEntry::new(id, TabKind::Terminal(id), title, false));
        self.active_tab_id = Some(id);
    }

    /// Returns the currently active terminal session inside the floating bottom panel.
    pub fn active_bottom_terminal(&self) -> Option<&TerminalTabState> {
        self.bottom_terminals.get(self.active_bottom_terminal)
    }

    /// Returns a mutable reference to the currently active bottom panel terminal session.
    pub fn active_bottom_terminal_mut(&mut self) -> Option<&mut TerminalTabState> {
        self.bottom_terminals.get_mut(self.active_bottom_terminal)
    }

    /// Spawns a new shell session tab inside the floating bottom terminal panel and focuses it.
    pub fn add_bottom_terminal(&mut self) {
        let cwd = self.terminal_cwd();
        let id = self.next_bottom_terminal_id;
        self.next_bottom_terminal_id = self.next_bottom_terminal_id.saturating_add(1);
        let term = self.create_terminal_state(id, format!("Terminal {id}"), cwd);
        self.bottom_terminals.push(term);
        self.active_bottom_terminal = self.bottom_terminals.len().saturating_sub(1);
        self.bottom_terminal_open = true;
    }

    /// Closes a terminal session tab inside the floating bottom terminal panel.
    /// Closing the last session automatically hides the bottom panel.
    pub fn close_bottom_terminal(&mut self, idx: usize) {
        if idx >= self.bottom_terminals.len() {
            return;
        }
        self.bottom_terminals.remove(idx);
        if self.bottom_terminals.is_empty() {
            self.active_bottom_terminal = 0;
            self.bottom_terminal_open = false;
            self.bottom_terminal_maximized = false;
        } else if self.active_bottom_terminal >= self.bottom_terminals.len() {
            self.active_bottom_terminal = self.bottom_terminals.len() - 1;
        }
    }

    /// Moves the active bottom terminal session up into the main tab bar (matching Winc).
    pub fn promote_bottom_terminal_to_tab(&mut self) {
        if self.active_bottom_terminal >= self.bottom_terminals.len() {
            return;
        }
        let mut term = self.bottom_terminals.remove(self.active_bottom_terminal);
        if self.bottom_terminals.is_empty() {
            self.active_bottom_terminal = 0;
            self.bottom_terminal_open = false;
            self.bottom_terminal_maximized = false;
        } else if self.active_bottom_terminal >= self.bottom_terminals.len() {
            self.active_bottom_terminal = self.bottom_terminals.len() - 1;
        }
        let tab_id = self.alloc_tab_id();
        term.id = tab_id;
        term.pending_focus = true;
        let title = term.display_label().to_owned();
        self.terminals.insert(tab_id, term);
        self.tabs
            .push(TabEntry::new(tab_id, TabKind::Terminal(tab_id), title, false));
        self.active_tab_id = Some(tab_id);
    }

    /// Moves an open main Terminal tab down into the floating bottom terminal panel.
    pub fn demote_terminal_tab_to_panel(&mut self, tab_id: u64) {
        let Some(mut term) = self.terminals.remove(&tab_id) else {
            return;
        };
        term.pending_focus = true;
        if let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.tabs.remove(pos);
            if self.active_tab_id == Some(tab_id) {
                self.active_tab_id = self
                    .tabs
                    .get(pos)
                    .or_else(|| pos.checked_sub(1).and_then(|i| self.tabs.get(i)))
                    .map(|t| t.id);
            }
        }
        self.bottom_terminals.push(term);
        self.active_bottom_terminal = self.bottom_terminals.len().saturating_sub(1);
        self.bottom_terminal_open = true;
    }

    /// Toggles the floating bottom terminal panel, spawning its initial shell on first open
    /// and automatically focusing the terminal canvas when shown.
    pub fn toggle_bottom_terminal(&mut self) {
        self.bottom_terminal_open = !self.bottom_terminal_open;
        if self.bottom_terminal_open {
            if self.bottom_terminals.is_empty() {
                self.add_bottom_terminal();
            } else if let Some(term) = self.active_bottom_terminal_mut() {
                term.pending_focus = true;
            }
        } else {
            self.bottom_terminal_maximized = false;
            self.terminal_focused = false;
            for term in &mut self.bottom_terminals {
                term.pending_focus = false;
            }
        }
    }

    /// Opens a new bottom terminal tab rooted at `dir` (matching Winc's "在终端中打开").
    pub fn open_terminal_in_dir(&mut self, dir: PathBuf) {
        let target_dir = if dir.is_dir() {
            dir
        } else {
            dir.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.terminal_cwd())
        };
        self.bottom_terminal_open = true;
        self.next_bottom_terminal_id = self.next_bottom_terminal_id.saturating_add(1);
        let id = self.next_bottom_terminal_id;
        let title = target_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "终端".to_owned());
        let state = self.create_terminal_state(id, title, target_dir);
        self.bottom_terminals.push(state);
        self.active_bottom_terminal = self.bottom_terminals.len().saturating_sub(1);
    }

    /// Switches the left sidebar to Global Search scoped to `dir` (matching Winc's "在目录中查找").
    pub fn find_in_folder(&mut self, dir: PathBuf) {
        self.sidebar_visible = true;
        self.sidebar_mode = SidebarMode::Search;
        if let Some(ws) = self.workspace.as_ref() {
            if dir == ws.root {
                self.global_search.include_glob.clear();
            } else if let Ok(rel) = dir.strip_prefix(&ws.root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if rel_str.is_empty() {
                    self.global_search.include_glob.clear();
                } else {
                    self.global_search.include_glob = format!("{rel_str}/**");
                    self.global_search.filters_open = true;
                }
            }
        }
        self.global_search.pending_focus_query = true;
    }

    /// Reveals `path` in the OS file manager (Finder / Explorer / xdg-open), matching Winc.
    pub fn reveal_in_file_manager(&mut self, path: PathBuf) {
        if self.temp_config_dir.is_some() {
            // Never launch OS desktop file managers during headless tests.
            self.set_status_message(format!("已在文件管理器中定位 {}", path.display()));
            return;
        }
        let spawn_res = {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open")
                    .arg("-R")
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt as _;
                let clean = strip_windows_verbatim_prefix(&path);
                if path.is_dir() {
                    std::process::Command::new("explorer.exe")
                        .arg(&clean)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .map(|_| ())
                } else {
                    // `explorer.exe` expects `/select,"C:\path with spaces\file"` verbatim.
                    let quoted = clean.replace('"', "");
                    std::process::Command::new("explorer.exe")
                        .raw_arg(format!("/select,\"{quoted}\""))
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .map(|_| ())
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let target = if path.is_dir() {
                    path.as_path()
                } else {
                    path.parent().unwrap_or(path.as_path())
                };
                std::process::Command::new("xdg-open")
                    .arg(target)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
            }
        };
        if let Err(err) = spawn_res {
            self.set_status_message(format!("无法打开系统文件管理器: {err}"));
        }
    }

    /// Opens a file or directory using the operating system's default registered application
    /// (`open` on macOS, `ShellExecuteW` on Windows, `xdg-open` on Linux).
    pub fn open_with_default_app(&mut self, path: PathBuf) {
        if self.temp_config_dir.is_some() {
            // Never launch external desktop apps during headless tests.
            self.set_status_message(format!("已使用默认程序打开 {}", path.display()));
            return;
        }
        let open_res: Result<(), String> = {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open")
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            #[cfg(target_os = "windows")]
            {
                let clean = strip_windows_verbatim_prefix(&path);
                win32_shell_open(&clean)
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                std::process::Command::new("xdg-open")
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        };
        if let Err(err) = open_res {
            self.set_status_message(format!("无法使用默认程序打开: {err}"));
        }
    }

    /// Respawns a terminal session in place, clearing stale selection and scrollback.
    pub fn respawn_terminal(&mut self, term: &mut TerminalTabState) {
        let cwd = term.cwd.clone();
        match self.backend.spawn_terminal(cwd, 24, 80) {
            Ok(session) => {
                term.title = session.shell_name().to_owned();
                term.session = Some(session);
                term.error = None;
                term.scrollback_offset = 0;
                term.scroll_accum = 0.0;
                term.last_grid_size = (24, 80);
                term.selection = None;
                term.scrollbar_drag = false;
                term.cached_snapshot = None;
                term.cached_revision = 0;
                term.pending_focus = true;
            }
            Err(err) => {
                term.session = None;
                term.error = Some(err);
                term.selection = None;
                term.cached_snapshot = None;
                term.cached_revision = 0;
            }
        }
    }

    fn create_terminal_state(&self, id: u64, title: String, cwd: PathBuf) -> TerminalTabState {
        let cwd_display = cwd.display().to_string();
        let (session, error) = match self.backend.spawn_terminal(cwd.clone(), 24, 80) {
            Ok(s) => (Some(s), None),
            Err(err) => (None, Some(err)),
        };
        let resolved_title = session
            .as_ref()
            .map(|s| s.shell_name().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or(title);
        TerminalTabState {
            id,
            title: resolved_title,
            cwd,
            cwd_display,
            session,
            error,
            scrollback_offset: 0,
            scroll_px: 0.0,
            scroll_target_px: 0.0,
            scroll_last_frame: None,
            last_canvas_rect: None,
            scroll_accum: 0.0,
            last_grid_size: (24, 80),
            last_cell_metrics: (7.8, 20.0),
            selection: None,
            scrollbar_drag: false,
            cached_snapshot: None,
            cached_revision: 0,
            live_title: String::new(),
            live_title_rev: 0,
            snapshot_builds: 0,
            pending_focus: true,
        }
    }

    /// Activates a tab by ID and synchronizes sidebar file selection for File/Repeater tabs.
    pub fn activate_tab(&mut self, tab_id: u64) {
        self.active_tab_id = Some(tab_id);
        let kind = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.kind);
        match kind {
            Some(TabKind::History) => {
                if let Some(ws) = &self.workspace {
                    self.tree_selected = Some(ws.history_db_path());
                }
            }
            Some(TabKind::File(id)) => {
                if let Some(file) = self.files.get(&id) {
                    self.tree_selected = Some(file.path.clone());
                }
            }
            Some(TabKind::Plugin(id)) => {
                if let Some(pt) = self.plugin_tabs.get(&id) {
                    self.tree_selected = Some(pt.bundle_dir.clone());
                }
                self.ensure_active_plugin_page_fresh();
            }
            Some(TabKind::Repeater(id)) => {
                if let Some(path) = self.repeaters.get(&id).and_then(|r| r.path.clone()) {
                    self.tree_selected = Some(path);
                }
            }
            Some(TabKind::Plugins) => {
                self.plugins.list = self.backend.plugin_manager().list_plugins();
                self.refresh_selected_plugin_logs();
            }
            Some(TabKind::Terminal(id)) => {
                if let Some(term) = self.terminals.get_mut(&id) {
                    term.pending_focus = true;
                }
            }
            Some(TabKind::AiChat(id)) => {
                self.ai.focus_input_requested = true;
                let tab_gen = self.ai_chat_tab_gens.get(&id).copied();
                match self.ai_chat_tabs.get(&id).cloned() {
                    Some(Some(chat_path)) => {
                        self.tree_selected = Some(chat_path.clone());
                        if self.ai.active_chat_path.as_deref() != Some(chat_path.as_path()) {
                            self.select_ai_chat_file(chat_path);
                        } else if self.ai.sending || self.ai.compacting {
                            self.ai.scroll_to_bottom_requested = true;
                        }
                        self.ai_chat_tab_gens.insert(id, self.ai.session_gen);
                    }
                    Some(None) => {
                        if tab_gen == Some(self.ai.session_gen) {
                            // This unsaved tab already owns the currently active session — never
                            // reset or cancel it when returning from another tab!
                            if self.ai.sending || self.ai.compacting {
                                self.ai.scroll_to_bottom_requested = true;
                            }
                        } else if let Some(sgen) = tab_gen
                            && let Some(bg_idx) = self.find_parked_ai_session_by_gen(sgen)
                        {
                            self.restore_parked_ai_session(bg_idx);
                            if let Some(p) = self.ai.active_chat_path.clone() {
                                self.ai_chat_tabs.insert(id, Some(p));
                            }
                        } else if self.ai.active_chat_path.is_some()
                            || self.ai.sending
                            || !self.ai.messages.is_empty()
                        {
                            self.new_ai_session();
                            self.ai_chat_tab_gens.insert(id, self.ai.session_gen);
                        } else {
                            self.ai_chat_tab_gens.insert(id, self.ai.session_gen);
                        }
                    }
                    None => {}
                }
            }
            _ => {}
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
                if self.files.get(&id).is_some_and(|f| f.is_scratch) {
                    let suggested = self
                        .tabs
                        .iter()
                        .find(|t| t.id == active_id)
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| "AI-reply.md".to_owned());
                    self.pending_save_scratch_dialog = Some((id, suggested));
                    return;
                }
                let config_toml_path = self
                    .files
                    .get(&id)
                    .filter(|f| f.is_config_toml || self.is_config_toml_path(&f.path))
                    .map(|f| f.path.clone());
                if let Some(cfg_path) = config_toml_path {
                    let label = file_label(&cfg_path);
                    match self.save_config_doc_path(&cfg_path) {
                        Ok(()) => {
                            self.set_tab_dirty(active_id, false);
                            self.status_message = Some(format!("已保存并热重载配置 {label}"));
                        }
                        Err(err) => {
                            if let Some(file) = self.files.get_mut(&id) {
                                file.error = Some(err.clone());
                            }
                            self.status_message = Some(err);
                        }
                    }
                    return;
                }
                let mut saved_label = None;
                let mut saved_path: Option<PathBuf> = None;
                let mut blocked_msg = None;
                if let Some(file) = self.files.get_mut(&id) {
                    if file.rich_preview.is_some() {
                        blocked_msg =
                            Some("当前文件为只读预览，不支持直接保存覆盖".to_owned());
                    } else if file.load_failed {
                        let msg = "当前文件读取失败，已阻止保存以避免覆盖原文件".to_owned();
                        file.error = Some(msg.clone());
                        blocked_msg = Some(msg);
                    } else {
                        // Commit any active Markdown Preview inline block edit before saving to disk.
                        if let Some((start_line, end_line)) = file.md_editing_block.take() {
                            let updated = replace_source_lines_for_save(
                                &file.content,
                                start_line,
                                end_line,
                                &file.md_editing_draft,
                            );
                            file.md_editing_draft.clear();
                            if updated != file.content {
                                file.undo_stack.push(EditorSnapshot {
                                    content: file.content.clone(),
                                    cursor: file.cursor,
                                    anchor: file.anchor,
                                });
                                file.redo_stack.clear();
                                file.content = updated;
                                file.bump_content_rev();
                                file.clamp_offsets();
                            }
                        }
                        match fs::write(&file.path, &file.content) {
                            Ok(()) => {
                                file.saved_content = file.content.clone();
                                file.dirty = false;
                                file.error = None;
                                saved_label = Some(file_label(&file.path));
                                saved_path = Some(file.path.clone());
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
                    let in_plugins = saved_path.as_deref().is_some_and(|p| {
                        self.is_plugin_js_path(p)
                            || self
                                .workspace
                                .as_ref()
                                .is_some_and(|ws| p.starts_with(ws.plugins_dir()))
                            || p.starts_with(self.backend.plugin_manager().global_dir())
                    });
                    let is_mcp_json = saved_path.as_deref().is_some_and(|p| {
                        p == self.global_dir.agents_mcp_path()
                            || self
                                .workspace
                                .as_ref()
                                .is_some_and(|ws| p == ws.floatsuite_dir().join("mcp.json"))
                    });
                    let in_skills = saved_path.as_deref().is_some_and(|p| {
                        p.starts_with(self.global_dir.agents_skills_dir())
                            || self.workspace.as_ref().is_some_and(|ws| {
                                p.starts_with(ws.floatsuite_dir().join("skills"))
                                    || p.starts_with(ws.root.join(".agents").join("skills"))
                            })
                    });
                    if in_plugins {
                        self.reload_plugins();
                        self.status_message = Some(format!("已保存并热重载插件 {label}"));
                    } else if is_mcp_json {
                        self.refresh_mcp_servers();
                        self.status_message = Some(format!("已保存并重载 MCP 配置 {label}"));
                    } else if in_skills {
                        self.refresh_loaded_skills();
                        self.status_message = Some(format!("已保存并刷新技能 {label}"));
                    } else {
                        self.status_message = Some(format!("已保存 {label}"));
                    }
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
                        rep.error_is_send = false;
                        blocked_msg = Some(msg);
                    } else if let Err(err_msg) = rep.validated_target() {
                        rep.error = Some(err_msg.clone());
                        rep.error_is_send = false;
                        blocked_msg = Some(format!("保存失败：{err_msg}"));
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
                                    rep.error_is_send = false;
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
                                    rep.error_is_send = false;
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
                        if !tab.custom_title {
                            tab.title = label.clone();
                        }
                        tab.dirty = false;
                    }
                    self.refresh_file_tree();
                    self.status_message = Some(format!("已保存 {label}"));
                }
            }
            TabKind::History
            | TabKind::Proxy
            | TabKind::BrowserConsole
            | TabKind::Plugins
            | TabKind::Plugin(_)
            | TabKind::Settings
            | TabKind::ReleaseNotes
            | TabKind::Database(_)
            | TabKind::SiteNode(_)
            | TabKind::Terminal(_)
            | TabKind::AiChat(_) => {}
        }
    }

    /// Returns a human-readable warning reason if closing `tab_id` would terminate a live running
    /// terminal shell, active Fuzz run, or in-flight request.
    pub fn running_tab_close_reason(&self, tab_id: u64) -> Option<String> {
        let tab = self.tabs.iter().find(|t| t.id == tab_id)?;
        match tab.kind {
            TabKind::Terminal(term_id) => {
                let term = self.terminals.get(&term_id)?;
                let exited = term.cached_snapshot.as_ref().is_some_and(|s| s.exited);
                if term.session.is_some() && !exited {
                    Some(format!("终端「{}」仍在运行", term.display_label()))
                } else {
                    None
                }
            }
            TabKind::Repeater(rep_id) => {
                let rep = self.repeaters.get(&rep_id)?;
                if matches!(rep.fuzz.status, FuzzRunStatus::Running | FuzzRunStatus::Paused) {
                    Some(format!("Fuzz 任务「{}」正在运行", tab.title))
                } else if rep.sending {
                    Some(format!("请求「{}」正在发送中", tab.title))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Requests closing one unpinned tab; opens a confirmation dialog when the tab is a live
    /// terminal or has an active running task, otherwise closes immediately.
    pub fn request_close_tab(&mut self, tab_id: u64) {
        if self.tabs.iter().any(|t| t.id == tab_id && t.pinned) {
            self.status_message = Some("标签页已固定，请先取消固定后再关闭".to_owned());
            return;
        }
        if let Some(reason) = self.running_tab_close_reason(tab_id) {
            self.pending_tab_close = Some(PendingTabCloseConfirm::MainTabs {
                tab_ids: vec![tab_id],
                reasons: vec![reason],
            });
            return;
        }
        self.force_close_tab(tab_id);
    }

    /// Requests closing all unpinned tabs except `keep_id`, prompting if any are running.
    pub fn request_close_other_tabs(&mut self, keep_id: u64) {
        let to_close: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.id != keep_id && !t.pinned)
            .map(|t| t.id)
            .collect();
        self.request_close_tabs_batch(to_close);
    }

    /// Requests closing all unpinned tabs, prompting if any are running.
    pub fn request_close_unpinned_tabs(&mut self) {
        let to_close: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| !t.pinned)
            .map(|t| t.id)
            .collect();
        self.request_close_tabs_batch(to_close);
    }

    fn request_close_tabs_batch(&mut self, tab_ids: Vec<u64>) {
        if tab_ids.is_empty() {
            return;
        }
        let reasons: Vec<String> = tab_ids
            .iter()
            .filter_map(|&id| self.running_tab_close_reason(id))
            .collect();
        if !reasons.is_empty() {
            self.pending_tab_close = Some(PendingTabCloseConfirm::MainTabs { tab_ids, reasons });
            return;
        }
        for id in tab_ids {
            self.force_close_tab(id);
        }
    }

    /// Requests closing a bottom terminal drawer tab, prompting when its shell process is still live.
    pub fn request_close_bottom_terminal(&mut self, idx: usize) {
        let Some(term) = self.bottom_terminals.get(idx) else {
            return;
        };
        let exited = term.cached_snapshot.as_ref().is_some_and(|s| s.exited);
        if term.session.is_some() && !exited {
            self.pending_tab_close = Some(PendingTabCloseConfirm::BottomTerminal {
                idx,
                reason: format!("底部终端「{}」仍在运行", term.display_label()),
            });
            return;
        }
        self.close_bottom_terminal(idx);
    }

    /// Executes a confirmed [`PendingTabCloseConfirm`] action.
    pub fn confirm_pending_tab_close(&mut self) {
        let Some(pending) = self.pending_tab_close.take() else {
            return;
        };
        match pending {
            PendingTabCloseConfirm::MainTabs { tab_ids, .. } => {
                for id in tab_ids {
                    self.force_close_tab(id);
                }
            }
            PendingTabCloseConfirm::BottomTerminal { idx, .. } => {
                self.close_bottom_terminal(idx);
            }
        }
    }

    /// Closes an unpinned tab by ID and updates `active_tab_id` cleanly.
    pub fn close_tab(&mut self, tab_id: u64) {
        if self.tabs.iter().any(|t| t.id == tab_id && t.pinned) {
            self.status_message = Some("标签页已固定，请先取消固定后再关闭".to_owned());
            return;
        }
        self.force_close_tab(tab_id);
    }

    fn force_close_tab(&mut self, tab_id: u64) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let removed = self.tabs.remove(pos);
        if self.rename_tab_id == Some(tab_id) {
            self.rename_tab_id = None;
            self.rename_tab_input.clear();
        }
        let mut closed_config_path: Option<PathBuf> = None;
        match removed.kind {
            TabKind::File(id) => {
                if let Some(removed_file) = self.files.remove(&id)
                    && (removed_file.is_config_toml || self.is_config_toml_path(&removed_file.path))
                {
                    closed_config_path = Some(removed_file.path);
                }
            }
            TabKind::Plugin(id) => {
                self.plugin_tabs.remove(&id);
            }
            TabKind::Repeater(id) => {
                self.auto_save_repeater_tab(tab_id, id, true);
                self.backend.cancel_repeater(id);
                self.backend.set_fuzz_control(id, FuzzControl::Stopped);
                self.persist_fuzz_results_for_tab(id, false);
                self.repeaters.remove(&id);
            }
            TabKind::Database(id) => {
                self.databases.remove(&id);
            }
            TabKind::SiteNode(id) => {
                self.site_tabs.remove(&id);
            }
            TabKind::Terminal(id) => {
                self.terminals.remove(&id);
            }
            TabKind::AiChat(id) => {
                self.ai_chat_tabs.remove(&id);
                self.ai_chat_tab_gens.remove(&id);
            }
            TabKind::History
            | TabKind::Proxy
            | TabKind::BrowserConsole
            | TabKind::Plugins
            | TabKind::Settings
            | TabKind::ReleaseNotes => {}
        }
        if let Some(cfg_path) = closed_config_path {
            // Reload the closed config doc immediately into `self.config_docs` so Settings
            // never needs synchronous `fs::read_to_string` inside `App::ui`.
            self.config_docs.remove(&cfg_path);
            let mut doc = match fs::read_to_string(&cfg_path) {
                Ok(raw) => FileTabState::new(cfg_path.clone(), raw, None, false),
                Err(err) => FileTabState::new(
                    cfg_path.clone(),
                    String::new(),
                    Some(format!("无法读取配置文件: {err}")),
                    true,
                ),
            };
            doc.is_config_toml = true;
            self.config_docs.insert(cfg_path, doc);
            self.refresh_config_meta();
        }
        if self.active_tab_id == Some(tab_id) {
            let next_active = self
                .tabs
                .get(pos)
                .or_else(|| pos.checked_sub(1).and_then(|i| self.tabs.get(i)))
                .map(|t| t.id);
            if let Some(next_id) = next_active {
                self.activate_tab(next_id);
            } else {
                self.active_tab_id = None;
            }
        }
    }

    /// Closes all unpinned tabs except `keep_id`.
    pub fn close_other_tabs(&mut self, keep_id: u64) {
        let to_close: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.id != keep_id && !t.pinned)
            .map(|t| t.id)
            .collect();
        for id in to_close {
            self.force_close_tab(id);
        }
    }

    /// Closes all unpinned tabs.
    pub fn close_unpinned_tabs(&mut self) {
        let to_close: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| !t.pinned)
            .map(|t| t.id)
            .collect();
        for id in to_close {
            self.force_close_tab(id);
        }
    }

    /// Toggles pinned state on a tab, keeping all pinned tabs grouped on the left of the tab bar.
    pub fn toggle_pin_tab(&mut self, tab_id: u64) {
        let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let mut tab = self.tabs.remove(pos);
        tab.pinned = !tab.pinned;
        let pinned_prefix = self.tabs.iter().take_while(|t| t.pinned).count();
        self.tabs.insert(pinned_prefix, tab);
    }

    /// Renames any open tab's display title without touching underlying files on disk.
    pub fn rename_tab(&mut self, tab_id: u64, new_title: &str) -> bool {
        let trimmed = new_title.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.title = trimmed.to_owned();
            tab.custom_title = true;
            return true;
        }
        false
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
            plugin_hook: None,
            rules: self.proxy.rules.clone(),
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

    /// Selects a specific queued intercepted request by ID and syncs the editor buffer.
    pub fn select_intercept(&mut self, id: u64) {
        if self.proxy.queue.iter().any(|r| r.id == id) {
            self.proxy.selected_id = Some(id);
            self.sync_proxy_editor();
        }
    }

    /// Synchronizes the Proxy intercept editor buffers with the selected item in `proxy.queue`.
    pub fn sync_proxy_editor(&mut self) {
        let Some(selected) = self.proxy.selected_request().cloned() else {
            self.proxy.clear_editor();
            return;
        };
        self.proxy.selected_id = Some(selected.id);
        if self.proxy.editor_req_id == Some(selected.id) {
            return;
        }
        let req_id = selected.id;
        let target_display = format!(
            "{}://{}:{}",
            selected.target.scheme, selected.target.host, selected.target.port
        );
        let target_scheme = selected.target.scheme.clone();
        let target_host = selected.target.host.clone();
        let target_port = selected.target.port.to_string();
        let head_text = selected.head_text;
        let body = selected.body;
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
        let assoc_req_raw = selected.associated_request.unwrap_or_default();
        self.proxy.editor_req_id = Some(req_id);
        self.proxy.editor_target_display = target_display;
        self.proxy.editor_target_scheme = target_scheme;
        self.proxy.editor_target_host = target_host;
        self.proxy.editor_target_port = target_port;
        self.proxy.editor_target_dirty = false;
        self.proxy.editor_head = head_text;
        self.proxy.editor_body = body;
        self.proxy.editor_unified = unified;
        self.proxy.editor_body_preview = preview;
        self.proxy.editor_body_notice = notice;
        self.proxy.editor_dirty = false;
        self.proxy.editor_canvas = FileTabState::new(PathBuf::from("proxy-msg.http"), String::new(), None, false);
        self.proxy.pretty_canvas = FileTabState::new(PathBuf::from("proxy-pretty.http"), String::new(), None, false);
        self.proxy.pretty_text.clear();
        self.proxy.pretty_notice = None;
        self.proxy.pretty_dirty = true;
        self.proxy.hex_text.clear();
        self.proxy.hex_dirty = true;
        self.proxy.assoc_req_raw = assoc_req_raw;
        self.proxy.assoc_req_canvas = FileTabState::new(PathBuf::from("proxy-assoc-req.http"), String::new(), None, false);
        self.proxy.sync_assoc_req_display();
        self.proxy.resp_rendered = None;
        self.proxy.resp_rendered_dirty = true;
        if selected.direction == floatsuite_proxy::InterceptDirection::Response
            && self.proxy.response_view == PayloadViewMode::Render
        {
            self.proxy.sync_resp_rendered();
        }
    }

    fn effective_intercept_target_for(&self, id: u64) -> Option<TargetEndpoint> {
        let req = self.proxy.queue.iter().find(|r| r.id == id)?;
        if self.proxy.editor_req_id == Some(id) && self.proxy.editor_target_dirty {
            let scheme = if self.proxy.editor_target_scheme.eq_ignore_ascii_case("https") {
                "https".to_owned()
            } else {
                "http".to_owned()
            };
            let host = self.proxy.editor_target_host.trim();
            let port = self.proxy.editor_target_port.trim().parse::<u16>().ok();
            if !host.is_empty()
                && let Some(p) = port
                && p > 0
            {
                return Some(TargetEndpoint {
                    scheme,
                    host: host.to_owned(),
                    port: p,
                });
            }
        }
        Some(req.target.clone())
    }

    fn intercept_head_and_body_for(&self, id: u64) -> Option<(TargetEndpoint, String, RequestBody)> {
        let req = self.proxy.queue.iter().find(|r| r.id == id)?;
        let target = self
            .effective_intercept_target_for(id)
            .unwrap_or_else(|| req.target.clone());
        if self.proxy.editor_req_id == Some(id) && self.proxy.editor_dirty {
            if self.proxy.is_inline_editable() {
                let (head, body_text) = split_head_and_body_str(&self.proxy.editor_unified);
                return Some((target, head, RequestBody::Utf8(body_text)));
            }
            return Some((
                target,
                self.proxy.editor_head.clone(),
                self.proxy.editor_body.clone(),
            ));
        }
        Some((target, req.head_text.clone(), req.body.clone()))
    }

    /// Persists `self.proxy.rules` to `~/.floatsuite/config/proxy.toml` and pushes them live to
    /// the running proxy without restarting the listener.
    pub fn sync_and_persist_proxy_rules(&mut self) {
        self.global_dir.config.proxy_rules = self.proxy.rules.clone();
        let proxy_cfg_path = self.global_dir.proxy_config_path();
        if let Err(err) = self.guard_programmatic_config_save(&proxy_cfg_path) {
            self.status_message = Some(err);
        } else if let Err(err) = self.global_dir.save_proxy_config() {
            self.status_message = Some(format!("保存代理规则失败: {err}"));
        } else {
            self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
            self.sync_open_config_file_tab(&proxy_cfg_path);
        }
        self.backend.update_proxy_rules(self.proxy.rules.clone());
    }

    /// Forwards a specific queued intercepted request/response, optionally requesting Burp-style
    /// `Do intercept -> Response to this request` (`intercept_response = true`).
    pub fn forward_intercept_with_options(&mut self, id: u64, intercept_response: bool) {
        let is_selected_editor = self.proxy.editor_req_id == Some(id);
        let edited = is_selected_editor && (self.proxy.editor_dirty || self.proxy.editor_target_dirty);
        let target_override = if is_selected_editor && self.proxy.editor_target_dirty {
            self.effective_intercept_target_for(id)
        } else {
            None
        };
        let decision = if edited {
            if let Some((_, head_text, body)) = self.intercept_head_and_body_for(id) {
                InterceptDecision::ForwardModified {
                    head_text,
                    body,
                    auto_content_length: self.proxy.auto_content_length,
                    target_override,
                    intercept_response,
                }
            } else if intercept_response {
                InterceptDecision::ForwardOriginalAndInterceptResponse
            } else {
                InterceptDecision::ForwardOriginal
            }
        } else if intercept_response {
            InterceptDecision::ForwardOriginalAndInterceptResponse
        } else {
            InterceptDecision::ForwardOriginal
        };
        if self.backend.intercept_decide(id, decision) {
            self.proxy.queue.retain(|r| r.id != id);
            if self.proxy.selected_id == Some(id) || self.proxy.editor_req_id == Some(id) {
                self.proxy.clear_editor();
            }
            self.sync_proxy_editor();
            self.status_message = Some(if intercept_response {
                "已放行请求，等待拦截该请求的响应".to_owned()
            } else {
                "已放行拦截报文".to_owned()
            });
        } else {
            self.status_message = Some("放行失败：未找到待处理报文".to_owned());
        }
    }

    /// Forwards a specific queued intercepted request/response (preserving binary bodies intact).
    pub fn forward_intercept(&mut self, id: u64) {
        self.forward_intercept_with_options(id, false);
    }

    /// Burp `Do intercept -> Response to this request`: forwards request `id` and pauses its
    /// response in the Intercept queue for inspection/editing.
    pub fn forward_intercept_and_catch_response(&mut self, id: u64) {
        self.forward_intercept_with_options(id, true);
    }

    /// Burp `Don't intercept -> To this host`: adds the queued item's host to `exclude_hosts`,
    /// persists + applies rules live, and forwards the item.
    pub fn dont_intercept_host(&mut self, id: u64) {
        let Some(host) = self
            .proxy
            .queue
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.target.host.clone())
        else {
            return;
        };
        if !self
            .proxy
            .rules
            .intercept
            .exclude_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&host))
        {
            self.proxy.rules.intercept.exclude_hosts.push(host.clone());
        }
        self.sync_and_persist_proxy_rules();
        self.forward_intercept(id);
        self.status_message = Some(format!("已将 {host} 加入不拦截列表并放行"));
    }

    /// Burp `Don't intercept -> To this file extension`: adds the request path extension to
    /// `exclude_extensions`, persists + applies rules live, and forwards the item.
    pub fn dont_intercept_extension(&mut self, id: u64) {
        let ext = self.proxy.queue.iter().find(|r| r.id == id).and_then(|r| {
            let first = r.head_text.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/");
            extract_path_extension(path)
        });
        let Some(ext) = ext else {
            self.status_message = Some("当前请求路径没有可忽略的文件后缀".to_owned());
            return;
        };
        if !self
            .proxy
            .rules
            .intercept
            .exclude_extensions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(&ext))
        {
            self.proxy
                .rules
                .intercept
                .exclude_extensions
                .push(ext.clone());
        }
        self.sync_and_persist_proxy_rules();
        self.forward_intercept(id);
        self.status_message = Some(format!("已将 .{ext} 加入不拦截后缀列表并放行"));
    }

    /// Burp `Change request method`: toggles `GET` ↔ `POST` on queued request `id` right inside
    /// the intercept editor.
    pub fn toggle_intercept_request_method(&mut self, id: u64) {
        self.select_intercept(id);
        let Some((_, head_text, body)) = self.intercept_head_and_body_for(id) else {
            return;
        };
        if !is_inline_editable_body(&body) {
            self.status_message = Some(
                "不可变二进制或超过 512 KiB 的请求体不支持 GET ↔ POST 切换".to_owned(),
            );
            return;
        }
        let (new_head, new_body) = toggle_request_method(&head_text, &body);
        let normalized_head = new_head.replace("\r\n", "\n");
        let inline_editable = is_inline_editable_body(&new_body);
        let unified = match &new_body {
            RequestBody::Utf8(s) if inline_editable && s.is_empty() => normalized_head.clone(),
            RequestBody::Utf8(s) if inline_editable => format!("{normalized_head}\n\n{s}"),
            _ => normalized_head.clone(),
        };
        self.proxy.editor_head = normalized_head;
        self.proxy.editor_body = new_body;
        self.proxy.editor_unified = unified;
        self.proxy.editor_dirty = true;
        self.proxy.pretty_dirty = true;
        self.proxy.hex_dirty = true;
        self.proxy.resp_rendered_dirty = true;
        self.status_message = Some("已切换请求方法 (GET ↔ POST)".to_owned());
    }

    /// Builds the full URL string for a queued intercepted request (Burp `Copy URL`).
    pub fn build_intercept_url(&self, id: u64) -> Option<String> {
        let (target, head_text, _) = self.intercept_head_and_body_for(id)?;
        let req_line = head_text.lines().next().unwrap_or("GET / HTTP/1.1");
        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
        let default_port = if target.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        Some(if target.port == default_port {
            format!("{}://{}{}", target.scheme, target.host, path)
        } else {
            format!("{}://{}:{}{}", target.scheme, target.host, target.port, path)
        })
    }

    /// Attaches the intercepted request/response to the AI assistant sidebar and opens it.
    pub fn send_intercept_to_ai(&mut self, id: u64) {
        self.trigger_proxy_ai_action(
            id,
            crate::views::file_editor::AiContextAction::Attach {
                selection: None,
                line_range: None,
            },
        );
    }

    fn dispatch_http_ai_action(
        &mut self,
        base_label: String,
        req_text: Option<&str>,
        resp_text: Option<&str>,
        action: crate::views::file_editor::AiContextAction,
    ) {
        use crate::views::file_editor::AiContextAction;

        const MAX_AI_HTTP_PART_BYTES: usize = 16 * 1024;
        fn cap_text(s: &str, max_bytes: usize) -> String {
            if s.len() <= max_bytes {
                s.to_owned()
            } else {
                let mut cut = max_bytes;
                while cut > 0 && !s.is_char_boundary(cut) {
                    cut -= 1;
                }
                format!("{}\n... (已截断，共 {} 字节)", &s[..cut], s.len())
            }
        }

        let (selection, auto_send, prompt) = match action {
            AiContextAction::Attach { selection, .. } => (selection, false, String::new()),
            AiContextAction::AnalyzeSecurity { selection, .. } => {
                let p = if selection.is_some() {
                    "请分析我在 HTTP 报文中选中的这段内容：判断其编码/加密/数据结构，并评估潜在安全风险、注入点或绕过思路。".to_owned()
                } else {
                    "请对这条 HTTP 报文做安全与漏洞分析：重点检查认证/鉴权、参数注入、越权、敏感信息泄露、框架特征与可验证的测试思路。".to_owned()
                };
                (selection, true, p)
            }
            AiContextAction::Explain { selection, .. } => {
                let p = if selection.is_some() {
                    "请解释我在 HTTP 报文中选中的这段内容的含义、编码格式与作用。".to_owned()
                } else {
                    "请简明解释这条 HTTP 请求与响应的业务语义、关键请求头/参数及返回结果。".to_owned()
                };
                (selection, true, p)
            }
            AiContextAction::GeneratePoc { selection } => (
                selection,
                true,
                "请基于这条 HTTP 报文生成可直接复现的 Python (requests) 脚本与 cURL 命令，保留关键请求头与参数。".to_owned(),
            ),
        };

        let mut sections = Vec::new();
        if let Some(sel) = selection.as_deref().filter(|s| !s.trim().is_empty()) {
            sections.push(format!(
                "Selected Snippet:\n```text\n{}\n```",
                cap_text(sel, 8 * 1024)
            ));
        }
        if let Some(req) = req_text.filter(|s| !s.trim().is_empty()) {
            sections.push(format!(
                "HTTP Request:\n```http\n{}\n```",
                cap_text(req, MAX_AI_HTTP_PART_BYTES)
            ));
        }
        if let Some(resp) = resp_text.filter(|s| !s.trim().is_empty()) {
            sections.push(format!(
                "HTTP Response:\n```http\n{}\n```",
                cap_text(resp, MAX_AI_HTTP_PART_BYTES)
            ));
        }
        let payload = sections.join("\n\n");
        let label = if selection.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            format!("选区 · {base_label}")
        } else {
            base_label
        };

        let on_ai_main_tab = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
        if !on_ai_main_tab {
            self.ai_panel_visible = true;
        }
        self.ai.focus_input_requested = true;
        let attached = (!payload.is_empty()).then_some(AiAttachedContext { label, payload });
        if auto_send && !self.ai.sending {
            self.send_ai_prompt(prompt, attached);
        } else {
            if let Some(att) = attached {
                self.ai.attached_context = Some(att);
            }
            if !prompt.is_empty() {
                self.ai.input = prompt;
            }
            self.status_message = Some("已附加到 AI 助手，可直接提问".to_owned());
        }
    }

    fn dispatch_history_ai_action_with_detail(
        &mut self,
        detail: &HistoryDetail,
        action: crate::views::file_editor::AiContextAction,
    ) {
        let req_ct = extract_header_value_from_raw(&detail.request_raw, "content-type");
        let req_ce = extract_header_value_from_raw(&detail.request_raw, "content-encoding");
        let (req_text, _) = format_http_message_preview(
            &detail.request_raw,
            req_ct.as_deref(),
            req_ce.as_deref(),
            PayloadViewMode::Pretty,
        );
        let resp_text = (!detail.response_raw.is_empty()).then(|| {
            let resp_ct = if detail.summary.mime_type.is_empty() {
                extract_header_value_from_raw(&detail.response_raw, "content-type")
            } else {
                Some(detail.summary.mime_type.clone())
            };
            let resp_ce = detail.response_content_encoding.clone().or_else(|| {
                extract_header_value_from_raw(&detail.response_raw, "content-encoding")
            });
            format_http_message_preview(
                &detail.response_raw,
                resp_ct.as_deref(),
                resp_ce.as_deref(),
                PayloadViewMode::Pretty,
            )
            .0
        });
        let label = format!(
            "History #{} {} {}{}",
            detail.summary.id, detail.summary.method, detail.summary.host, detail.summary.path
        );
        self.dispatch_http_ai_action(label, Some(&req_text), resp_text.as_deref(), action);
    }

    /// Triggers an AI consultation / analysis action on a History row or its Request/Response panes.
    pub fn trigger_history_ai_action(
        &mut self,
        history_id: i64,
        action: crate::views::file_editor::AiContextAction,
    ) {
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == history_id)
            .cloned()
        {
            self.dispatch_history_ai_action_with_detail(&detail, action);
            return;
        }
        self.history.pending_ai_history_action = Some((history_id, action));
        self.backend.load_history_detail(history_id);
    }

    /// Triggers an AI consultation / analysis action on a Proxy intercept item or its panes.
    pub fn trigger_proxy_ai_action(
        &mut self,
        req_id: u64,
        action: crate::views::file_editor::AiContextAction,
    ) {
        let Some((is_resp, host, assoc_req)) = self
            .proxy
            .queue
            .iter()
            .find(|r| r.id == req_id)
            .map(|r| {
                (
                    r.direction == InterceptDirection::Response,
                    r.target.host.clone(),
                    r.associated_request.clone(),
                )
            })
        else {
            return;
        };
        let Some((_, head_text, body)) = self.intercept_head_and_body_for(req_id) else {
            return;
        };
        let body_str = match &body {
            RequestBody::Utf8(s) => s.clone(),
            RequestBody::RawBytes(b) => format!("<{} bytes binary>", b.len()),
        };
        let full_msg = if body_str.is_empty() {
            head_text
        } else {
            format!("{head_text}\n\n{body_str}")
        };
        let (label, req_text, resp_text) = if is_resp {
            (
                format!("Proxy Response #{req_id} ({host})"),
                assoc_req,
                Some(full_msg),
            )
        } else {
            (
                format!("Proxy Request #{req_id} ({host})"),
                Some(full_msg),
                None,
            )
        };
        self.dispatch_http_ai_action(label, req_text.as_deref(), resp_text.as_deref(), action);
    }

    /// Triggers an AI consultation / analysis action on an open Repeater tab (Request + active Response).
    pub fn trigger_repeater_ai_action(
        &mut self,
        rep_id: u64,
        action: crate::views::file_editor::AiContextAction,
    ) {
        let Some((label, req_text, resp_text)) = self.repeaters.get(&rep_id).map(|rep| {
            let doc = rep.to_doc();
            let req_text = serialize_http_file(&doc);
            let resp_text = if !rep.resp_view_text.trim().is_empty() {
                Some(rep.resp_view_text.clone())
            } else {
                rep.history_index
                    .and_then(|idx| rep.history.get(idx))
                    .and_then(|item| item.raw_response.as_ref())
                    .map(|r| format_raw_response_preview(r, PayloadViewMode::Pretty).0)
            };
            let (method, target_path) = parse_request_start_line(&doc.head_text);
            let label = format!("Request {method} {}{}", doc.target.host, target_path);
            (label, req_text, resp_text)
        }) else {
            return;
        };
        self.dispatch_http_ai_action(label, Some(&req_text), resp_text.as_deref(), action);
    }

    /// Triggers an AI consultation / analysis action on a Site node's active Request/Response sample.
    pub fn trigger_site_sample_ai_action(
        &mut self,
        tab_id: u64,
        action: crate::views::file_editor::AiContextAction,
    ) {
        let Some((label, req_text, resp_text)) = self.site_tabs.get(&tab_id).and_then(|st| {
            let snap = st.snapshot.as_ref()?;
            let sample = snap
                .own_methods
                .iter()
                .find(|m| m.method == st.selected_method)
                .or_else(|| snap.own_methods.first())?;
            let resp_text = if !st.resp_view_text.trim().is_empty() {
                Some(st.resp_view_text.clone())
            } else if !sample.response_raw.is_empty() {
                Some(String::from_utf8_lossy(&sample.response_raw).into_owned())
            } else {
                None
            };
            let host_path = snap
                .meta
                .as_ref()
                .map(|m| format!("{}:{}{}", m.host, m.port, m.path))
                .unwrap_or_else(|| file_label(&st.path));
            let label = format!("Site {} {host_path}", sample.method);
            Some((label, sample.request_text.clone(), resp_text))
        }) else {
            return;
        };
        self.dispatch_http_ai_action(label, Some(&req_text), resp_text.as_deref(), action);
    }

    /// Triggers an AI consultation / analysis action on a Site descendant endpoint row.
    pub fn trigger_site_endpoint_ai_action(
        &mut self,
        ep: floatsuite_core::site::SiteEndpointSummary,
        action: crate::views::file_editor::AiContextAction,
    ) {
        if let Some(fid) = ep.flow_id {
            self.trigger_history_ai_action(fid, action);
            return;
        }
        let method = if ep.primary_method.is_empty() {
            "GET"
        } else {
            ep.primary_method.as_str()
        };
        let req_text = format!(
            "{method} {} HTTP/1.1\nHost: {}:{}",
            if ep.url_path.is_empty() { "/" } else { &ep.url_path },
            ep.host,
            ep.port
        );
        let label = format!("Site {method} {}:{}{}", ep.host, ep.port, ep.url_path);
        self.dispatch_http_ai_action(label, Some(&req_text), None, action);
    }

    /// Triggers an AI consultation / analysis action from the code editor (`TabKind::File`).
    pub fn trigger_editor_ai_action(
        &mut self,
        file_id: u64,
        action: crate::views::file_editor::AiContextAction,
    ) {
        use crate::views::file_editor::AiContextAction;

        let Some((path, is_scratch, content, is_http_req, is_http_resp)) =
            self.files.get(&file_id).map(|f| {
                let ext_http = f
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("http"));
                let ext_resp = f
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("resp"));
                let is_req = ext_http
                    || crate::views::file_editor::looks_like_http_request_text(&f.content);
                let is_resp = ext_resp
                    || crate::views::file_editor::looks_like_http_response_text(&f.content);
                (f.path.clone(), f.is_scratch, f.content.clone(), is_req, is_resp)
            })
        else {
            return;
        };

        if is_http_req || is_http_resp {
            let label = file_label(&path);
            let (req, resp) = if is_http_req {
                (Some(content.as_str()), None)
            } else {
                (None, Some(content.as_str()))
            };
            self.dispatch_http_ai_action(label, req, resp, action);
            return;
        }

        let display_path = if is_scratch {
            file_label(&path)
        } else if let Some(ws) = self.workspace.as_ref()
            && let Ok(rel) = path.strip_prefix(&ws.root)
        {
            rel.to_string_lossy().replace('\\', "/")
        } else if let Ok(rel) = path.strip_prefix(&self.global_dir.root) {
            format!("~/.floatsuite/{}", rel.to_string_lossy().replace('\\', "/"))
        } else {
            file_label(&path)
        };

        let on_ai_main_tab = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
        if !on_ai_main_tab {
            self.ai_panel_visible = true;
        }
        self.ai.focus_input_requested = true;

        let (selection, line_range, auto_send, prompt) = match action {
            AiContextAction::Attach {
                selection,
                line_range,
            } => (selection, line_range, false, String::new()),
            AiContextAction::AnalyzeSecurity {
                selection,
                line_range,
            } => {
                let p = if selection.is_some() {
                    "请审查我选中的这段代码，指出潜在 bug、安全风险与优化建议。".to_owned()
                } else {
                    format!("请审查并分析 `{display_path}`，指出潜在 bug、安全问题与改进建议。")
                };
                (selection, line_range, true, p)
            }
            AiContextAction::Explain {
                selection,
                line_range,
            } => {
                let p = if selection.is_some() {
                    "请简明解释我选中的这段代码的逻辑与作用。".to_owned()
                } else {
                    format!("请简明解释 `{display_path}` 的主要结构与核心逻辑。")
                };
                (selection, line_range, true, p)
            }
            AiContextAction::GeneratePoc { selection } => (
                selection,
                None,
                true,
                "请基于附带内容生成可直接复现的脚本。".to_owned(),
            ),
        };

        if let Some(sel) = selection.filter(|s| !s.trim().is_empty()) {
            let range_suffix = match line_range {
                Some((s, e)) if s == e => format!(":L{s}"),
                Some((s, e)) => format!(":L{s}-L{e}"),
                None => String::new(),
            };
            let short_name = display_path
                .rsplit('/')
                .next()
                .unwrap_or(display_path.as_str());
            let label = format!("{short_name}{range_suffix}");
            let payload = format!("File: {display_path}{range_suffix}\n```\n{sel}\n```");
            let attached = Some(AiAttachedContext { label, payload });
            if auto_send && !self.ai.sending {
                self.send_ai_prompt(prompt, attached);
            } else {
                self.ai.attached_context = attached;
                self.status_message = Some("已将选中代码附加到 AI 助手".to_owned());
            }
        } else if !is_scratch && self.workspace.is_some() {
            if auto_send && !self.ai.sending {
                self.send_ai_prompt_with_attachments(prompt, None, vec![display_path], Vec::new());
            } else {
                if !self.ai.attached_mentions.iter().any(|p| p == &display_path)
                    && self.ai.attached_mentions.len() < 8
                {
                    self.ai.attached_mentions.push(display_path);
                }
                self.status_message = Some("已将当前文件附加到 AI 助手".to_owned());
            }
        } else {
            let cap = content.len().min(16 * 1024);
            let mut cut = cap;
            while cut > 0 && !content.is_char_boundary(cut) {
                cut -= 1;
            }
            let attached = Some(AiAttachedContext {
                label: display_path.clone(),
                payload: format!("File: {display_path}\n```\n{}\n```", &content[..cut]),
            });
            if auto_send && !self.ai.sending {
                self.send_ai_prompt(prompt, attached);
            } else {
                self.ai.attached_context = attached;
                self.status_message = Some("已将当前内容附加到 AI 助手".to_owned());
            }
        }
    }

    /// Adds a new upstream proxy rule from the Proxy Settings draft inputs and persists/applies live.
    pub fn add_upstream_proxy_rule_from_draft(&mut self) {
        let dest = self.proxy.new_upstream_dest.trim().to_owned();
        if dest.is_empty() {
            self.status_message = Some("目标 Host 通配符不能为空（例如 *）".to_owned());
            return;
        }
        let kind = self.proxy.new_upstream_kind;
        let (proxy_host, proxy_port) = if kind == UpstreamProxyKind::Direct {
            (String::new(), 0)
        } else {
            let h = self.proxy.new_upstream_host.trim().to_owned();
            let p = self.proxy.new_upstream_port.trim().parse::<u16>().unwrap_or(0);
            if h.is_empty() || p == 0 {
                self.status_message = Some("请填写有效的上游代理主机与端口".to_owned());
                return;
            }
            (h, p)
        };
        self.proxy.rules.upstream_proxies.push(UpstreamProxyRule {
            enabled: true,
            destination_host: dest,
            kind,
            proxy_host,
            proxy_port,
            username: self.proxy.new_upstream_user.trim().to_owned(),
            password: self.proxy.new_upstream_pass.clone(),
        });
        self.proxy.new_upstream_user.clear();
        self.proxy.new_upstream_pass.clear();
        self.sync_and_persist_proxy_rules();
        self.status_message = Some("已添加上游代理规则（即时生效）".to_owned());
    }

    /// Adds a new named downstream proxy target from draft inputs and persists/syncs live.
    pub fn add_downstream_proxy_from_draft(&mut self) {
        let name = self.proxy.new_downstream_name.trim().to_owned();
        if name.is_empty() {
            self.status_message = Some("下游代理名称不能为空（例如 xray / burp）".to_owned());
            return;
        }
        if self.proxy.rules.find_downstream(&name).is_some() {
            self.status_message = Some(format!("已存在同名下游代理「{name}」"));
            return;
        }
        let host = self.proxy.new_downstream_host.trim().to_owned();
        let port = self.proxy.new_downstream_port.trim().parse::<u16>().unwrap_or(0);
        if host.is_empty() || port == 0 {
            self.status_message = Some("请填写有效的下游代理主机与端口".to_owned());
            return;
        }
        self.proxy.rules.downstreams.push(DownstreamProxyRule {
            name: name.clone(),
            enabled: true,
            kind: self.proxy.new_downstream_kind,
            host,
            port,
            username: self.proxy.new_downstream_user.trim().to_owned(),
            password: self.proxy.new_downstream_pass.clone(),
            note: self.proxy.new_downstream_note.trim().to_owned(),
        });
        self.proxy.new_downstream_name.clear();
        self.proxy.new_downstream_user.clear();
        self.proxy.new_downstream_pass.clear();
        self.proxy.new_downstream_note.clear();
        self.sync_and_persist_proxy_rules();
        self.status_message = Some(format!("已添加下游代理「{name}」（按需流转，不自动镜像）"));
    }

    /// Sets or clears (`None`) the optional default downstream proxy target.
    pub fn set_default_downstream(&mut self, name: Option<String>) {
        let normalized = name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.proxy.rules.default_downstream = normalized.clone();
        self.sync_and_persist_proxy_rules();
        self.status_message = Some(match normalized {
            Some(n) => format!("已设默认下游代理为「{n}」（按需调用）"),
            None => "已取消默认下游代理（不默认流转）".to_owned(),
        });
    }

    /// Dispatches a single raw HTTP/HTTPS request to an enabled downstream proxy on demand.
    pub fn forward_request_to_downstream(
        &mut self,
        target: TargetEndpoint,
        raw_wire: Vec<u8>,
        method: String,
        downstream_name: Option<&str>,
    ) {
        let resolved = match downstream_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => self.proxy.rules.resolve_downstream(Some(name)).cloned(),
            None => self.proxy.rules.resolve_default_downstream().cloned(),
        };
        let Some(ds) = resolved else {
            self.status_message = Some(match downstream_name {
                Some(name) => format!("下游代理「{name}」未启用或不存在"),
                None => "未设置默认下游代理，请在 proxy.toml 中配置或选择指定下游".to_owned(),
            });
            return;
        };
        let target_summary = format!("{method} {}:{}", target.host, target.port);
        self.status_message = Some(format!(
            "正在发送到下游「{}」({target_summary})…",
            ds.name
        ));
        self.backend
            .forward_to_downstream(ds, target, raw_wire, method, target_summary);
    }

    /// Forwards a queued Proxy intercepted request (or associated request) to a downstream proxy.
    pub fn forward_proxy_item_to_downstream(
        &mut self,
        req_id: u64,
        downstream_name: Option<&str>,
    ) {
        let Some((target, head_text, body)) = self.intercept_request_for_repeater(req_id) else {
            return;
        };
        let method = extract_request_method(&head_text);
        let doc = HttpFileDoc {
            target: target.clone(),
            auto_content_length: true,
            head_text,
            body,
        };
        let raw_wire = doc.to_wire_bytes();
        self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
    }

    /// Forwards a History row's request to a downstream proxy, loading its detail on demand if needed.
    pub fn forward_history_item_to_downstream(
        &mut self,
        history_id: i64,
        downstream_name: Option<&str>,
    ) {
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == history_id)
            .cloned()
        {
            self.forward_history_detail_to_downstream(&detail, downstream_name);
            return;
        }
        self.history.pending_forward_downstream =
            Some((history_id, downstream_name.map(str::to_owned)));
        self.backend.load_history_detail(history_id);
        self.status_message = Some("正在加载报文以发送到下游…".to_owned());
    }

    fn forward_history_detail_to_downstream(
        &mut self,
        detail: &HistoryDetail,
        downstream_name: Option<&str>,
    ) {
        let target = TargetEndpoint {
            scheme: detail.summary.scheme.clone(),
            host: detail.summary.host.clone(),
            port: detail.summary.port,
        };
        let method = detail.summary.method.clone();
        let raw_wire = detail.request_raw.clone();
        self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
    }

    /// Forwards a Request (Repeater) tab's current request to a downstream proxy.
    pub fn forward_repeater_to_downstream(
        &mut self,
        rep_id: u64,
        downstream_name: Option<&str>,
    ) {
        let extracted = self.repeaters.get(&rep_id).and_then(|rep| {
            if rep.parse_failed {
                return None;
            }
            let target = rep.validated_target().ok()?;
            let mut doc = rep.to_doc();
            doc.target = target.clone();
            let method = extract_request_method(&doc.head_text);
            let raw_wire = doc.to_wire_bytes();
            Some((target, raw_wire, method))
        });
        if let Some((target, raw_wire, method)) = extracted {
            self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
        } else {
            self.status_message = Some("当前 Request 报文或目标无效，无法发送到下游".to_owned());
        }
    }

    /// Forwards the active Site endpoint sample (`{METHOD}.http`) to a downstream proxy.
    pub fn forward_site_sample_to_downstream(
        &mut self,
        tab_id: u64,
        downstream_name: Option<&str>,
    ) {
        let Some((request_text, fallback_target)) = self.site_tabs.get(&tab_id).and_then(|st| {
            let snap = st.snapshot.as_ref()?;
            let sample = snap
                .own_methods
                .iter()
                .find(|m| m.method == st.selected_method)
                .or_else(|| snap.own_methods.first())?;
            let target = snap.meta.as_ref().map(|m| TargetEndpoint {
                scheme: if m.scheme.is_empty() {
                    if m.port == 443 {
                        "https".to_owned()
                    } else {
                        "http".to_owned()
                    }
                } else {
                    m.scheme.clone()
                },
                host: m.host.clone(),
                port: if m.port > 0 { m.port } else { 443 },
            });
            Some((sample.request_text.clone(), target))
        }) else {
            return;
        };
        self.forward_raw_http_text_to_downstream(&request_text, fallback_target, downstream_name);
    }

    /// Forwards a Site descendant endpoint row to a downstream proxy.
    pub fn forward_site_endpoint_to_downstream(
        &mut self,
        ep: floatsuite_core::site::SiteEndpointSummary,
        downstream_name: Option<&str>,
    ) {
        if let Some(fid) = ep.flow_id {
            self.forward_history_item_to_downstream(fid, downstream_name);
            return;
        }
        let scheme = if ep.scheme.is_empty() {
            if ep.port == 443 {
                "https".to_owned()
            } else {
                "http".to_owned()
            }
        } else {
            ep.scheme
        };
        let port = if ep.port > 0 {
            ep.port
        } else if scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let target = TargetEndpoint {
            scheme,
            host: ep.host.clone(),
            port,
        };
        let method = if ep.primary_method.trim().is_empty() {
            "GET".to_owned()
        } else {
            ep.primary_method.trim().to_ascii_uppercase()
        };
        let path = if ep.url_path.is_empty() {
            "/".to_owned()
        } else {
            ep.url_path
        };
        let host_hdr = if (target.scheme.eq_ignore_ascii_case("https") && target.port == 443)
            || (target.scheme.eq_ignore_ascii_case("http") && target.port == 80)
        {
            target.host.clone()
        } else {
            format!("{}:{}", target.host, target.port)
        };
        let raw_wire = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: FloatSuite\r\n\r\n"
        )
        .into_bytes();
        self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
    }

    /// Parses raw `.http` or HTTP/1.x wire text and forwards it to a downstream proxy.
    fn forward_raw_http_text_to_downstream(
        &mut self,
        text: &str,
        fallback_target: Option<TargetEndpoint>,
        downstream_name: Option<&str>,
    ) {
        let mut doc = match parse_http_file(text) {
            Ok(d) => d,
            Err(_) => {
                let (head, body) = match split_head_and_body(text.as_bytes()) {
                    Some((h, b)) => (
                        String::from_utf8_lossy(h).replace("\r\n", "\n"),
                        RequestBody::Utf8(String::from_utf8_lossy(b).into_owned()),
                    ),
                    None => (text.replace("\r\n", "\n"), RequestBody::Utf8(String::new())),
                };
                HttpFileDoc {
                    target: fallback_target.clone().unwrap_or_else(|| TargetEndpoint {
                        scheme: "https".to_owned(),
                        host: String::new(),
                        port: 443,
                    }),
                    auto_content_length: true,
                    head_text: head,
                    body,
                }
            }
        };
        if doc.target.host.trim().is_empty()
            && let Some(fb) = fallback_target
        {
            doc.target = fb;
        }
        if doc.target.host.trim().is_empty() {
            self.status_message = Some("无法推断请求目标 Host，未能发送到下游".to_owned());
            return;
        }
        let target = doc.target.clone();
        let method = extract_request_method(&doc.head_text);
        let raw_wire = doc.to_wire_bytes();
        self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
    }

    /// Forwards a Fuzzer result row's sent request to a downstream proxy.
    pub fn forward_fuzz_result_to_downstream(
        &mut self,
        rep_id: u64,
        result_vec_idx: usize,
        downstream_name: Option<&str>,
    ) {
        let extracted = self.repeaters.get(&rep_id).and_then(|rep| {
            let item = rep.fuzz.results.get(result_vec_idx)?;
            let target = rep.validated_target().ok().unwrap_or_else(|| TargetEndpoint {
                scheme: if rep.scheme.eq_ignore_ascii_case("http") {
                    "http".to_owned()
                } else {
                    "https".to_owned()
                },
                host: rep.host.clone(),
                port: rep.port.parse::<u16>().unwrap_or(443),
            });
            let head = split_head_and_body(&item.request_raw)
                .map(|(h, _)| String::from_utf8_lossy(h).into_owned())
                .unwrap_or_else(|| String::from_utf8_lossy(&item.request_raw).into_owned());
            let method = extract_request_method(&head);
            Some((target, item.request_raw.clone(), method))
        });
        if let Some((target, raw_wire, method)) = extracted {
            self.forward_request_to_downstream(target, raw_wire, method, downstream_name);
        }
    }

    /// Adds a new Match & Replace rule from the Proxy Settings draft inputs and persists/applies live.
    pub fn add_match_replace_rule_from_draft(&mut self) {
        let match_pattern = self.proxy.new_mr_match.clone();
        let replace = self.proxy.new_mr_replace.clone();
        if match_pattern.trim().is_empty() && replace.trim().is_empty() {
            self.status_message = Some("匹配内容与替换内容不能同时为空".to_owned());
            return;
        }
        self.proxy.rules.match_replace.push(MatchReplaceRule {
            enabled: true,
            scope: self.proxy.new_mr_scope,
            match_pattern,
            replace,
            case_sensitive: self.proxy.new_mr_case_sensitive,
            comment: self.proxy.new_mr_comment.trim().to_owned(),
        });
        self.proxy.new_mr_match.clear();
        self.proxy.new_mr_replace.clear();
        self.proxy.new_mr_comment.clear();
        self.sync_and_persist_proxy_rules();
        self.status_message = Some("已添加 Match & Replace 规则（即时生效）".to_owned());
    }

    /// Adds a new Hostname Resolution override from draft inputs and persists/applies live.
    pub fn add_host_override_from_draft(&mut self) {
        let host = self.proxy.new_host_override_host.trim().to_owned();
        let ip = self.proxy.new_host_override_ip.trim().to_owned();
        if host.is_empty() || ip.is_empty() {
            self.status_message = Some("请填写域名与目标 IP".to_owned());
            return;
        }
        self.proxy.rules.host_overrides.push(HostOverrideRule {
            enabled: true,
            host,
            ip,
        });
        self.proxy.new_host_override_host.clear();
        self.sync_and_persist_proxy_rules();
        self.status_message = Some("已添加自定义 Hosts 映射（即时生效）".to_owned());
    }

    /// Forwards the currently selected (or front) queued intercepted request.
    pub fn forward_front_intercept(&mut self) {
        if let Some(id) = self.proxy.selected_request().map(|r| r.id) {
            self.forward_intercept(id);
        }
    }

    /// Drops a specific queued intercepted request and aborts its connection.
    pub fn drop_intercept(&mut self, id: u64) {
        if self.backend.intercept_decide(id, InterceptDecision::Drop) {
            self.proxy.queue.retain(|r| r.id != id);
            if self.proxy.selected_id == Some(id) || self.proxy.editor_req_id == Some(id) {
                self.proxy.clear_editor();
            }
            self.sync_proxy_editor();
            self.status_message = Some("已丢弃拦截请求".to_owned());
        } else {
            self.status_message = Some("丢弃失败：未找到待处理请求".to_owned());
        }
    }

    /// Drops the currently selected (or front) queued intercepted request.
    pub fn drop_front_intercept(&mut self) {
        if let Some(id) = self.proxy.selected_request().map(|r| r.id) {
            self.drop_intercept(id);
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

    /// Drops all queued intercepted requests in FIFO order.
    pub fn drop_all_intercept(&mut self) {
        if self.proxy.queue.is_empty() {
            return;
        }
        self.backend.intercept_drop_all();
        self.proxy.queue.clear();
        self.proxy.clear_editor();
        self.status_message = Some("已丢弃全部拦截请求".to_owned());
    }

    /// Extracts the request `(target, head_text, body)` suitable for Repeater or cURL export for
    /// any queued intercept item — including intercepted Responses (via `associated_request`).
    fn intercept_request_for_repeater(&self, id: u64) -> Option<(TargetEndpoint, String, RequestBody)> {
        let req = self.proxy.queue.iter().find(|r| r.id == id)?;
        if req.direction == InterceptDirection::Response {
            let target = req.target.clone();
            if let Some(assoc) = req.associated_request.as_deref().filter(|s| !s.trim().is_empty())
            {
                let (head, body_text) = split_head_and_body_str(assoc);
                return Some((target, head, RequestBody::Utf8(body_text)));
            }
            let host_hdr = if (target.scheme.eq_ignore_ascii_case("https") && target.port == 443)
                || (target.scheme.eq_ignore_ascii_case("http") && target.port == 80)
            {
                target.host.clone()
            } else {
                format!("{}:{}", target.host, target.port)
            };
            let req_line = req
                .request_summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!("{s} HTTP/1.1"))
                .unwrap_or_else(|| "GET / HTTP/1.1".to_owned());
            return Some((
                target,
                format!("{req_line}\nHost: {host_hdr}"),
                RequestBody::Utf8(String::new()),
            ));
        }
        self.intercept_head_and_body_for(id)
    }

    /// Sends a specific queued intercepted request or response's associated request to a new Repeater `.http` file.
    pub fn send_intercept_id_to_repeater(&mut self, id: u64) {
        let Some((target, head_text, body)) = self.intercept_request_for_repeater(id) else {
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

    /// Sends the currently selected intercepted request (or associated request for an intercepted
    /// response) to a new Repeater `.http` file.
    pub fn send_intercept_to_repeater(&mut self) {
        let Some(id) = self.proxy.selected_request().map(|r| r.id) else {
            return;
        };
        self.send_intercept_id_to_repeater(id);
    }

    /// Replays a queued intercepted request immediately through the active Browser Console tab
    /// via in-page `fetch(..., { credentials: "include" })` and logs the response in `console.browser`.
    pub fn replay_intercept_via_browser_console(&mut self, id: u64) {
        let Some((target, head_text, body)) = self.intercept_request_for_repeater(id) else {
            return;
        };
        let Some((_cdp, ws_url, target_title)) = self.browser_console_active_ws_and_title() else {
            self.open_browser_console_tab();
            self.browser_console.last_error = Some(
                "尚未连接 Browser Console：请先点击顶部「启动浏览器 ▾」或连接 CDP，再重试重放".to_owned(),
            );
            return;
        };
        let doc = HttpFileDoc {
            target: target.clone(),
            auto_content_length: self.proxy.auto_content_length,
            head_text,
            body,
        };
        let raw_wire = doc.to_wire_bytes();
        let pre_script = self.browser_console_effective_pre_script();
        self.backend.replay_wire_via_browser_console(
            ws_url,
            target_title,
            target,
            raw_wire,
            pre_script,
            crate::backend::BrowserConsoleSource::Proxy,
            format!("Proxy #{id}"),
        );
        self.set_status_message(format!("已通过 Browser Console 重放请求 #{id}，结果见 console.browser"));
    }

    /// Generates an editable in-page `await fetch(...)` snippet for intercepted request `id`
    /// inside `console.browser` and focuses that tab.
    pub fn send_intercept_to_browser_console(&mut self, id: u64) {
        let Some((target, head_text, body)) = self.intercept_request_for_repeater(id) else {
            return;
        };
        let doc = HttpFileDoc {
            target: target.clone(),
            auto_content_length: self.proxy.auto_content_length,
            head_text,
            body,
        };
        let raw_wire = doc.to_wire_bytes();
        let req = match crate::backend::build_cdp_fetch_request_from_wire(&target, &raw_wire) {
            Ok(r) => r,
            Err(err) => {
                self.set_status_message(err);
                return;
            }
        };
        let mut hdr_map = serde_json::Map::new();
        for (k, v) in &req.headers {
            let low = k.to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "host" | "content-length" | "connection" | "cookie" | "origin" | "referer"
                    | "accept-encoding" | "user-agent"
            ) || low.starts_with("sec-")
                || low.starts_with("proxy-")
            {
                continue;
            }
            hdr_map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        let url_json = serde_json::to_string(&req.url).unwrap_or_else(|_| "\"/\"".to_owned());
        let method_json =
            serde_json::to_string(&req.method).unwrap_or_else(|_| "\"GET\"".to_owned());
        let headers_json = serde_json::to_string_pretty(&serde_json::Value::Object(hdr_map))
            .unwrap_or_else(|_| "{}".to_owned());
        let body_part = match &req.body {
            Some(b) => format!(
                ",\n  body: {}",
                serde_json::to_string(b).unwrap_or_else(|_| "\"\"".to_owned())
            ),
            None => String::new(),
        };
        self.browser_console.js_input = format!(
            "await (async () => {{\n  const res = await fetch({url_json}, {{\n    method: {method_json},\n    credentials: \"include\",\n    headers: {headers_json}{body_part}\n  }});\n  return {{ status: res.status, text: await res.text() }};\n}})()"
        );
        self.open_browser_console_tab();
        self.set_status_message(format!("已将 Proxy 请求 #{id} 转为 fetch 片段写入 console.browser"));
    }

    /// Builds a `curl` command for a queued intercepted request (or response's associated request) by ID.
    pub fn build_intercept_curl(&self, id: u64) -> Option<String> {
        let (target, head_text, body) = self.intercept_request_for_repeater(id)?;
        let mut lines = head_text.lines();
        let req_line = lines.next().unwrap_or("GET / HTTP/1.1");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("GET");
        let path = parts.next().unwrap_or("/");
        let default_port = if target.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let url = if target.port == default_port {
            format!("{}://{}{}", target.scheme, target.host, path)
        } else {
            format!("{}://{}:{}{}", target.scheme, target.host, target.port, path)
        };
        let mut cmd = format!("curl -X {method} '{}'", url.replace('\'', "'\\''"));
        for header in lines {
            let trimmed = header.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((name, _)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                continue;
            }
            cmd.push_str(&format!(" -H '{}'", trimmed.replace('\'', "'\\''")));
        }
        match body {
            RequestBody::Utf8(ref s) if !s.is_empty() => {
                cmd.push_str(&format!(" --data-raw '{}'", s.replace('\'', "'\\''")));
            }
            RequestBody::RawBytes(ref b) if !b.is_empty() => {
                cmd.push_str(&format!(" --data-binary '<{} raw bytes>'", b.len()));
            }
            _ => {}
        }
        Some(cmd)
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

    /// Resets all History search/method/status/static filters and refreshes the query.
    pub fn reset_history_filters(&mut self) {
        self.history.filter = HistoryFilter::default();
        self.history.method_filter = "ALL".to_owned();
        self.history.status_filter = "ALL".to_owned();
        self.refresh_history_query();
    }

    /// Flushes any pending debounced History note edit to SQLite (synchronously on exit/switch,
    /// asynchronously during normal interaction).
    pub fn flush_pending_history_note(&mut self, sync: bool) {
        if let Some((id, note, _)) = self.history.pending_note_save.take() {
            if sync {
                self.backend.update_history_note_sync(id, &note);
            } else {
                self.backend.update_history_note(id, note);
            }
        }
    }

    /// Selects a History row and lazily loads its raw request/response payload.
    pub fn select_history_row(&mut self, id: i64) {
        let changed = self.history.selected_id != Some(id);
        if changed {
            self.flush_pending_history_note(false);
        }
        self.history.selected_id = Some(id);
        if changed {
            self.history.selected_detail = None;
            self.history.selected_url_display.clear();
            self.history.req_inspector_text.clear();
            self.history.req_inspector_notice = None;
            self.history.resp_inspector_text.clear();
            self.history.resp_inspector_notice = None;
            self.history.cached_req_key = None;
            self.history.cached_resp_key = None;
        }
        self.backend.load_history_detail(id);
    }

    /// Recomputes cached inspector strings for the currently selected History detail,
    /// reusing memoized `(detail_id, view_mode)` previews for both Request and Response so
    /// switching view modes or rows never re-decompresses or re-formats redundantly.
    pub fn sync_history_inspector(&mut self) {
        let Some(detail) = &self.history.selected_detail else {
            self.history.selected_url_display.clear();
            self.history.req_inspector_text.clear();
            self.history.req_inspector_notice = None;
            self.history.resp_inspector_text.clear();
            self.history.resp_inspector_notice = None;
            self.history.cached_req_key = None;
            self.history.cached_resp_key = None;
            self.history.resp_rendered = None;
            self.history.cached_render_id = None;
            return;
        };

        let detail_id = detail.summary.id;
        let req_key = (detail_id, self.history.req_view);
        if self.history.cached_req_key != Some(req_key) {
            if let Some((text, notice)) = self.history.req_preview_cache.get(&req_key) {
                self.history.req_inspector_text = text.clone();
                self.history.req_inspector_notice = notice.clone();
            } else {
                let req_ct = extract_header_value_from_raw(&detail.request_raw, "content-type");
                let req_ce = extract_header_value_from_raw(&detail.request_raw, "content-encoding");
                let (req_text, req_notice) = format_http_message_preview(
                    &detail.request_raw,
                    req_ct.as_deref(),
                    req_ce.as_deref(),
                    self.history.req_view,
                );
                self.history.preview_format_count =
                    self.history.preview_format_count.saturating_add(1);
                if self.history.req_preview_cache.len() >= MAX_PREVIEW_CACHE_ENTRIES {
                    self.history.req_preview_cache.clear();
                }
                self.history
                    .req_preview_cache
                    .insert(req_key, (req_text.clone(), req_notice.clone()));
                self.history.req_inspector_text = req_text;
                self.history.req_inspector_notice = req_notice;
            }
            self.history.cached_req_key = Some(req_key);
        }

        if self.history.resp_view == PayloadViewMode::Render {
            if self.history.cached_render_id != Some(detail_id) {
                let resp_ct = if detail.summary.mime_type.is_empty() {
                    extract_header_value_from_raw(&detail.response_raw, "content-type")
                } else {
                    Some(detail.summary.mime_type.clone())
                };
                let resp_ce = detail.response_content_encoding.clone().or_else(|| {
                    extract_header_value_from_raw(&detail.response_raw, "content-encoding")
                });
                let body = floatsuite_core::http_wire::split_head_and_body(&detail.response_raw)
                    .map(|(_, b)| b)
                    .unwrap_or(&[]);
                self.history.resp_rendered = Some(
                    crate::views::response_render::build_rendered_response_from_parts(
                        body,
                        resp_ct.as_deref(),
                        resp_ce.as_deref(),
                    ),
                );
                self.history.cached_render_id = Some(detail_id);
            }
        } else {
            let resp_key = (detail_id, self.history.resp_view);
            if self.history.cached_resp_key != Some(resp_key) {
                if let Some((text, notice)) = self.history.resp_preview_cache.get(&resp_key) {
                    self.history.resp_inspector_text = text.clone();
                    self.history.resp_inspector_notice = notice.clone();
                } else {
                    let resp_ct = if detail.summary.mime_type.is_empty() {
                        extract_header_value_from_raw(&detail.response_raw, "content-type")
                    } else {
                        Some(detail.summary.mime_type.clone())
                    };
                    let resp_ce = detail.response_content_encoding.clone().or_else(|| {
                        extract_header_value_from_raw(&detail.response_raw, "content-encoding")
                    });
                    let (resp_text, resp_notice) = format_http_message_preview(
                        &detail.response_raw,
                        resp_ct.as_deref(),
                        resp_ce.as_deref(),
                        self.history.resp_view,
                    );
                    self.history.preview_format_count =
                        self.history.preview_format_count.saturating_add(1);
                    if self.history.resp_preview_cache.len() >= MAX_PREVIEW_CACHE_ENTRIES {
                        self.history.resp_preview_cache.clear();
                    }
                    self.history
                        .resp_preview_cache
                        .insert(resp_key, (resp_text.clone(), resp_notice.clone()));
                    self.history.resp_inspector_text = resp_text;
                    self.history.resp_inspector_notice = resp_notice;
                }
                self.history.cached_resp_key = Some(resp_key);
            }
        }
    }

    /// Returns the text to copy when the user clicks "Copy Response" in the History inspector,
    /// falling back to formatting `selected_detail.response_raw` when in `Render` mode.
    pub fn history_response_copy_text(&self) -> String {
        if self.history.resp_view != PayloadViewMode::Render
            && !self.history.resp_inspector_text.is_empty()
        {
            return self.history.resp_inspector_text.clone();
        }
        let Some(detail) = self.history.selected_detail.as_ref() else {
            return self.history.resp_inspector_text.clone();
        };
        let resp_ct = if detail.summary.mime_type.is_empty() {
            extract_header_value_from_raw(&detail.response_raw, "content-type")
        } else {
            Some(detail.summary.mime_type.clone())
        };
        let resp_ce = detail.response_content_encoding.clone().or_else(|| {
            extract_header_value_from_raw(&detail.response_raw, "content-encoding")
        });
        format_http_message_preview(
            &detail.response_raw,
            resp_ct.as_deref(),
            resp_ce.as_deref(),
            PayloadViewMode::Raw,
        )
        .0
    }

    /// Opens the currently selected History item's URL in the OS default browser.
    pub fn open_history_response_in_browser(&mut self) {
        let url = self.history.selected_url_display.trim().to_owned();
        if url.is_empty() {
            self.status_message = Some("当前记录缺少有效的目标 URL".to_owned());
            return;
        }
        let launch_os_browser = self.temp_config_dir.is_none();
        self.backend.open_url_in_browser(url, launch_os_browser);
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

    /// Sends a History row to `console.browser` as an editable `await fetch(...)` JS snippet.
    pub fn send_history_to_browser_console(&mut self, id: i64) {
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == id)
            .cloned()
        {
            self.send_history_detail_to_browser_console(&detail);
            return;
        }
        self.history.pending_send_browser_console_id = Some(id);
        self.backend.load_history_detail(id);
    }

    /// Converts a loaded [`HistoryDetail`] into a ready-to-run `await fetch(...)` snippet inside
    /// `console.browser` and focuses that tab.
    pub fn send_history_detail_to_browser_console(&mut self, detail: &HistoryDetail) {
        let target = TargetEndpoint {
            scheme: detail.summary.scheme.clone(),
            host: detail.summary.host.clone(),
            port: detail.summary.port,
        };
        let req = match crate::backend::build_cdp_fetch_request_from_wire(
            &target,
            &detail.request_raw,
        ) {
            Ok(r) => r,
            Err(err) => {
                self.set_status_message(err);
                return;
            }
        };
        let mut hdr_map = serde_json::Map::new();
        for (k, v) in &req.headers {
            let low = k.to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "host"
                    | "content-length"
                    | "connection"
                    | "cookie"
                    | "origin"
                    | "referer"
                    | "accept-encoding"
                    | "user-agent"
            ) || low.starts_with("sec-")
                || low.starts_with("proxy-")
            {
                continue;
            }
            hdr_map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        let url_json = serde_json::to_string(&req.url).unwrap_or_else(|_| "\"/\"".to_owned());
        let method_json =
            serde_json::to_string(&req.method).unwrap_or_else(|_| "\"GET\"".to_owned());
        let headers_json = serde_json::to_string_pretty(&serde_json::Value::Object(hdr_map))
            .unwrap_or_else(|_| "{}".to_owned());
        let body_part = match &req.body {
            Some(b) => format!(
                ",\n  body: {}",
                serde_json::to_string(b).unwrap_or_else(|_| "\"\"".to_owned())
            ),
            None => String::new(),
        };
        self.browser_console.js_input = format!(
            "await (async () => {{\n  const res = await fetch({url_json}, {{\n    method: {method_json},\n    credentials: \"include\",\n    headers: {headers_json}{body_part}\n  }});\n  return {{ status: res.status, text: await res.text() }};\n}})()"
        );
        self.open_browser_console_tab();
        self.set_status_message(format!(
            "已将 History #{} 转为 fetch 片段写入 console.browser",
            detail.summary.id
        ));
    }

    /// Copies a History row as a `curl` command, automatically loading its detail if unselected.
    pub fn copy_history_curl(&mut self, id: i64, ui: &mut Ui<'_>) {
        if let Some(detail) = self
            .history
            .selected_detail
            .as_ref()
            .filter(|d| d.summary.id == id)
        {
            let curl = build_history_curl(detail);
            self.clipboard.write_text(ui, &curl);
            self.status_message = Some("已复制为 curl 命令".to_owned());
            return;
        }
        self.history.pending_copy_curl_id = Some(id);
        self.backend.load_history_detail(id);
        self.status_message = Some("正在加载报文以复制 curl...".to_owned());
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

    pub fn create_and_open_repeater_doc(&mut self, doc: HttpFileDoc) {
        let method = extract_request_method(&doc.head_text);
        let path = extract_request_path(&doc.head_text);
        let slug = format!("{method}-{path}");
        if let Some(ws) = &self.workspace {
            match ws.create_repeater_file(&slug, &doc) {
                Ok(created_path) => {
                    let fs_dir = ws.floatsuite_dir();
                    let repeater_dir = ws.repeater_dir();
                    self.refresh_file_tree();
                    self.tree_expanded.insert(fs_dir);
                    self.tree_expanded.insert(repeater_dir);
                    self.open_repeater_file(created_path);
                    self.status_message = Some("已保存为 Request".to_owned());
                    return;
                }
                Err(err) => {
                    self.status_message = Some(format!("创建 Request 文件失败: {err}"));
                }
            }
        }
        let id = self.alloc_tab_id();
        self.repeaters
            .insert(id, RepeaterTabState::from_doc(None, doc));
        self.tabs.push(TabEntry::new(
            id,
            TabKind::Repeater(id),
            format!("{method}.http"),
            true,
        ));
        self.active_tab_id = Some(id);
    }

    /// Deletes one or more History rows and updates local state immediately.
    pub fn delete_history_rows(&mut self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let id_set: BTreeSet<i64> = ids.iter().copied().collect();
        for &id in &id_set {
            self.backend.delete_history(id);
            self.history.evict_preview_cache(id);
            self.history.selected_ids.remove(&id);
        }
        self.history.rows.retain(|r| !id_set.contains(&r.id));
        self.history.total_count = self.history.total_count.saturating_sub(id_set.len());
        if self
            .history
            .selected_id
            .is_some_and(|sid| id_set.contains(&sid))
        {
            self.history.selected_id = None;
            self.history.selected_detail = None;
            self.sync_history_inspector();
        }
        self.status_message = Some(if id_set.len() == 1 {
            format!("已删除记录 #{}", ids[0])
        } else {
            format!("已删除 {} 条历史记录", id_set.len())
        });
    }

    /// Deletes a single History row and updates local state immediately.
    pub fn delete_history_row(&mut self, id: i64) {
        self.delete_history_rows(&[id]);
    }

    /// Clears all persisted History records asynchronously.
    pub fn clear_all_history(&mut self) {
        self.backend.clear_history();
        self.history.rows.clear();
        self.history.selected_id = None;
        self.history.selected_ids.clear();
        self.history.selected_detail = None;
        self.history.total_count = 0;
        self.history.clear_preview_cache();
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

    /// Silently persists a valid, dirty `.http` Repeater tab to disk (debounced auto-save
    /// during editing, or synchronous flush on tab close / Send). Never overwrites a corrupt
    /// `.http` file (`parse_failed`) or an incomplete/invalid target while typing.
    pub fn auto_save_repeater_tab(&mut self, tab_id: u64, rep_id: u64, sync_write: bool) {
        let write_job: Option<(PathBuf, String)> = {
            let Some(rep) = self.repeaters.get_mut(&rep_id) else {
                return;
            };
            rep.auto_save_due_at = None;
            if rep.parse_failed || !rep.dirty {
                return;
            }
            if rep.validated_target().is_err() {
                return;
            }
            let Some(path) = rep.path.clone() else {
                return;
            };
            let doc = rep.to_doc();
            let serialized = serialize_http_file(&doc);
            if serialized == rep.saved_snapshot {
                rep.dirty = false;
                None
            } else {
                rep.mark_saved(&doc, serialized.clone());
                Some((path, serialized))
            }
        };
        if let Some((path, serialized)) = write_job {
            if sync_write {
                let _ = fs::write(&path, &serialized);
            } else {
                self.backend.write_text_file_async(path, serialized);
            }
        }
        self.set_tab_dirty(tab_id, false);
    }

    /// Dispatches the HTTP/HTTPS request for Repeater tab `rep_id`.
    pub fn send_repeater_tab(&mut self, rep_id: u64) {
        if let Some(tab_id) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Repeater(rep_id))
            .map(|t| t.id)
        {
            self.auto_save_repeater_tab(tab_id, rep_id, false);
        }
        let strict_tls = self.proxy.strict_upstream_tls;
        let (target, raw_wire, method, send_mode, browser_target, tab_title) = {
            let Some(rep) = self.repeaters.get_mut(&rep_id) else {
                return;
            };
            if rep.sending {
                return;
            }
            if rep.parse_failed {
                rep.error = Some("当前 .http 文件解析失败，请先修复后再发送".to_owned());
                rep.error_is_send = false;
                return;
            }
            let target = match rep.validated_target() {
                Ok(t) => t,
                Err(msg) => {
                    rep.error = Some(msg);
                    rep.error_is_send = false;
                    return;
                }
            };
            let mut doc = rep.to_doc();
            doc.target = target.clone();
            let method = extract_request_method(&doc.head_text);
            let raw_wire = doc.to_wire_bytes();
            rep.error = None;
            rep.error_is_send = false;
            let title = rep
                .path
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("request-{rep_id}.http"));
            (
                target,
                raw_wire,
                method,
                rep.send_mode,
                rep.browser_target.clone(),
                title,
            )
        };
        let send_id = match send_mode {
            RepeaterSendMode::Native => self.backend.send_repeater(
                rep_id,
                target,
                raw_wire,
                method,
                SendOptions {
                    timeout: Duration::from_secs(30),
                    strict_tls,
                    upstream_rules: Some(self.proxy.rules.clone()),
                },
            ),
            RepeaterSendMode::BrowserConsole => {
                let req_origin = format_target_origin(&target);
                let Some((_cdp, ws_url, target_title)) =
                    self.browser_console_ws_for_origin(&browser_target, Some(&req_origin))
                else {
                    if let Some(rep) = self.repeaters.get_mut(&rep_id) {
                        rep.error = Some(
                            "尚未连接 Browser Console：请先打开左侧 console.browser 启动本机浏览器或连接 CDP".to_owned(),
                        );
                        rep.error_is_send = true;
                    }
                    return;
                };
                let pre_script = self.browser_console_effective_pre_script();
                self.backend.send_repeater_via_browser_console(
                    rep_id,
                    tab_title,
                    ws_url,
                    target_title,
                    target,
                    raw_wire,
                    pre_script,
                    Duration::from_secs(30),
                )
            }
        };
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.sending = true;
            rep.active_send_id = send_id;
        }
    }

    /// Opens the active Repeater request URL in the OS default browser on a background thread.
    pub fn open_repeater_response_in_browser(&mut self, rep_id: u64) {
        let Some(url) = self
            .repeaters
            .get(&rep_id)
            .and_then(RepeaterTabState::active_base_url)
        else {
            self.status_message = Some("当前请求缺少有效的目标 URL".to_owned());
            return;
        };
        let launch_os_browser = self.temp_config_dir.is_none();
        self.backend.open_url_in_browser(url, launch_os_browser);
    }

    /// Opens the currently selected intercepted Proxy item's URL in the OS default browser.
    pub fn open_proxy_response_in_browser(&mut self) {
        let Some(url) = self.proxy.response_base_url() else {
            self.status_message = Some("当前拦截项缺少有效的目标 URL".to_owned());
            return;
        };
        let launch_os_browser = self.temp_config_dir.is_none();
        self.backend.open_url_in_browser(url, launch_os_browser);
    }

    /// Cancels an in-flight request for Repeater tab `rep_id`.
    pub fn cancel_repeater_tab(&mut self, rep_id: u64) {
        self.backend.cancel_repeater(rep_id);
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.sending = false;
            rep.active_send_id = 0;
            let has_prior_resp = rep
                .history_index
                .and_then(|idx| rep.history.get(idx))
                .is_some_and(|item| item.raw_response.is_some());
            rep.error = Some("请求已取消".to_owned());
            // Keep prior response accessible in the response pane if one already exists.
            rep.error_is_send = !has_prior_resp;
        }
    }

    /// Starts an integrated concurrent Fuzzer run on Repeater tab `rep_id`.
    pub fn start_repeater_fuzz(&mut self, rep_id: u64) {
        if let Some(tab_id) = self
            .tabs
            .iter()
            .find(|t| t.kind == TabKind::Repeater(rep_id))
            .map(|t| t.id)
        {
            self.auto_save_repeater_tab(tab_id, rep_id, false);
        }
        let strict_tls = self.proxy.strict_upstream_tls;
        let ws_root = self.workspace.as_ref().map(|w| w.root.clone());
        let rules = Some(self.proxy.rules.clone());

        let prepared = {
            let Some(rep) = self.repeaters.get_mut(&rep_id) else {
                return;
            };
            if rep.parse_failed {
                rep.fuzz.error = Some("当前 .http 文件解析失败，请先修复后再 Fuzz".to_owned());
                return;
            }
            let target = match rep.validated_target() {
                Ok(t) => t,
                Err(msg) => {
                    rep.fuzz.error = Some(msg);
                    return;
                }
            };
            let template_text = if rep.is_inline_editable() {
                rep.raw_editor.clone()
            } else {
                rep.head_text.clone()
            };
            let pos_count = match FuzzTemplate::parse(&template_text) {
                Ok(tpl) => {
                    if tpl.positions.is_empty() {
                        rep.fuzz.error = Some(
                            "未检测到 §...§ 注入点：请在左侧模板选中文本后点击「添加 §」或「自动标记」"
                                .to_owned(),
                        );
                        return;
                    }
                    tpl.positions.len()
                }
                Err(err) => {
                    rep.fuzz.error = Some(err.to_string());
                    return;
                }
            };
            let needed = rep.fuzz.ensure_sets(pos_count);
            let concurrency = rep
                .fuzz
                .concurrency_text
                .trim()
                .parse::<usize>()
                .unwrap_or(10)
                .clamp(1, 128);
            let delay_ms = rep
                .fuzz
                .delay_ms_text
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                .min(60_000);
            let timeout_secs = rep
                .fuzz
                .timeout_secs_text
                .trim()
                .parse::<u64>()
                .unwrap_or(10)
                .clamp(1, 120);

            let sets: Vec<PayloadSetConfig> =
                rep.fuzz.payload_sets.iter().take(needed).cloned().collect();
            let mode = rep.fuzz.attack_mode;
            let config = FuzzRunConfig {
                target,
                auto_content_length: rep.auto_content_length,
                concurrency,
                delay_ms,
                timeout_ms: timeout_secs.saturating_mul(1000),
                strict_tls,
                upstream_rules: rules,
                grep_pattern: rep.fuzz.grep_pattern.clone(),
                grep_regex: rep.fuzz.grep_regex,
                max_capture_bytes: DEFAULT_FUZZ_MAX_CAPTURE_BYTES,
            };

            rep.fuzz.error = None;
            rep.fuzz.results.clear();
            rep.fuzz.bump_results_rev();
            rep.fuzz.selected_result_index = None;
            rep.fuzz.filter_status = "ALL".to_owned();
            rep.fuzz.filter_status_code = None;
            rep.fuzz.only_anomalies = false;
            rep.fuzz.invalidate_inspector_cache();
            rep.fuzz.sync_inspector();
            rep.fuzz.total_requests = 0;
            rep.fuzz.completed_requests = 0;
            rep.fuzz.started_at = Some(Instant::now());
            rep.fuzz.elapsed_secs = 0.0;
            rep.fuzz.status = FuzzRunStatus::Running;
            rep.fuzz.stage = FuzzViewStage::Results;
            let send_mode = rep.fuzz.send_mode;
            let browser_target = rep.browser_target.clone();
            let tab_title = rep
                .path
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("request-{rep_id}.http"));
            (
                template_text,
                mode,
                sets,
                config,
                send_mode,
                browser_target,
                tab_title,
            )
        };

        let (template_text, mode, sets, config, send_mode, browser_target, tab_title) = prepared;
        let run_id = match send_mode {
            crate::backend::FuzzerSendMode::Native => self
                .backend
                .start_fuzz(rep_id, template_text, mode, sets, ws_root, config),
            crate::backend::FuzzerSendMode::BrowserFetch
            | crate::backend::FuzzerSendMode::BrowserDomXss => {
                let req_origin = format_target_origin(&config.target);
                let Some((cdp_http_url, ws_url, target_title)) =
                    self.browser_console_ws_for_origin(&browser_target, Some(&req_origin))
                else {
                    if let Some(rep) = self.repeaters.get_mut(&rep_id) {
                        rep.fuzz.status = FuzzRunStatus::Idle;
                        rep.fuzz.error = Some(
                            "尚未连接 Browser Console：请先打开左侧 console.browser 启动浏览器或连接 CDP".to_owned(),
                        );
                    }
                    return;
                };
                let pre_script = self.browser_console_effective_pre_script();
                self.backend.start_fuzz_via_browser_console(
                    rep_id,
                    tab_title,
                    send_mode,
                    cdp_http_url,
                    ws_url,
                    target_title,
                    pre_script,
                    template_text,
                    mode,
                    sets,
                    ws_root,
                    config,
                )
            }
        };
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.fuzz.active_run_id = run_id;
        }
    }

    /// Pauses an active Fuzzer run on `rep_id`.
    pub fn pause_repeater_fuzz(&mut self, rep_id: u64) {
        let mut paused = false;
        if let Some(rep) = self.repeaters.get_mut(&rep_id)
            && rep.fuzz.status == FuzzRunStatus::Running
        {
            rep.fuzz.status = FuzzRunStatus::Paused;
            if let Some(started) = rep.fuzz.started_at {
                rep.fuzz.elapsed_secs = started.elapsed().as_secs_f64();
            }
            self.backend.set_fuzz_control(rep_id, FuzzControl::Paused);
            paused = true;
        }
        if paused {
            self.persist_fuzz_results_for_tab(rep_id, false);
        }
    }

    /// Resumes a paused Fuzzer run on `rep_id`.
    pub fn resume_repeater_fuzz(&mut self, rep_id: u64) {
        if let Some(rep) = self.repeaters.get_mut(&rep_id)
            && rep.fuzz.status == FuzzRunStatus::Paused
        {
            rep.fuzz.status = FuzzRunStatus::Running;
            self.backend.set_fuzz_control(rep_id, FuzzControl::Running);
        }
    }

    /// Stops an active or paused Fuzzer run on `rep_id`, preserving all collected results.
    pub fn stop_repeater_fuzz(&mut self, rep_id: u64) {
        self.backend.set_fuzz_control(rep_id, FuzzControl::Stopped);
        let mut stopped = false;
        if let Some(rep) = self.repeaters.get_mut(&rep_id)
            && matches!(rep.fuzz.status, FuzzRunStatus::Running | FuzzRunStatus::Paused)
        {
            rep.fuzz.status = FuzzRunStatus::Stopped;
            if let Some(started) = rep.fuzz.started_at {
                rep.fuzz.elapsed_secs = started.elapsed().as_secs_f64();
            }
            stopped = true;
        }
        if stopped {
            self.persist_fuzz_results_for_tab(rep_id, false);
        }
    }

    /// Clears collected Fuzzer results on `rep_id` (stops first if active).
    pub fn clear_repeater_fuzz_results(&mut self, rep_id: u64) {
        self.stop_repeater_fuzz(rep_id);
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            rep.fuzz.results.clear();
            rep.fuzz.bump_results_rev();
            rep.fuzz.selected_result_index = None;
            rep.fuzz.total_requests = 0;
            rep.fuzz.completed_requests = 0;
            rep.fuzz.elapsed_secs = 0.0;
            rep.fuzz.started_at = None;
            rep.fuzz.error = None;
            rep.fuzz.status = FuzzRunStatus::Idle;
            rep.fuzz.invalidate_inspector_cache();
            rep.fuzz.sync_inspector();
        }
        self.persist_fuzz_results_for_tab(rep_id, false);
    }

    /// Updates a payload set's wordlist file path after picking a file via the OS file dialog.
    pub fn set_fuzz_wordlist_path(&mut self, rep_id: u64, set_idx: usize, path: PathBuf) {
        let display = if let Some(ws) = self.workspace.as_ref()
            && let Ok(rel) = path.strip_prefix(&ws.root)
        {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            path.to_string_lossy().into_owned()
        };
        if let Some(rep) = self.repeaters.get_mut(&rep_id) {
            while rep.fuzz.payload_sets.len() <= set_idx {
                rep.fuzz.payload_sets.push(PayloadSetConfig::default());
            }
            rep.fuzz.payload_sets[set_idx].kind = floatsuite_core::fuzzer::PayloadSourceKind::WordlistFile;
            rep.fuzz.payload_sets[set_idx].file_path = display;
        }
    }

    /// Opens one Fuzzer result row in a brand-new Repeater `.http` tab (with its captured response
    /// pre-populated in Repeater history).
    pub fn open_fuzz_result_in_new_repeater(&mut self, rep_id: u64, result_vec_idx: usize) {
        let extracted = self.repeaters.get(&rep_id).and_then(|rep| {
            let item = rep.fuzz.results.get(result_vec_idx)?;
            let target = rep.validated_target().ok().unwrap_or_else(|| TargetEndpoint {
                scheme: if rep.scheme.eq_ignore_ascii_case("http") {
                    "http".to_owned()
                } else {
                    "https".to_owned()
                },
                host: rep.host.clone(),
                port: rep.port.parse::<u16>().unwrap_or(443),
            });
            let (head, body) = match split_head_and_body(&item.request_raw) {
                Some((h, b)) => (
                    String::from_utf8_lossy(h).into_owned(),
                    match std::str::from_utf8(b) {
                        Ok(s) => RequestBody::Utf8(s.to_owned()),
                        Err(_) => RequestBody::RawBytes(b.to_vec()),
                    },
                ),
                None => (
                    String::from_utf8_lossy(&item.request_raw).into_owned(),
                    RequestBody::Utf8(String::new()),
                ),
            };
            let doc = HttpFileDoc {
                target,
                auto_content_length: rep.auto_content_length,
                head_text: head,
                body,
            };
            let hist_item = item.response.as_ref().map(|resp| RepeaterHistoryItem {
                status_code: resp.status_code,
                duration_ms: item.duration_ms,
                response_len: item.response_len,
                raw_response: Some(resp.clone()),
                error: item.error.clone(),
            });
            Some((doc, hist_item))
        });

        if let Some((doc, hist_item)) = extracted {
            self.create_and_open_repeater_doc(doc);
            if let Some(hist) = hist_item
                && let Some(TabKind::Repeater(new_rep_id)) = self
                    .active_tab_id
                    .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
                    .map(|t| t.kind)
                && let Some(new_rep) = self.repeaters.get_mut(&new_rep_id)
            {
                new_rep.history.push(hist);
                new_rep.history_index = Some(0);
                new_rep.sync_response_view();
            }
        }
    }

    /// Dispatches a right-click AI action on a specific Fuzzer result row.
    pub fn trigger_fuzz_result_ai_action(
        &mut self,
        rep_id: u64,
        result_vec_idx: usize,
        action: crate::views::file_editor::AiContextAction,
    ) {
        let packet = self.repeaters.get(&rep_id).and_then(|rep| {
            let item = rep.fuzz.results.get(result_vec_idx)?;
            let payload_summary = item.payloads.join(" | ");
            let label = format!("Fuzzer #{} ({payload_summary})", item.index + 1);
            let req_text = String::from_utf8_lossy(&item.request_raw).into_owned();
            let resp_text = item
                .response
                .as_ref()
                .map(|r| format_raw_response_preview(r, PayloadViewMode::Pretty).0)
                .or_else(|| item.error.clone());
            Some((label, req_text, resp_text))
        });
        if let Some((label, req_text, resp_text)) = packet {
            self.dispatch_http_ai_action(label, Some(&req_text), resp_text.as_deref(), action);
        }
    }

    /// Triggers a plugin right-click action on a Fuzzer result row or its Request/Response inspector.
    #[allow(clippy::too_many_arguments)]
    pub fn trigger_fuzz_result_plugin_action(
        &mut self,
        rep_id: u64,
        result_vec_idx: usize,
        target: ActionTarget,
        selection: Option<String>,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    ) {
        let Some(rep) = self.repeaters.get(&rep_id) else {
            return;
        };
        let Some(item) = rep.fuzz.results.get(result_vec_idx) else {
            return;
        };
        let fallback_target = rep.validated_target().ok();
        let req_text = String::from_utf8_lossy(&item.request_raw);
        let request = parse_raw_http_request_to_doc(&req_text, fallback_target)
            .map(|doc| http_doc_to_action_request(&doc));
        let response = item.response.as_ref().map(|r| ActionResponseData {
            status: r.status_code,
            reason: r.reason.clone(),
            headers: parse_raw_header_pairs(&r.raw_head),
            body: std::sync::Arc::from(r.body.as_slice()),
            content_encoding: r.content_encoding.clone(),
        });
        let ctx = ActionContext {
            target,
            history: None,
            request,
            response,
            file: None,
            folder: None,
            selection,
        };
        self.backend.run_plugin_action(
            plugin_id,
            plugin_name,
            action_id,
            action_title,
            None,
            None,
            None,
            ctx,
        );
    }

    /// Attaches the current Fuzzer request template and marked `§...§` positions to the AI
    /// composer and requests a targeted newline-separated payload list.
    pub fn ask_ai_generate_fuzz_payloads(&mut self, rep_id: u64) {
        let snippet = self.repeaters.get(&rep_id).map(|rep| {
            let tpl = if rep.is_inline_editable() {
                rep.raw_editor.clone()
            } else {
                rep.head_text.clone()
            };
            let mode = rep.fuzz.attack_mode.short_label();
            let base = rep
                .active_base_url()
                .unwrap_or_else(|| format!("{}://{}:{}", rep.scheme, rep.host, rep.port));
            (base, mode, tpl)
        });
        let Some((base, mode, tpl)) = snippet else {
            return;
        };
        let label = format!("Fuzzer 模板 ({mode})");
        let payload = format!("Target: {base}\nAttack Mode: {mode}\n\n```http\n{tpl}\n```");
        self.ai_panel_visible = true;
        self.ai.attached_context = Some(AiAttachedContext { label, payload });
        self.ai.input = "请根据上述 HTTP 请求模板中 `§...§` 标记的测试点，为我生成一批有针对性的测试用例载荷（每行一条，纯文本代码块，方便我直接复制到 Fuzzer 载荷列表中）。".to_owned();
        self.ai.focus_input_requested = true;
    }

    /// Saves workspace config settings (`listen_addr`, `strict_upstream_tls`) only when changed.
    /// Switches the active Winc-aligned keymap preset and persists it to workspace config.
    pub fn set_keymap_preset(&mut self, preset: KeymapPreset) {
        if self.keymap_preset == preset {
            return;
        }
        self.keymap_preset = preset;
        self.keymap_needs_sync = true;
        self.persist_workspace_config();
        self.status_message = Some(format!("已切换键位方案: {}", preset.title()));
    }

    /// Switches to the next tab in tab-bar order (wrapping around, matching Winc `NextTab`).
    pub fn activate_next_tab(&mut self) {
        if self.tabs.len() < 2 {
            return;
        }
        let next_idx = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
            .map_or(0, |i| (i + 1) % self.tabs.len());
        let id = self.tabs[next_idx].id;
        self.activate_tab(id);
    }

    /// Switches to the previous tab in tab-bar order (wrapping around, matching Winc `PreviousTab`).
    pub fn activate_prev_tab(&mut self) {
        if self.tabs.len() < 2 {
            return;
        }
        let prev_idx = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().position(|t| t.id == id))
            .map_or(0, |i| if i == 0 { self.tabs.len() - 1 } else { i - 1 });
        let id = self.tabs[prev_idx].id;
        self.activate_tab(id);
    }

    /// Focuses the 0-based `index`-th tab if it exists (matching Winc `FocusTab1..9`).
    pub fn focus_tab_number(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get(index) {
            let id = tab.id;
            self.activate_tab(id);
        }
    }

    pub fn persist_workspace_config(&mut self) {
        let trimmed = self.proxy.listen_addr_input.trim();
        let preset_key = self.keymap_preset.as_key();
        let proxy_changed = self.global_dir.config.listen_addr != trimmed
            || self.global_dir.config.strict_upstream_tls != self.proxy.strict_upstream_tls;
        let workbench_changed = self.global_dir.config.keymap_preset != preset_key;
        if !proxy_changed && !workbench_changed {
            return;
        }
        if proxy_changed {
            let proxy_cfg = self.global_dir.proxy_config_path();
            if let Err(err) = self.guard_programmatic_config_save(&proxy_cfg) {
                self.status_message = Some(err);
                return;
            }
            self.global_dir.config.listen_addr = trimmed.to_owned();
            self.global_dir.config.strict_upstream_tls = self.proxy.strict_upstream_tls;
            if let Err(err) = self.global_dir.save_proxy_config() {
                self.status_message = Some(format!("保存代理配置失败: {err}"));
                return;
            }
        }
        if workbench_changed {
            let wb_cfg = self.global_dir.workbench_config_path();
            if let Err(err) = self.guard_programmatic_config_save(&wb_cfg) {
                self.status_message = Some(err);
                return;
            }
            self.global_dir.config.keymap_preset = preset_key.to_owned();
            if let Err(err) = self.global_dir.save_workbench_config() {
                self.status_message = Some(format!("保存工作台配置失败: {err}"));
                return;
            }
        }
        self.global_config_fingerprint = self.global_dir.config_mtime_fingerprint();
    }

    /// Opens a platform-native file or folder dialog (uses Winc-style persistent STA `rfd` on
    /// Windows and `cpui::Ui::show_file_dialog` on macOS/Linux/headless tests).
    pub fn show_file_dialog(
        &self,
        ui: &mut Ui<'_>,
        purpose: DialogPurpose,
        dialog: cpui::FileDialog,
    ) {
        crate::file_dialog::show_dialog(ui, &self.file_dialogs, purpose, dialog);
    }

    /// Returns the currently selected single-line text (<200 bytes) in the active editor tab,
    /// used to pre-seed Global Workspace Search (`Mod+Shift+F`).
    fn active_editor_selection_seed(&self) -> Option<String> {
        let kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)?;
        let extract = |text: &str, anchor: usize, cursor: usize| -> Option<String> {
            if anchor == cursor {
                return None;
            }
            let (s, e) = if anchor < cursor {
                (anchor, cursor)
            } else {
                (cursor, anchor)
            };
            let s = snap_char_boundary(text, s);
            let e = snap_char_boundary(text, e);
            if e <= s || e - s >= 200 {
                return None;
            }
            let slice = &text[s..e];
            if slice.contains('\n') || slice.contains('\r') {
                return None;
            }
            Some(slice.to_owned())
        };
        match kind {
            TabKind::File(fid) => {
                let f = self.files.get(&fid)?;
                extract(&f.content, f.anchor, f.cursor)
            }
            TabKind::Repeater(rid) => {
                let r = self.repeaters.get(&rid)?;
                if r.resp_canvas.last_focus_tick > r.req_canvas.last_focus_tick {
                    extract(&r.resp_view_text, r.resp_canvas.anchor, r.resp_canvas.cursor)
                } else {
                    extract(&r.raw_editor, r.req_canvas.anchor, r.req_canvas.cursor)
                }
            }
            TabKind::History => {
                if self.history.resp_canvas.last_focus_tick > self.history.req_canvas.last_focus_tick
                {
                    extract(
                        &self.history.resp_inspector_text,
                        self.history.resp_canvas.anchor,
                        self.history.resp_canvas.cursor,
                    )
                } else {
                    extract(
                        &self.history.req_inspector_text,
                        self.history.req_canvas.anchor,
                        self.history.req_canvas.cursor,
                    )
                }
            }
            _ => None,
        }
    }

    /// Resolves the active editor `FileTabState` for in-file Find/Replace/Go-to-Line commands,
    /// closing any sibling find bar inside multi-pane views (Repeater / History / Proxy).
    fn active_find_target_mut(&mut self) -> Option<(&mut FileTabState, bool /* read_only */)> {
        let kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)?;
        match kind {
            TabKind::File(fid) => {
                let file = self.files.get_mut(&fid)?;
                if file.load_failed {
                    return None;
                }
                // Switch dual-mode visual/preview tabs into Source mode so Find / Go-to-Line is visible.
                if file.uses_visual_toml_editor() && file.toml_mode == TomlEditMode::Visual {
                    file.toml_mode = TomlEditMode::Source;
                }
                if file.is_markdown() && file.md_mode == MarkdownViewMode::Preview {
                    file.md_mode = MarkdownViewMode::Source;
                }
                Some((file, false))
            }
            TabKind::Repeater(rid) => {
                let rep = self.repeaters.get_mut(&rid)?;
                let resp_visible = rep.view_mode != PayloadViewMode::Render
                    && !rep.resp_view_text.is_empty();
                let use_resp =
                    resp_visible && rep.resp_canvas.last_focus_tick > rep.req_canvas.last_focus_tick;
                if use_resp {
                    rep.req_canvas.find.open = false;
                    Some((&mut rep.resp_canvas, true))
                } else {
                    rep.resp_canvas.find.open = false;
                    Some((&mut rep.req_canvas, rep.parse_failed))
                }
            }
            TabKind::History => {
                let resp_visible = self.history.resp_view != PayloadViewMode::Render
                    && !self.history.resp_inspector_text.is_empty();
                let req_visible = !self.history.req_inspector_text.is_empty();
                if !resp_visible && !req_visible {
                    return None;
                }
                let use_resp = resp_visible
                    && (self.history.resp_canvas.last_focus_tick
                        >= self.history.req_canvas.last_focus_tick
                        || !req_visible);
                if use_resp {
                    self.history.req_canvas.find.open = false;
                    Some((&mut self.history.resp_canvas, true))
                } else {
                    self.history.resp_canvas.find.open = false;
                    Some((&mut self.history.req_canvas, true))
                }
            }
            TabKind::Proxy => {
                self.proxy.editor_req_id?;
                let is_resp = self
                    .proxy
                    .queue
                    .iter()
                    .find(|q| Some(q.id) == self.proxy.editor_req_id)
                    .is_some_and(|q| q.direction == floatsuite_proxy::InterceptDirection::Response);
                if is_resp {
                    let use_assoc = !self.proxy.assoc_req_display.is_empty()
                        && self.proxy.assoc_req_canvas.last_focus_tick
                            > self.proxy.editor_canvas.last_focus_tick
                        && self.proxy.assoc_req_canvas.last_focus_tick
                            > self.proxy.pretty_canvas.last_focus_tick;
                    if use_assoc {
                        self.proxy.editor_canvas.find.open = false;
                        self.proxy.pretty_canvas.find.open = false;
                        Some((&mut self.proxy.assoc_req_canvas, true))
                    } else if self.proxy.response_view == PayloadViewMode::Pretty {
                        self.proxy.assoc_req_canvas.find.open = false;
                        self.proxy.editor_canvas.find.open = false;
                        Some((&mut self.proxy.pretty_canvas, true))
                    } else if self.proxy.response_view == PayloadViewMode::Raw {
                        self.proxy.assoc_req_canvas.find.open = false;
                        self.proxy.pretty_canvas.find.open = false;
                        Some((&mut self.proxy.editor_canvas, false))
                    } else {
                        None
                    }
                } else {
                    match self.proxy.request_view {
                        ProxyRequestViewMode::Raw => {
                            self.proxy.pretty_canvas.find.open = false;
                            Some((&mut self.proxy.editor_canvas, false))
                        }
                        ProxyRequestViewMode::Pretty => {
                            self.proxy.editor_canvas.find.open = false;
                            Some((&mut self.proxy.pretty_canvas, true))
                        }
                        ProxyRequestViewMode::Hex => None,
                    }
                }
            }
            _ => None,
        }
    }

    /// Opens (or re-focuses) the floating Find / Replace bar in the active editor or HTTP pane.
    pub fn trigger_find_in_active_pane(&mut self, open_replace: bool) {
        let Some((editor, read_only)) = self.active_find_target_mut() else {
            return;
        };
        let was_open = editor.find.open;
        editor.find.open = true;
        if open_replace && !read_only {
            editor.find.replace_open = true;
        } else if read_only {
            editor.find.replace_open = false;
        }
        if !was_open {
            editor.find.pending_open_seed = true;
        }
        if open_replace && !read_only && !editor.find.query.is_empty() && was_open {
            editor.find.pending_focus_replace = true;
            editor.find.pending_focus_find = false;
        } else {
            editor.find.pending_focus_find = true;
            editor.find.pending_focus_replace = false;
        }
        editor.find.pending_reveal_current = true;
    }

    /// Steps to the next (`delta > 0`) or previous (`delta < 0`) in-file match.
    pub fn trigger_find_step_in_active_pane(&mut self, delta: i8) {
        let Some((editor, _)) = self.active_find_target_mut() else {
            return;
        };
        if !editor.find.open && editor.find.query.is_empty() {
            return;
        }
        editor.find.open = true;
        editor.find.pending_step = delta;
    }

    /// Opens the sidebar `Search` tab (`Mod+Shift+F` / `Mod+Shift+H`), expanding the sidebar if
    /// collapsed and seeding the search input from any single-line editor selection.
    pub fn open_global_search(&mut self, open_replace: bool) {
        let seed = self.active_editor_selection_seed();
        self.sidebar_visible = true;
        self.sidebar_mode = SidebarMode::Search;
        if open_replace {
            self.global_search.replace_open = true;
        }
        if let Some(sel) = seed
            && !sel.trim().is_empty()
        {
            let changed = self.global_search.query != sel;
            self.global_search.query = sel;
            if changed {
                self.schedule_global_search(true);
            }
        }
        if open_replace && !self.global_search.query.is_empty() {
            self.global_search.pending_focus_replace = true;
            self.global_search.pending_focus_query = false;
        } else {
            self.global_search.pending_focus_query = true;
            self.global_search.pending_focus_replace = false;
        }
    }

    /// Cancels any active background workspace search.
    pub fn cancel_global_search(&mut self) {
        if let Some(cancel) = self.global_search.cancel_flag.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.global_search.debounce_deadline = None;
        self.global_search.running = false;
    }

    /// Clears global search query, results, and errors.
    pub fn clear_global_search(&mut self) {
        self.cancel_global_search();
        self.global_search.query.clear();
        self.global_search.clear_hits();
    }

    /// Schedules a debounced (or immediate) workspace search.
    pub fn schedule_global_search(&mut self, immediate: bool) {
        if self.global_search.query.is_empty() {
            self.cancel_global_search();
            self.global_search.clear_hits();
            return;
        }
        if immediate {
            self.start_global_search();
        } else {
            if let Some(cancel) = self.global_search.cancel_flag.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            self.global_search.debounce_deadline =
                Some(Instant::now() + Duration::from_millis(120));
        }
    }

    /// Collects current in-memory dirty buffers across open file tabs & Repeater `.http` tabs
    /// so workspace search overlays unsaved edits accurately.
    fn collect_dirty_search_buffers(&self) -> HashMap<PathBuf, String> {
        let mut map = HashMap::new();
        for file in self.files.values() {
            if file.dirty && !file.load_failed {
                map.insert(file.path.clone(), file.content.clone());
            }
        }
        for rep in self.repeaters.values() {
            if rep.dirty
                && let Some(path) = rep.path.as_ref()
            {
                map.insert(path.clone(), rep.raw_editor.clone());
            }
        }
        map
    }

    /// Immediately launches a non-blocking streaming workspace search on the background pool.
    pub fn start_global_search(&mut self) {
        self.cancel_global_search();
        let Some(ws_root) = self.workspace.as_ref().map(|ws| ws.root.clone()) else {
            self.global_search.clear_hits();
            self.global_search.error = Some("请先打开工作区目录".to_owned());
            return;
        };
        if self.global_search.query.is_empty() {
            self.global_search.clear_hits();
            return;
        }

        let next_id = self.global_search.active_search_id.saturating_add(1);
        self.global_search.active_search_id = next_id;
        self.global_search.clear_hits();
        self.global_search.running = true;

        let query = SearchQuery {
            pattern: self.global_search.query.clone(),
            case_sensitive: self.global_search.case_sensitive,
            whole_word: self.global_search.whole_word,
            is_regex: self.global_search.regex,
            include_globs: self.global_search.include_glob.clone(),
            exclude_globs: self.global_search.exclude_glob.clone(),
            include_ignored: self.global_search.include_ignored,
        };
        let scope = self.global_search.scope;

        // Instant in-memory Proxy intercept queue scan (zero cross-thread payload cloning).
        if scope.includes_proxy()
            && let Ok(matcher) = CompiledMatcher::compile(&query)
        {
            for item in &self.proxy.queue {
                let is_resp =
                    matches!(item.direction, floatsuite_proxy::InterceptDirection::Response);
                let target_label = format!(
                    "{}://{}:{}{}",
                    item.target.scheme,
                    item.target.host,
                    item.target.port,
                    if is_resp { " [Res]" } else { " [Req]" }
                );
                let matched = extract_first_snippet(&target_label, &matcher)
                    .or_else(|| extract_first_snippet(&item.head_text, &matcher))
                    .or_else(|| match &item.body {
                        RequestBody::Utf8(s) => extract_first_snippet(s, &matcher),
                        _ => None,
                    });
                if let Some((_, preview, highlight)) = matched {
                    self.global_search.proxy_hits.push(ProxySearchHit {
                        id: item.id,
                        is_response: is_resp,
                        target_label,
                        preview,
                        highlight,
                    });
                    if self.global_search.proxy_hits.len() >= 100 {
                        break;
                    }
                }
            }
        }

        let search_files = scope.includes_files();
        let search_history = scope.includes_history();
        let search_data = scope.includes_data();
        let search_plugins = scope.includes_plugins();

        if !search_files && !search_history && !search_data && !search_plugins {
            if let Err(err) = CompiledMatcher::compile(&query) {
                self.global_search.error = Some(err);
            }
            self.global_search.running = false;
            return;
        }

        let dirty = if search_files {
            self.collect_dirty_search_buffers()
        } else {
            HashMap::new()
        };
        let global_root = (search_files && self.global_search.include_global)
            .then(|| self.global_dir.root.clone());
        let data_dir = search_data
            .then(|| self.workspace.as_ref().map(|ws| ws.data_dir()))
            .flatten();
        let cancel = self.backend.start_workspace_search(
            next_id,
            ws_root,
            global_root,
            data_dir,
            query,
            dirty,
            search_files,
            search_history,
            search_data,
            search_plugins,
        );
        self.global_search.cancel_flag = Some(cancel);
    }

    /// Jumps from a History global search hit straight to `history.flow`, selects the row
    /// (clearing conflicting active History filters if the row is hidden), and seeds the
    /// Request/Response Find bar so the matched span highlights immediately.
    pub fn jump_to_history_search_hit(&mut self, hit: &HistorySearchHit) {
        self.open_history_tab();
        if self.history.filter != HistoryFilter::default()
            && self.history.row_index_for_id(hit.id).is_none()
        {
            self.history.filter = HistoryFilter::default();
            self.history.method_filter = "ALL".to_owned();
            self.history.status_filter = "ALL".to_owned();
            self.active_history_req_id = self.backend.query_history(self.history.filter.clone());
            self.status_message = Some("已清除冲突的 History 过滤条件以定位匹配记录".to_owned());
        }
        self.select_history_row(hit.id);
        let q = self.global_search.query.clone();
        if !q.is_empty() {
            let target_find = match hit.section {
                HistorySearchSection::Response => &mut self.history.resp_canvas.find,
                HistorySearchSection::Meta | HistorySearchSection::Request => {
                    &mut self.history.req_canvas.find
                }
            };
            target_find.open = true;
            target_find.replace_open = false;
            target_find.query = q;
            target_find.case_sensitive = self.global_search.case_sensitive;
            target_find.whole_word = self.global_search.whole_word;
            target_find.regex = self.global_search.regex;
            target_find.cache_valid = false;
        }
    }

    /// Jumps from a Proxy global search hit straight to `stream.proxy`, selects the intercepted
    /// item, and seeds its Find bar.
    pub fn jump_to_proxy_search_hit(&mut self, hit: &ProxySearchHit) {
        self.open_proxy_tab();
        self.select_intercept(hit.id);
        let q = self.global_search.query.clone();
        if !q.is_empty() {
            let f = &mut self.proxy.editor_canvas.find;
            f.open = true;
            f.replace_open = false;
            f.query = q;
            f.case_sensitive = self.global_search.case_sensitive;
            f.whole_word = self.global_search.whole_word;
            f.regex = self.global_search.regex;
            f.cache_valid = false;
        }
    }

    /// Jumps from a SQLite global search hit straight to the SQLite viewer tab, selects
    /// the matched table, and filters it by the search query (using the matched literal snippet
    /// when regex mode is active because SQLite table filtering uses literal `LIKE`).
    pub fn jump_to_sqlite_search_hit(&mut self, hit: &SqliteSearchHit) {
        self.open_database_tab(hit.db_path.clone());
        let Some(TabKind::Database(db_id)) = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
        else {
            return;
        };
        let literal_seed = if self.global_search.regex {
            let s = snap_char_boundary(&hit.preview, hit.highlight.start);
            let e = snap_char_boundary(&hit.preview, hit.highlight.end);
            if e > s {
                hit.preview[s..e].to_owned()
            } else {
                let fallback: String = hit.preview.trim().chars().take(64).collect();
                fallback
            }
        } else {
            self.global_search.query.clone()
        };
        if let Some(db) = self.databases.get_mut(&db_id) {
            db.selected_table = Some(hit.table.clone());
            db.search_input = literal_seed;
            db.page_offset = 0;
            db.selected_row = None;
        }
        self.query_database_tab_page(db_id);
    }

    /// Jumps from a Plugin global search hit to the plugin page, optional `onEvent`, History row,
    /// or workspace file.
    pub fn jump_to_plugin_search_hit(&mut self, hit: &PluginSearchHit) {
        if let Some(hid) = hit.history_id {
            self.open_history_tab();
            self.select_history_row(hid);
            return;
        }
        if let Some(rel) = hit.file_path.as_deref()
            && let Some(ws) = &self.workspace
            && let Ok(full) = resolve_safe_workspace_file(&ws.root, rel)
        {
            self.open_path(full);
            return;
        }
        if let Some(bundle) = hit.bundle_dir.clone() {
            self.open_plugin_bundle_tab(bundle);
        } else {
            self.plugins.selected_id = Some(hit.plugin_id.clone());
            self.open_plugins_tab();
        }
        if let Some(event_id) = hit.event_id.as_deref() {
            self.dispatch_plugin_page_event(&hit.plugin_id, event_id, hit.payload.clone());
        }
    }

    /// Returns whether `path` is eligible for Global Replace (blocks global `~/.floatsuite/*`,
    /// workspace protected paths, `.git`, `.floatsuite/{config,chat,AGENTS.md,stream.proxy,ca,*.db,history.flow*}`,
    /// symlinks, and symlink-escaping ancestors).
    fn is_global_replace_allowed_path(&self, path: &Path) -> bool {
        let Some(ws) = &self.workspace else {
            return false;
        };
        if self.is_global_path(path) || is_path_symlink(path) || ws.is_protected_path(path) {
            return false;
        }
        let Ok(canon_ws) = fs::canonicalize(&ws.root) else {
            return false;
        };
        let canon_global = fs::canonicalize(self.global_dir.root()).ok();
        let rel = match path.strip_prefix(&ws.root) {
            Ok(r) => r,
            Err(_) => return false,
        };
        // Reject any symlink along the path from workspace root down to `path`.
        let mut walk = ws.root.clone();
        for comp in rel.components() {
            walk.push(comp);
            if is_path_symlink(&walk) {
                return false;
            }
        }
        if let Ok(canon_target) = fs::canonicalize(path) {
            if !canon_target.starts_with(&canon_ws) {
                return false;
            }
            if canon_global
                .as_deref()
                .is_some_and(|g| canon_target.starts_with(g))
            {
                return false;
            }
        }
        let mut comps = rel.components();
        if let Some(std::path::Component::Normal(first)) = comps.next() {
            let f = first.to_string_lossy().to_ascii_lowercase();
            if f == ".git" {
                return false;
            }
            if f == ".floatsuite" {
                let Some(std::path::Component::Normal(second)) = comps.next() else {
                    return false;
                };
                let s = second.to_string_lossy().to_ascii_lowercase();
                if s.starts_with("history.flow")
                    || s.starts_with("history.db")
                    || s == "session.json"
                    || s == "agents.md"
                    || s == "stream.proxy"
                    || s == "config"
                    || s == "chat"
                    || s == "ca"
                {
                    return false;
                }
            }
        }
        true
    }

    /// Executes Global Replace across all currently matched workspace files: skips global,
    /// protected, and symlink files; updates open File and Repeater tabs in-memory (preserving
    /// dirty state until per-file disk write confirms success); and dispatches non-open files to
    /// the background pool for atomic disk replacement.
    pub fn execute_global_replace(&mut self) {
        if self.global_search.query.is_empty() || self.global_search.results.is_empty() {
            return;
        }
        let query = SearchQuery {
            pattern: self.global_search.query.clone(),
            case_sensitive: self.global_search.case_sensitive,
            whole_word: self.global_search.whole_word,
            is_regex: self.global_search.regex,
            include_globs: self.global_search.include_glob.clone(),
            exclude_globs: self.global_search.exclude_glob.clone(),
            include_ignored: self.global_search.include_ignored,
        };
        let matcher = match CompiledMatcher::compile(&query) {
            Ok(m) => m,
            Err(err) => {
                self.global_search.error = Some(err);
                return;
            }
        };
        let replacement = self.global_search.replace.clone();
        let mut matched_paths: Vec<PathBuf> = Vec::new();
        let mut skipped_protected = 0usize;
        for r in &self.global_search.results {
            if self.is_global_replace_allowed_path(&r.path) {
                matched_paths.push(r.path.clone());
            } else {
                skipped_protected += 1;
            }
        }
        if matched_paths.is_empty() {
            if skipped_protected > 0 {
                self.status_message = Some(format!(
                    "已跳过 {skipped_protected} 个全局/受保护/符号链接文件，无可执行替换的目标"
                ));
            }
            return;
        }

        let mut open_paths_handled: HashSet<PathBuf> = HashSet::new();
        let mut open_files_changed = 0usize;
        let mut open_replacements = 0usize;
        let mut dirty_tabs_to_mark: Vec<(u64, bool)> = Vec::new();
        let mut clean_open_to_disk: Vec<PathBuf> = Vec::new();

        for (&tab_id, file) in &mut self.files {
            if !matched_paths.contains(&file.path) || file.load_failed {
                continue;
            }
            let (updated, count) = matcher.replace_all(&file.content, &replacement);
            open_paths_handled.insert(file.path.clone());
            if count == 0 {
                continue;
            }
            if file.undo_stack.len() >= 200 {
                file.undo_stack.remove(0);
            }
            file.undo_stack.push(EditorSnapshot {
                content: file.content.clone(),
                cursor: file.cursor,
                anchor: file.anchor,
            });
            file.redo_stack.clear();
            let was_dirty = file.dirty;
            file.content = updated;
            file.bump_content_rev();
            file.clamp_offsets();
            file.find.cache_valid = false;
            open_files_changed += 1;
            open_replacements += count;
            file.dirty = file.content != file.saved_content;
            dirty_tabs_to_mark.push((tab_id, file.dirty));
            if !was_dirty {
                // Dispatch disk write, keeping the tab dirty until `WorkspaceReplaceDone`
                // confirms per-file success (prevents silent data loss on write failure).
                clean_open_to_disk.push(file.path.clone());
                self.pending_replace_clean_tabs
                    .push((tab_id, file.path.clone(), file.content_rev));
            }
        }

        // Also handle open Repeater `.http` tabs in-memory so disk replacement never races or
        // clobbers open/dirty Repeater edits.
        for (&tab_id, rep) in &mut self.repeaters {
            let Some(path) = rep.path.clone() else {
                continue;
            };
            if !matched_paths.contains(&path) || rep.parse_failed {
                continue;
            }
            open_paths_handled.insert(path);
            let count = if rep.is_inline_editable() {
                let (updated, n) = matcher.replace_all(&rep.raw_editor, &replacement);
                if n > 0 {
                    rep.raw_editor = updated;
                    let (h, b) = split_head_and_body_str(&rep.raw_editor);
                    rep.head_text = h;
                    rep.body = RequestBody::Utf8(b);
                }
                n
            } else {
                let (updated, n) = matcher.replace_all(&rep.head_text, &replacement);
                if n > 0 {
                    rep.head_text = updated;
                    rep.raw_editor = rep.head_text.clone();
                }
                n
            };
            if count > 0 {
                rep.req_canvas.find.cache_valid = false;
                rep.dirty = rep.compute_dirty();
                dirty_tabs_to_mark.push((tab_id, rep.dirty));
                open_files_changed += 1;
                open_replacements += count;
            }
        }

        for (tab_id, dirty) in dirty_tabs_to_mark {
            self.set_tab_dirty(tab_id, dirty);
        }

        let mut disk_paths: Vec<PathBuf> = matched_paths
            .into_iter()
            .filter(|p| !open_paths_handled.contains(p))
            .collect();
        disk_paths.extend(clean_open_to_disk);

        if open_replacements > 0 || skipped_protected > 0 {
            let skip_note = if skipped_protected > 0 {
                format!("（已跳过 {skipped_protected} 个受保护/全局/软链文件）")
            } else {
                String::new()
            };
            if open_replacements > 0 {
                self.status_message = Some(format!(
                    "已在 {open_files_changed} 个已打开标签页中替换 {open_replacements} 处{skip_note}"
                ));
            } else if disk_paths.is_empty() {
                self.status_message = Some(format!(
                    "已跳过 {skipped_protected} 个受保护/全局/软链文件"
                ));
            }
        }

        if disk_paths.is_empty() {
            self.start_global_search();
        } else {
            self.backend
                .replace_workspace_files(disk_paths, query, replacement);
        }
    }

    /// Opens `path` (reusing an open tab when present), switches `.md`/`.toml` dual-mode tabs to
    /// Source mode when needed, jumps to `line_0`, selects `byte_range` (if any), centers scroll,
    /// and focuses the editor.
    pub fn open_file_at_range(
        &mut self,
        path: PathBuf,
        line_0: usize,
        byte_range: Option<std::ops::Range<usize>>,
    ) {
        let is_http = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
        if is_http {
            self.open_repeater_file(path);
            if let Some(TabKind::Repeater(rid)) = self
                .active_tab_id
                .and_then(|id| self.tabs.iter().find(|t| t.id == id))
                .map(|t| t.kind)
                && let Some(rep) = self.repeaters.get_mut(&rid)
            {
                let (anchor, cursor) =
                    resolve_range_in_text(&rep.raw_editor, line_0, None, byte_range);
                rep.req_canvas.anchor = anchor;
                rep.req_canvas.cursor = cursor;
                rep.req_canvas.preferred_col = None;
                rep.req_canvas.pending_center_caret = true;
                rep.req_canvas.pending_focus_editor = true;
            }
            return;
        }

        self.open_file_tab(path);
        if let Some(TabKind::File(fid)) = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
            && let Some(file) = self.files.get_mut(&fid)
        {
            if file.is_markdown() && file.md_mode == MarkdownViewMode::Preview {
                file.md_mode = MarkdownViewMode::Source;
            }
            if file.uses_visual_toml_editor() && file.toml_mode == TomlEditMode::Visual {
                file.toml_mode = TomlEditMode::Source;
            }
            let (anchor, cursor) =
                resolve_range_in_text(&file.content, line_0, None, byte_range);
            file.anchor = anchor;
            file.cursor = cursor;
            file.preferred_col = None;
            file.pending_center_caret = true;
            file.pending_focus_editor = true;
        }
    }

    /// Opens `path` and jumps to 0-based `(line_0, col_0)` (used by Quick Open `file:line:col`).
    pub fn open_file_at_line_col(&mut self, path: PathBuf, line_0: usize, col_0: Option<usize>) {
        let is_http = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("http"));
        if is_http {
            self.open_repeater_file(path);
            if let Some(TabKind::Repeater(rid)) = self
                .active_tab_id
                .and_then(|id| self.tabs.iter().find(|t| t.id == id))
                .map(|t| t.kind)
                && let Some(rep) = self.repeaters.get_mut(&rid)
            {
                let (anchor, cursor) = resolve_range_in_text(&rep.raw_editor, line_0, col_0, None);
                rep.req_canvas.anchor = anchor;
                rep.req_canvas.cursor = cursor;
                rep.req_canvas.preferred_col = None;
                rep.req_canvas.pending_center_caret = true;
                rep.req_canvas.pending_focus_editor = true;
            }
            return;
        }

        self.open_file_tab(path);
        if let Some(TabKind::File(fid)) = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)
            && let Some(file) = self.files.get_mut(&fid)
        {
            if file.is_markdown() && file.md_mode == MarkdownViewMode::Preview {
                file.md_mode = MarkdownViewMode::Source;
            }
            if file.uses_visual_toml_editor() && file.toml_mode == TomlEditMode::Visual {
                file.toml_mode = TomlEditMode::Source;
            }
            let (anchor, cursor) = resolve_range_in_text(&file.content, line_0, col_0, None);
            file.anchor = anchor;
            file.cursor = cursor;
            file.preferred_col = None;
            file.pending_center_caret = true;
            file.pending_focus_editor = true;
        }
    }

    /// Opens Quick Open (`Mod+P`), assembling workspace files, global config/doc files, built-in
    /// modules, enabled plugin pages, and loaded SQLite tables with zero disk IO.
    pub fn open_quick_open(&mut self) {
        self.goto_line.open = false;
        let mut paths = Vec::new();
        let mut entries = Vec::new();
        let root = self.workspace.as_ref().map(|ws| ws.root.clone());

        // 1. Built-in workbench modules
        entries.push(QuickOpenEntry {
            target: QuickOpenTarget::Module(QuickOpenModule::Proxy),
            match_key: "stream.proxy proxy 代理 拦截 intercept".to_owned(),
            title: "stream.proxy".to_owned(),
            subtitle: "Proxy 拦截队列与代理设置".to_owned(),
            badge: Some("模块"),
            priority_boost: 35,
        });
        entries.push(QuickOpenEntry {
            target: QuickOpenTarget::Module(QuickOpenModule::History),
            match_key: "history.flow history 抓包 历史 流量".to_owned(),
            title: "history.flow".to_owned(),
            subtitle: "History 抓包历史记录".to_owned(),
            badge: Some("模块"),
            priority_boost: 35,
        });
        entries.push(QuickOpenEntry {
            target: QuickOpenTarget::Module(QuickOpenModule::Plugins),
            match_key: "plugins 插件 管理 列表".to_owned(),
            title: "Plugins".to_owned(),
            subtitle: "插件管理与日志".to_owned(),
            badge: Some("模块"),
            priority_boost: 25,
        });
        entries.push(QuickOpenEntry {
            target: QuickOpenTarget::Module(QuickOpenModule::Settings),
            match_key: "settings 设置 配置 preferences".to_owned(),
            title: "Settings".to_owned(),
            subtitle: "FloatSuite 全局设置".to_owned(),
            badge: Some("模块"),
            priority_boost: 25,
        });

        // 2. Loaded plugin pages (`.plugin/` bundles)
        for p in &self.plugins.list {
            if let Some(bundle) = &p.bundle_dir {
                entries.push(QuickOpenEntry {
                    target: QuickOpenTarget::PluginBundle(bundle.clone()),
                    match_key: format!("{} {} plugin 插件", p.manifest.name, p.manifest.id),
                    title: p.manifest.name.clone(),
                    subtitle: format!("插件页面 · {}", p.manifest.id),
                    badge: Some("插件"),
                    priority_boost: 20,
                });
            }
        }

        // 3. Loaded SQLite tables (from already-opened database tabs — zero extra IO)
        for db in self.databases.values() {
            if let Some(schema) = &db.schema {
                for table in &schema.tables {
                    entries.push(QuickOpenEntry {
                        target: QuickOpenTarget::DatabaseTable {
                            db_path: db.path.clone(),
                            table: table.name.clone(),
                        },
                        match_key: format!("{} sqlite table 表 {}", table.name, file_label(&db.path)),
                        title: table.name.clone(),
                        subtitle: format!("数据表 · {}", file_label(&db.path)),
                        badge: Some("数据表"),
                        priority_boost: 15,
                    });
                }
            }
        }

        // 4. Workspace files (`.floatsuite/` + project root)
        let mut collect = |nodes: &[FileTreeNode]| {
            fn walk(nodes: &[FileTreeNode], root: Option<&Path>, out: &mut Vec<(PathBuf, String)>) {
                for node in nodes {
                    if node.is_dir {
                        walk(&node.children, root, out);
                    } else {
                        let rel = root
                            .and_then(|r| node.path.strip_prefix(r).ok())
                            .unwrap_or(&node.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        out.push((node.path.clone(), rel));
                    }
                }
            }
            walk(nodes, root.as_deref(), &mut paths);
        };
        collect(&self.file_tree);
        collect(&self.floatsuite_tree);
        paths.sort_by(|a, b| a.1.cmp(&b.1));
        paths.dedup_by(|a, b| a.0 == b.0);

        for (full, rel) in &paths {
            let title = file_label(full);
            let subtitle = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("").to_owned();
            entries.push(QuickOpenEntry {
                target: QuickOpenTarget::File(full.clone()),
                match_key: rel.clone(),
                title,
                subtitle,
                badge: None,
                priority_boost: 0,
            });
        }

        // 5. Global `~/.floatsuite` files (`AGENTS.md`, `config/*.toml`, `docs/PLUGIN_SDK.md`, etc.)
        let global_root = self.global_dir.root.clone();
        let mut global_paths = Vec::new();
        fn walk_global(nodes: &[FileTreeNode], root: &Path, out: &mut Vec<(PathBuf, String)>) {
            for node in nodes {
                if node.is_dir {
                    walk_global(&node.children, root, out);
                } else {
                    let rel = node
                        .path
                        .strip_prefix(root)
                        .unwrap_or(&node.path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((node.path.clone(), format!("~/.floatsuite/{rel}")));
                }
            }
        }
        walk_global(&self.global_tree, &global_root, &mut global_paths);
        for (full, display) in global_paths {
            let title = file_label(&full);
            let subtitle = display
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or("~/.floatsuite")
                .to_owned();
            entries.push(QuickOpenEntry {
                target: QuickOpenTarget::File(full),
                match_key: display,
                title,
                subtitle,
                badge: Some("全局"),
                priority_boost: -5,
            });
        }

        self.quick_open.open = true;
        self.quick_open.query.clear();
        self.quick_open.selected = 0;
        self.quick_open.cached_paths = paths;
        self.quick_open.entries = entries;
        self.quick_open.pending_focus = true;
    }

    /// Activates the chosen Quick Open entry (file, module, plugin page, or SQLite table).
    pub fn open_quick_open_target(
        &mut self,
        target: QuickOpenTarget,
        jump_line_1: Option<usize>,
        jump_col_1: Option<usize>,
    ) {
        match target {
            QuickOpenTarget::File(path) => {
                if let Some(line_1) = jump_line_1 {
                    let line_0 = line_1.saturating_sub(1);
                    let col_0 = jump_col_1.map(|c| c.saturating_sub(1));
                    self.open_file_at_line_col(path, line_0, col_0);
                } else {
                    self.open_path(path);
                }
            }
            QuickOpenTarget::Module(module) => match module {
                QuickOpenModule::Proxy => self.open_proxy_tab(),
                QuickOpenModule::History => self.open_history_tab(),
                QuickOpenModule::Plugins => self.open_plugins_tab(),
                QuickOpenModule::Settings => self.open_settings_tab(SettingsSection::Workbench),
            },
            QuickOpenTarget::PluginBundle(bundle) => {
                self.open_plugin_bundle_tab(bundle);
            }
            QuickOpenTarget::DatabaseTable { db_path, table } => {
                self.open_database_tab(db_path);
                if let Some(TabKind::Database(db_id)) = self
                    .active_tab_id
                    .and_then(|id| self.tabs.iter().find(|t| t.id == id))
                    .map(|t| t.kind)
                {
                    if let Some(db) = self.databases.get_mut(&db_id) {
                        db.selected_table = Some(table);
                        db.page_offset = 0;
                        db.selected_row = None;
                    }
                    self.query_database_tab_page(db_id);
                }
            }
        }
    }

    /// Closes Quick Open (`Mod+P`).
    pub fn close_quick_open(&mut self) {
        self.quick_open.open = false;
        self.quick_open.pending_focus = false;
    }

    /// Opens Go to Line (`Ctrl+G`) for the active editor, saving its origin scroll/caret for `Esc`.
    pub fn open_goto_line(&mut self) {
        self.quick_open.open = false;
        let Some((scroll_y, cursor, anchor, total_lines)) = self.active_goto_snapshot() else {
            return;
        };
        self.goto_line = GoToLineState {
            open: true,
            input: String::new(),
            origin_scroll_y: Some(scroll_y),
            origin_cursor: Some(cursor),
            origin_anchor: Some(anchor),
            total_lines,
            pending_focus: true,
        };
    }

    fn active_goto_snapshot(&mut self) -> Option<(f32, usize, usize, usize)> {
        let kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind)?;
        match kind {
            TabKind::File(fid) => {
                let f = self.files.get_mut(&fid)?;
                if f.load_failed {
                    return None;
                }
                if f.is_markdown() && f.md_mode == MarkdownViewMode::Preview {
                    f.md_mode = MarkdownViewMode::Source;
                }
                if f.uses_visual_toml_editor() && f.toml_mode == TomlEditMode::Visual {
                    f.toml_mode = TomlEditMode::Source;
                }
                let lines = f.content.bytes().filter(|&b| b == b'\n').count() + 1;
                Some((f.scroll_y, f.cursor, f.anchor, lines))
            }
            TabKind::Repeater(rid) => {
                let r = self.repeaters.get(&rid)?;
                let use_resp = r.view_mode != PayloadViewMode::Render
                    && !r.resp_view_text.is_empty()
                    && r.resp_canvas.last_focus_tick > r.req_canvas.last_focus_tick;
                if use_resp {
                    let lines = r.resp_view_text.bytes().filter(|&b| b == b'\n').count() + 1;
                    Some((r.resp_canvas.scroll_y, r.resp_canvas.cursor, r.resp_canvas.anchor, lines))
                } else {
                    let lines = r.raw_editor.bytes().filter(|&b| b == b'\n').count() + 1;
                    Some((r.req_canvas.scroll_y, r.req_canvas.cursor, r.req_canvas.anchor, lines))
                }
            }
            TabKind::History => {
                let use_resp = self.history.resp_view != PayloadViewMode::Render
                    && !self.history.resp_inspector_text.is_empty()
                    && self.history.resp_canvas.last_focus_tick
                        >= self.history.req_canvas.last_focus_tick;
                if use_resp {
                    let lines = self
                        .history
                        .resp_inspector_text
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count()
                        + 1;
                    Some((
                        self.history.resp_canvas.scroll_y,
                        self.history.resp_canvas.cursor,
                        self.history.resp_canvas.anchor,
                        lines,
                    ))
                } else if !self.history.req_inspector_text.is_empty() {
                    let lines = self
                        .history
                        .req_inspector_text
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count()
                        + 1;
                    Some((
                        self.history.req_canvas.scroll_y,
                        self.history.req_canvas.cursor,
                        self.history.req_canvas.anchor,
                        lines,
                    ))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Live-scrolls the active editor to preview the parsed Go-to-Line target while typing.
    pub fn preview_goto_line(&mut self) {
        if !self.goto_line.open {
            return;
        }
        let Some((signed_line, col_1)) = parse_goto_target(&self.goto_line.input) else {
            if let Some(orig_y) = self.goto_line.origin_scroll_y
                && let Some((editor, _)) = self.active_find_target_mut()
            {
                editor.scroll_y = orig_y;
            }
            return;
        };
        let total = self.goto_line.total_lines.max(1);
        let line_0 = resolve_goto_line(signed_line, total);
        let col_0 = col_1.map(|c| c.saturating_sub(1));
        self.apply_goto_to_active_editor(line_0, col_0, false);
    }

    /// Commits the parsed Go-to-Line target, focuses the editor, and closes the overlay.
    pub fn commit_goto_line(&mut self) {
        if let Some((signed_line, col_1)) = parse_goto_target(&self.goto_line.input) {
            let total = self.goto_line.total_lines.max(1);
            let line_0 = resolve_goto_line(signed_line, total);
            let col_0 = col_1.map(|c| c.saturating_sub(1));
            self.apply_goto_to_active_editor(line_0, col_0, true);
        }
        self.goto_line.open = false;
        self.goto_line.pending_focus = false;
        if let Some((editor, _)) = self.active_find_target_mut() {
            editor.pending_focus_editor = true;
        }
    }

    /// Cancels Go to Line (`Esc`), restoring the original scroll offset and caret position.
    pub fn cancel_goto_line(&mut self) {
        let orig_y = self.goto_line.origin_scroll_y.take();
        let orig_cursor = self.goto_line.origin_cursor.take();
        let orig_anchor = self.goto_line.origin_anchor.take();
        self.goto_line.open = false;
        self.goto_line.pending_focus = false;
        if let Some((editor, _)) = self.active_find_target_mut() {
            if let Some(y) = orig_y {
                editor.scroll_y = y;
            }
            if let Some(c) = orig_cursor {
                editor.cursor = c;
            }
            if let Some(a) = orig_anchor {
                editor.anchor = a;
            }
            editor.pending_center_caret = false;
            editor.pending_scroll_to_caret = false;
            editor.pending_focus_editor = true;
        }
    }

    fn apply_goto_to_active_editor(&mut self, line_0: usize, col_0: Option<usize>, commit: bool) {
        let kind = self
            .active_tab_id
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
            .map(|t| t.kind);
        let Some(kind) = kind else {
            return;
        };
        let apply = |editor: &mut FileTabState, text: &str| {
            let (anchor, cursor) = resolve_range_in_text(text, line_0, col_0, None);
            if commit {
                editor.anchor = anchor;
                editor.cursor = cursor;
                editor.preferred_col = None;
                editor.pending_center_caret = true;
                editor.pending_focus_editor = true;
            } else {
                // Live scroll preview (~1/3 viewport from top using line_h = 20.0)
                let line_h = editor.last_metrics.1.max(18.0);
                let target_y = (10.0 + (line_0 as f32) * line_h - 140.0).max(0.0);
                editor.scroll_y = target_y;
            }
        };
        match kind {
            TabKind::File(fid) => {
                if let Some(file) = self.files.get_mut(&fid) {
                    let (anchor, cursor) = resolve_range_in_text(&file.content, line_0, col_0, None);
                    if commit {
                        file.anchor = anchor;
                        file.cursor = cursor;
                        file.preferred_col = None;
                        file.pending_center_caret = true;
                        file.pending_focus_editor = true;
                    } else {
                        let line_h = file.last_metrics.1.max(18.0);
                        file.scroll_y = (10.0 + (line_0 as f32) * line_h - 140.0).max(0.0);
                    }
                }
            }
            TabKind::Repeater(rid) => {
                if let Some(rep) = self.repeaters.get_mut(&rid) {
                    let use_resp = rep.view_mode != PayloadViewMode::Render
                        && !rep.resp_view_text.is_empty()
                        && rep.resp_canvas.last_focus_tick > rep.req_canvas.last_focus_tick;
                    if use_resp {
                        apply(&mut rep.resp_canvas, &rep.resp_view_text);
                    } else {
                        apply(&mut rep.req_canvas, &rep.raw_editor);
                    }
                }
            }
            TabKind::History => {
                let use_resp = self.history.resp_view != PayloadViewMode::Render
                    && !self.history.resp_inspector_text.is_empty()
                    && self.history.resp_canvas.last_focus_tick
                        >= self.history.req_canvas.last_focus_tick;
                if use_resp {
                    apply(&mut self.history.resp_canvas, &self.history.resp_inspector_text);
                } else {
                    apply(&mut self.history.req_canvas, &self.history.req_inspector_text);
                }
            }
            _ => {}
        }
    }

    /// Handles global `Cmd` actions dispatched by shortcuts, menus, or buttons.
    pub fn handle_command(&mut self, cmd: Cmd, ui: &mut Ui<'_>) {
        if let Some(idx) = cmd.focus_tab_index() {
            self.focus_tab_number(idx);
            return;
        }
        match cmd {
            Cmd::ToggleSidebar => self.sidebar_visible = !self.sidebar_visible,
            Cmd::ShowSidebarFiles => {
                self.sidebar_visible = true;
                self.sidebar_mode = SidebarMode::Files;
            }
            Cmd::ShowSidebarSearch => {
                self.open_global_search(false);
            }
            Cmd::FindInFile => self.trigger_find_in_active_pane(false),
            Cmd::ReplaceInFile => self.trigger_find_in_active_pane(true),
            Cmd::FindNext => self.trigger_find_step_in_active_pane(1),
            Cmd::FindPrev => self.trigger_find_step_in_active_pane(-1),
            Cmd::FindInFiles => self.open_global_search(false),
            Cmd::ReplaceInFiles => self.open_global_search(true),
            Cmd::QuickOpen => self.open_quick_open(),
            Cmd::GoToLine => self.open_goto_line(),
            Cmd::ToggleBottomTerminal => self.toggle_bottom_terminal(),
            Cmd::ToggleAiPanel => self.toggle_ai_panel(),
            Cmd::OpenSettings => self.open_settings_tab(self.settings_section),
            Cmd::OpenReleaseNotes => self.open_release_notes_tab(),
            Cmd::SaveActiveTab => self.save_active_tab(),
            Cmd::CloseActiveTab => {
                if let Some(id) = self.active_tab_id {
                    self.request_close_tab(id);
                }
            }
            Cmd::NextTab => self.activate_next_tab(),
            Cmd::PrevTab => self.activate_prev_tab(),
            Cmd::FocusTab1
            | Cmd::FocusTab2
            | Cmd::FocusTab3
            | Cmd::FocusTab4
            | Cmd::FocusTab5
            | Cmd::FocusTab6
            | Cmd::FocusTab7
            | Cmd::FocusTab8
            | Cmd::FocusTab9 => {}
            Cmd::SendRepeater => self.send_active_repeater(),
            Cmd::ToggleIntercept => self.toggle_intercept(),
            Cmd::OpenFolder => {
                self.show_file_dialog(
                    ui,
                    DialogPurpose::OpenFolder,
                    cpui::FileDialog::open_folder().title("打开目录"),
                );
            }
            Cmd::NewRepeater => self.new_repeater_tab(),
            Cmd::NewTerminal => self.open_terminal_tab(),
            Cmd::ExportCa => {
                self.pending_ca_export_format = Some(CaExportFormat::Pem);
                self.show_file_dialog(
                    ui,
                    DialogPurpose::ExportCa,
                    cpui::FileDialog::save_file()
                        .title("导出 Root CA 证书 (PEM)")
                        .file_name("floatsuite-ca.crt")
                        .filter("PEM Certificate", &["crt", "pem"]),
                );
            }
        }
    }

    fn flush_pending_history_added(
        &mut self,
        pending: &mut Vec<HistorySummary>,
        needs_filtered_requery: &mut bool,
        needs_plugin_refresh: &mut bool,
    ) {
        if pending.is_empty() {
            return;
        }
        let added_ids: Vec<i64> = pending.iter().map(|s| s.id).collect();
        if let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) {
            self.backend
                .sync_history_ids_to_site(site_dir, added_ids, false);
        }
        let batch_len = pending.len();
        self.history.total_count = self.history.total_count.saturating_add(batch_len);
        if self.history.filter == HistoryFilter::default() {
            let mut batch = std::mem::take(pending);
            batch.reverse();
            if batch.len() > MAX_LIVE_HISTORY_ROWS {
                batch.truncate(MAX_LIVE_HISTORY_ROWS);
            }
            let keep_existing = MAX_LIVE_HISTORY_ROWS.saturating_sub(batch.len());
            if self.history.rows.len() > keep_existing {
                self.history.rows.truncate(keep_existing);
            }
            let old = std::mem::take(&mut self.history.rows);
            batch.reserve(old.len());
            batch.extend(old);
            self.history.rows = batch;
        } else {
            pending.clear();
            *needs_filtered_requery = true;
        }
        if !self.plugins.list.is_empty() {
            *needs_plugin_refresh = true;
        }
    }

    fn sync_live_terminal_titles(&mut self) {
        for term in self.bottom_terminals.iter_mut() {
            term.sync_live_title();
        }
        for tab in &mut self.tabs {
            if let TabKind::Terminal(tid) = tab.kind
                && let Some(term) = self.terminals.get_mut(&tid)
                && term.sync_live_title()
                && !tab.custom_title
            {
                tab.title = term.display_label().to_owned();
            }
        }
    }

    fn process_backend_events(&mut self) {
        self.tick_status_message_timeout();
        self.sync_live_terminal_titles();

        // Flush any previously throttled live History requery / plugin stats refresh once the
        // throttle window has elapsed.
        if self.pending_live_history_requery
            && self
                .last_live_history_requery_at
                .is_none_or(|t| t.elapsed() >= LIVE_HISTORY_THROTTLE)
        {
            self.pending_live_history_requery = false;
            self.last_live_history_requery_at = Some(Instant::now());
            if self.history.filter != HistoryFilter::default() {
                self.active_history_req_id =
                    self.backend.query_history(self.history.filter.clone());
            }
        }
        if self.pending_live_plugin_refresh
            && self
                .last_live_plugin_refresh_at
                .is_none_or(|t| t.elapsed() >= LIVE_HISTORY_THROTTLE)
        {
            self.pending_live_plugin_refresh = false;
            self.last_live_plugin_refresh_at = Some(Instant::now());
            if !self.plugins.list.is_empty() {
                self.plugins.list = self.backend.plugin_manager().list_plugins();
                self.refresh_selected_plugin_logs();
            }
        }

        let events = self.backend.drain_events();
        let mut pending_history_added: Vec<HistorySummary> = Vec::new();
        let mut needs_filtered_requery = false;
        let mut needs_plugin_refresh = false;

        for ev in events {
            if let BackendEvent::Proxy(ProxyEvent::HistoryAdded(summary)) = ev {
                pending_history_added.push(summary);
                continue;
            }
            if !pending_history_added.is_empty() {
                self.flush_pending_history_added(
                    &mut pending_history_added,
                    &mut needs_filtered_requery,
                    &mut needs_plugin_refresh,
                );
            }
            match ev {
                BackendEvent::Proxy(proxy_ev) => self.apply_proxy_event(proxy_ev),
                BackendEvent::HistorySummaries {
                    workspace_gen,
                    request_id,
                    rows,
                } => {
                    if workspace_gen == self.workspace_gen
                        && request_id == self.active_history_req_id
                    {
                        // Keep currently selected inspector's note & tags in sync when a plugin
                        // calls `floatsuite.history.setNote` / `appendNote` / `addTag`.
                        if let Some(detail) = self.history.selected_detail.as_mut() {
                            let editing_this = self
                                .history
                                .pending_note_save
                                .as_ref()
                                .is_some_and(|(pid, _, _)| *pid == detail.summary.id);
                            if let Some(updated) =
                                rows.iter().find(|r| r.id == detail.summary.id)
                            {
                                if !editing_this {
                                    detail.summary.note = updated.note.clone();
                                }
                                detail.summary.tags = updated.tags.clone();
                            }
                        }
                        self.history.rows = rows;
                    }
                }
                BackendEvent::HistoryCount {
                    workspace_gen,
                    count,
                } => {
                    if workspace_gen == self.workspace_gen {
                        self.history.total_count = count;
                    }
                }
                BackendEvent::HistoryDetailLoaded {
                    workspace_gen,
                    id,
                    detail,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    if self.history.selected_id == Some(id) {
                        self.history.selected_url_display = detail
                            .as_ref()
                            .map(|d| format_history_url(&d.summary))
                            .unwrap_or_default();
                        self.history.selected_detail = detail.clone();
                        self.sync_history_inspector();
                    }
                    if self.history.pending_send_repeater_id == Some(id) {
                        self.history.pending_send_repeater_id = None;
                        if let Some(loaded) = detail.as_ref() {
                            self.create_repeater_from_history_detail(loaded);
                        }
                    }
                    if self.history.pending_send_browser_console_id == Some(id) {
                        self.history.pending_send_browser_console_id = None;
                        if let Some(loaded) = detail.as_ref() {
                            self.send_history_detail_to_browser_console(loaded);
                        }
                    }
                    if self
                        .history
                        .pending_forward_downstream
                        .as_ref()
                        .is_some_and(|(hid, _)| *hid == id)
                        && let Some((_, ds_name)) = self.history.pending_forward_downstream.take()
                    {
                        if let Some(loaded) = detail.as_ref() {
                            self.forward_history_detail_to_downstream(loaded, ds_name.as_deref());
                        } else {
                            self.status_message =
                                Some("未找到该流量报文，无法发送到下游".to_owned());
                        }
                    }
                    if self.history.pending_copy_curl_id == Some(id) {
                        self.history.pending_copy_curl_id = None;
                        if let Some(loaded) = detail.as_ref() {
                            self.history.pending_curl_clipboard =
                                Some(build_history_curl(loaded));
                        } else {
                            self.status_message = Some("未找到该流量报文，无法复制 curl".to_owned());
                        }
                    }
                    if self
                        .history
                        .pending_ai_history_action
                        .as_ref()
                        .is_some_and(|(hid, _)| *hid == id)
                        && let Some((_, ai_act)) = self.history.pending_ai_history_action.take()
                    {
                        if let Some(loaded) = detail.as_ref() {
                            self.dispatch_history_ai_action_with_detail(loaded, ai_act);
                        } else {
                            self.status_message = Some("未找到该流量报文，无法发送给 AI".to_owned());
                        }
                    }
                    if self
                        .plugins
                        .pending_history_action
                        .as_ref()
                        .is_some_and(|p| p.history_id == id)
                        && let Some(pending) = self.plugins.pending_history_action.take()
                    {
                        if let Some(loaded) = detail.as_ref() {
                            self.dispatch_history_plugin_action_with_detail(loaded, pending);
                        } else {
                            self.status_message = Some("未找到该流量报文，无法执行插件动作".to_owned());
                        }
                    }
                }
                BackendEvent::HistoryCleared { workspace_gen } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    self.history.rows.clear();
                    self.history.selected_id = None;
                    self.history.selected_ids.clear();
                    self.history.selected_detail = None;
                    self.history.total_count = 0;
                    self.history.clear_preview_cache();
                    self.sync_history_inspector();
                }
                BackendEvent::HistoryError {
                    workspace_gen,
                    error,
                } => {
                    if workspace_gen == self.workspace_gen {
                        self.history.last_error = Some(error);
                    }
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
                                rep.error_is_send = false;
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
                                rep.error_is_send = true;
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
                BackendEvent::DownstreamForwardFinished {
                    downstream_name,
                    target_summary,
                    result,
                } => match result {
                    Ok((status, duration_ms)) => {
                        self.status_message = Some(format!(
                            "已发送到下游「{downstream_name}」· {target_summary} → HTTP {status} ({duration_ms}ms)"
                        ));
                    }
                    Err(err) => {
                        self.status_message = Some(format!(
                            "发送到下游「{downstream_name}」失败：{err}"
                        ));
                    }
                },
                BackendEvent::FuzzBatch {
                    rep_id,
                    run_id,
                    items,
                    total,
                    completed,
                    finished,
                    error,
                } => {
                    let mut should_persist = false;
                    if let Some(rep) = self.repeaters.get_mut(&rep_id)
                        && rep.fuzz.active_run_id == run_id
                    {
                        if total > 0 {
                            rep.fuzz.total_requests = total;
                        }
                        if completed > rep.fuzz.completed_requests {
                            rep.fuzz.completed_requests = completed;
                        }
                        if !items.is_empty() {
                            rep.fuzz.results.extend(items);
                            rep.fuzz.bump_results_rev();
                            if rep.fuzz.selected_result_index.is_none()
                                && !rep.fuzz.results.is_empty()
                            {
                                rep.fuzz.selected_result_index = Some(0);
                                rep.fuzz.sync_inspector();
                            }
                        }
                        if let Some(started) = rep.fuzz.started_at {
                            rep.fuzz.elapsed_secs = started.elapsed().as_secs_f64();
                        }
                        if let Some(err) = error {
                            rep.fuzz.error = Some(err);
                        }
                        if finished {
                            if rep.fuzz.status != FuzzRunStatus::Stopped {
                                rep.fuzz.status = FuzzRunStatus::Completed;
                            }
                            should_persist = true;
                        }
                    }
                    if should_persist {
                        self.persist_fuzz_results_for_tab(rep_id, false);
                    }
                }
                BackendEvent::FuzzResultsLoaded {
                    workspace_gen,
                    rep_id,
                    cache,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    if let Some(rep) = self.repeaters.get_mut(&rep_id)
                        && rep.fuzz.status == FuzzRunStatus::Idle
                        && rep.fuzz.results.is_empty()
                    {
                        let (items, total, completed, elapsed, sel) = cache.into_items();
                        if !items.is_empty() {
                            rep.fuzz.total_requests = total.max(items.len());
                            rep.fuzz.completed_requests = completed.max(items.len());
                            rep.fuzz.elapsed_secs = elapsed;
                            rep.fuzz.results = items;
                            rep.fuzz.bump_results_rev();
                            rep.fuzz.persisted_results_rev = rep.fuzz.results_rev;
                            rep.fuzz.status = FuzzRunStatus::Completed;
                            rep.fuzz.selected_result_index = sel.or(Some(0));
                            rep.fuzz.invalidate_inspector_cache();
                            rep.fuzz.sync_inspector();
                        }
                    }
                }
                BackendEvent::BrowserPreviewOpened(result) => match result {
                    Ok(url) => {
                        self.status_message = Some(format!("已在系统浏览器打开: {url}"));
                    }
                    Err(err) => {
                        self.status_message = Some(err);
                    }
                },
                BackendEvent::PluginsReloaded {
                    reload_id,
                    plugins,
                    global_catalog,
                    report,
                } => {
                    if reload_id < self.plugins.last_reload_id {
                        continue;
                    }
                    self.plugins.last_reload_id = reload_id;
                    self.plugins.list = plugins;
                    self.plugins.global_catalog = global_catalog;
                    if let Some(sel) = &self.plugins.selected_id
                        && !self.plugins.list.iter().any(|p| &p.manifest.id == sel)
                    {
                        self.plugins.selected_id = None;
                    }
                    if self.plugins.selected_id.is_none()
                        && let Some(first) = self.plugins.list.first()
                    {
                        self.plugins.selected_id = Some(first.manifest.id.clone());
                    }
                    self.refresh_selected_plugin_logs();
                    self.plugins.last_reload_summary = Some(if report.errors > 0 {
                        format!("已加载 {} 个插件，{} 个错误", report.loaded, report.errors)
                    } else {
                        format!("已加载 {} 个插件", report.loaded)
                    });
                    if report.errors > 0 {
                        self.push_notice_item(
                            Some("sys:plugin-reload-errors".to_owned()),
                            Some("plugin-reload-errors".to_owned()),
                            None,
                            "插件".to_owned(),
                            "插件加载异常".to_owned(),
                            format!(
                                "已加载 {} 个插件，有 {} 个插件加载失败，请检查日志。",
                                report.loaded, report.errors
                            ),
                            NoticeTone::Warning,
                            Some(report.errors.to_string()),
                            None,
                            vec![NoticeAction {
                                id: "open-plugins".to_owned(),
                                label: "查看插件".to_owned(),
                                variant: PluginUiButtonVariant::Outline,
                                dismiss_popup: true,
                                remove_notice: false,
                                target: NoticeActionTarget::OpenPlugins { plugin_id: None },
                            }],
                            Some(NoticeActionTarget::OpenPlugins { plugin_id: None }),
                            false,
                            Some(7_000),
                            true,
                        );
                    } else {
                        self.dismiss_system_notice("sys:plugin-reload-errors");
                    }
                    self.ensure_active_plugin_page_fresh();
                }
                BackendEvent::AiChatDelta {
                    request_id,
                    content,
                    reasoning,
                } => {
                    if request_id == self.ai.request_id {
                        let mut changed = false;
                        if let Some(msg) = self.ai.messages.last_mut()
                            && msg.role == AiRole::Assistant
                        {
                            if !reasoning.is_empty() {
                                msg.reasoning.push_str(&reasoning);
                                changed = true;
                                if self.ai.thinking_started_at.is_none() {
                                    self.ai.thinking_started_at = Some(std::time::Instant::now());
                                }
                            }
                            if !content.is_empty() {
                                if msg.content.is_empty()
                                    && !msg.reasoning.is_empty()
                                    && let Some(started) = self.ai.thinking_started_at.take()
                                {
                                    msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                                    msg.reasoning_expanded = false;
                                }
                                msg.content.push_str(&content);
                                changed = true;
                            }
                        }
                        if changed {
                            self.maybe_checkpoint_active_ai_session(false);
                        }
                    } else if let Some(bg_idx) = self
                        .ai
                        .background_sessions
                        .iter()
                        .position(|b| b.request_id == request_id)
                    {
                        let mut changed = false;
                        if let Some(bg) = self.ai.background_sessions.get_mut(bg_idx)
                            && let Some(msg) = bg.messages.last_mut()
                            && msg.role == AiRole::Assistant
                        {
                            if !reasoning.is_empty() {
                                msg.reasoning.push_str(&reasoning);
                                changed = true;
                                if bg.thinking_started_at.is_none() {
                                    bg.thinking_started_at = Some(std::time::Instant::now());
                                }
                            }
                            if !content.is_empty() {
                                if msg.content.is_empty()
                                    && !msg.reasoning.is_empty()
                                    && let Some(started) = bg.thinking_started_at.take()
                                {
                                    msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                                    msg.reasoning_expanded = false;
                                }
                                msg.content.push_str(&content);
                                changed = true;
                            }
                        }
                        if changed {
                            self.maybe_checkpoint_parked_ai_session(bg_idx, false);
                        }
                    }
                }
                BackendEvent::AiToolCallEvent {
                    request_id,
                    call_id,
                    name,
                    summary,
                    output_preview,
                    output_detail,
                    ok,
                    done,
                } => {
                    if request_id == self.ai.request_id {
                        let mut checkpoint = false;
                        if let Some(msg) = self.ai.messages.last_mut()
                            && msg.role == AiRole::Assistant
                        {
                            if let Some(started) = self.ai.thinking_started_at.take()
                                && !msg.reasoning.is_empty()
                                && msg.thinking_secs.is_none()
                            {
                                msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                                msg.reasoning_expanded = false;
                            }
                            if let Some(existing) =
                                msg.tool_calls.iter_mut().find(|c| c.id == call_id)
                            {
                                existing.summary = summary;
                                existing.output_preview = output_preview;
                                existing.output_detail = output_detail;
                                existing.ok = ok;
                                existing.done = done;
                            } else {
                                msg.tool_calls.push(AiToolCallStep {
                                    id: call_id,
                                    name,
                                    summary,
                                    output_preview,
                                    output_detail,
                                    ok,
                                    done,
                                });
                            }
                            checkpoint = done || msg.tool_calls.len() == 1;
                        }
                        if checkpoint {
                            self.maybe_checkpoint_active_ai_session(true);
                        }
                    } else if let Some(bg_idx) = self
                        .ai
                        .background_sessions
                        .iter()
                        .position(|b| b.request_id == request_id)
                    {
                        let mut checkpoint = false;
                        if let Some(bg) = self.ai.background_sessions.get_mut(bg_idx)
                            && let Some(msg) = bg.messages.last_mut()
                            && msg.role == AiRole::Assistant
                        {
                            if let Some(started) = bg.thinking_started_at.take()
                                && !msg.reasoning.is_empty()
                                && msg.thinking_secs.is_none()
                            {
                                msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                                msg.reasoning_expanded = false;
                            }
                            if let Some(existing) =
                                msg.tool_calls.iter_mut().find(|c| c.id == call_id)
                            {
                                existing.summary = summary;
                                existing.output_preview = output_preview;
                                existing.output_detail = output_detail;
                                existing.ok = ok;
                                existing.done = done;
                            } else {
                                msg.tool_calls.push(AiToolCallStep {
                                    id: call_id,
                                    name,
                                    summary,
                                    output_preview,
                                    output_detail,
                                    ok,
                                    done,
                                });
                            }
                            checkpoint = done || msg.tool_calls.len() == 1;
                        }
                        if checkpoint {
                            self.maybe_checkpoint_parked_ai_session(bg_idx, true);
                        }
                    }
                }
                BackendEvent::AiWorkspaceMutated {
                    workspace_gen,
                    paths,
                } => {
                    if workspace_gen == self.workspace_gen {
                        self.sync_workspace_files_changed(&paths);
                    }
                }
                BackendEvent::AiNoticeRequested {
                    request_id,
                    title,
                    message,
                    tone,
                } => {
                    if let Some(route) = self.ai_notice_route_for_request(request_id)
                        && !route.is_visible
                    {
                        let parsed_tone = match tone.trim().to_ascii_lowercase().as_str() {
                            "success" | "ok" => NoticeTone::Success,
                            "warning" | "warn" => NoticeTone::Warning,
                            "danger" | "error" => NoticeTone::Danger,
                            _ => NoticeTone::Info,
                        };
                        let resolved_title = title
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(route.title);
                        let body = Self::summarize_ai_notice_body(&message);
                        self.push_ai_chat_notice(
                            None,
                            route.session_gen,
                            route.tab_id,
                            route.chat_path,
                            resolved_title,
                            body,
                            parsed_tone,
                            6_000,
                            true,
                        );
                    }
                }
                BackendEvent::AiWriteApprovalRequested {
                    request_id,
                    request,
                    reply_tx,
                } => {
                    let is_ext_read =
                        request.kind == crate::ai_tools::AiApprovalKind::ExternalRead;
                    let active_matches = request_id == self.ai.request_id && self.ai.sending;
                    let active_approved = if is_ext_read {
                        self.ai.external_read_approved_for_session
                    } else {
                        self.ai.global_write_approved_for_session
                    };
                    let bg_approved = self
                        .ai
                        .background_sessions
                        .iter()
                        .find(|b| b.request_id == request_id && b.sending)
                        .map(|b| {
                            if is_ext_read {
                                b.external_read_approved_for_session
                            } else {
                                b.global_write_approved_for_session
                            }
                        });
                    let full_access =
                        self.ai.permission_mode == crate::ai_tools::AiPermissionMode::FullAccess;
                    if !active_matches && bg_approved.is_none() {
                        let _ = reply_tx.send(crate::ai_tools::AiWriteApprovalDecision::Deny);
                    } else if full_access
                        || (active_matches && active_approved)
                        || bg_approved == Some(true)
                    {
                        let _ =
                            reply_tx.send(crate::ai_tools::AiWriteApprovalDecision::AllowSession);
                    } else {
                        let approval_summary = request.action_summary.clone();
                        self.resolve_ai_write_approval(
                            crate::ai_tools::AiWriteApprovalDecision::Deny,
                        );
                        self.ai.pending_write_approval = Some(PendingAiWriteApproval {
                            request_id,
                            request,
                            reply_tx,
                        });
                        self.ai.write_approval_dialog_open_pending = true;
                        if let Some(route) = self.ai_notice_route_for_request(request_id)
                            && !route.is_visible
                        {
                            self.push_ai_chat_notice(
                                Some(format!("ai-approval:{}", route.session_gen)),
                                route.session_gen,
                                route.tab_id,
                                route.chat_path,
                                format!("AI 等待授权 · {}", route.title),
                                Self::summarize_ai_notice_body(&approval_summary),
                                NoticeTone::Warning,
                                8_000,
                                true,
                            );
                        }
                    }
                }
                BackendEvent::AiSessionsLoaded {
                    workspace_gen,
                    load_seq,
                    sessions,
                    chat_files,
                    auto_select,
                } => {
                    if workspace_gen != self.workspace_gen
                        || load_seq < self.ai_sessions_load_seq
                    {
                        continue;
                    }
                    self.ai_sessions_load_seq = load_seq;
                    self.ai.sessions = sessions;
                    self.ai.session_paths.clear();
                    for cf in &chat_files {
                        self.ai
                            .session_paths
                            .insert(chat_path_session_id(&cf.path), cf.path.clone());
                    }
                    self.ai.chat_files = chat_files;
                    if let Some((sid, path, rows, corrupt_lines)) = auto_select
                        && self.ai.messages.is_empty()
                        && !self.ai.sending
                        && self.ai.active_session_id.is_none()
                        && (!rows.is_empty() || corrupt_lines > 0)
                    {
                        if corrupt_lines > 0 {
                            self.ai.corrupt_chat_paths.insert(path.clone());
                            self.warn_corrupt_chat_file(&path, corrupt_lines);
                        } else {
                            self.ai.corrupt_chat_paths.remove(&path);
                        }
                        self.ai.active_session_id = Some(sid);
                        self.ai.active_chat_path = Some(path);
                        self.hydrate_persisted_ai_messages(rows);
                    }
                    self.refresh_file_tree_async();
                }
                BackendEvent::AiSessionMessagesLoaded {
                    workspace_gen,
                    session_gen,
                    session_id,
                    chat_path,
                    messages,
                    corrupt_lines,
                } => {
                    if workspace_gen != self.workspace_gen
                        || session_gen != self.ai.session_gen
                        || self.ai.sending
                    {
                        continue;
                    }
                    if self.ai.active_session_id == Some(session_id)
                        || self.ai.active_chat_path.as_deref() == Some(chat_path.as_path())
                    {
                        if corrupt_lines > 0 {
                            self.ai.corrupt_chat_paths.insert(chat_path.clone());
                            self.warn_corrupt_chat_file(&chat_path, corrupt_lines);
                        } else {
                            self.ai.corrupt_chat_paths.remove(&chat_path);
                        }
                        self.ai.active_session_id = Some(session_id);
                        self.ai.active_chat_path = Some(chat_path);
                        self.hydrate_persisted_ai_messages(messages);
                    }
                }
                BackendEvent::AiSessionSaved {
                    workspace_gen,
                    session_gen,
                    session_id,
                    saved_path,
                    old_path,
                    sessions,
                    chat_files,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    if let Some(files) = chat_files {
                        self.ai.session_paths.clear();
                        for cf in &files {
                            self.ai
                                .session_paths
                                .insert(chat_path_session_id(&cf.path), cf.path.clone());
                        }
                        self.ai.chat_files = files;
                    }
                    // Always remap any open `AiChat` tab whose existing path matches `old_path`,
                    // OR whose bound `session_gen` matches `session_gen` (even when the user has
                    // already switched to another tab before this save completed!).
                    if let Some(new_p) = &saved_path {
                        let new_title = title_from_chat_path(new_p);
                        for (tid, slot) in &mut self.ai_chat_tabs {
                            let matched_old =
                                old_path.as_deref().is_some_and(|op| slot.as_deref() == Some(op));
                            let matched_gen = slot.is_none()
                                && self.ai_chat_tab_gens.get(tid).copied() == Some(session_gen);
                            if matched_old || matched_gen {
                                *slot = Some(new_p.clone());
                                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == *tid)
                                    && !tab.custom_title
                                {
                                    tab.title = new_title.clone();
                                }
                            }
                        }
                    }
                    if session_gen == self.ai.session_gen {
                        self.ai.save_in_flight = false;
                        if let Some(list) = sessions {
                            self.ai.sessions = list;
                        }
                        if let Some(sid) = session_id
                            && !self.ai.messages.is_empty()
                        {
                            self.ai.active_session_id = Some(sid);
                        }
                        if let Some(p) = saved_path
                            && !self.ai.messages.is_empty()
                        {
                            // Bind an unsaved active `AiChat` tab STRICTLY inside
                            // `session_gen == self.ai.session_gen` so an older save never
                            // hijacks a freshly created session tab.
                            let new_title = title_from_chat_path(&p);
                            if let Some(active_tid) = self.active_tab_id
                                && let Some(slot) = self.ai_chat_tabs.get_mut(&active_tid)
                                && slot.is_none()
                            {
                                *slot = Some(p.clone());
                                self.ai_chat_tab_gens.insert(active_tid, session_gen);
                                if let Some(tab) =
                                    self.tabs.iter_mut().find(|t| t.id == active_tid)
                                    && !tab.custom_title
                                {
                                    tab.title = new_title;
                                }
                            }
                            self.ai.active_chat_path = Some(p);
                        }
                        if self.ai.save_pending {
                            self.ai.save_pending = false;
                            self.persist_current_ai_session();
                        }
                    } else if let Some(bg_idx) = self.find_parked_ai_session_by_gen(session_gen) {
                        if let Some(list) = sessions {
                            self.ai.sessions = list;
                        }
                        let need_resave = if let Some(bg) =
                            self.ai.background_sessions.get_mut(bg_idx)
                        {
                            bg.save_in_flight = false;
                            if let Some(sid) = session_id
                                && !bg.messages.is_empty()
                            {
                                bg.active_session_id = Some(sid);
                            }
                            if let Some(p) = saved_path
                                && !bg.messages.is_empty()
                            {
                                bg.active_chat_path = Some(p);
                            }
                            if bg.save_pending {
                                bg.save_pending = false;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if need_resave {
                            self.persist_parked_ai_session(bg_idx);
                        } else {
                            self.prune_idle_background_ai_sessions();
                        }
                    } else if let Some(list) = sessions
                        && session_gen > 0
                        && self.workspace.is_some()
                        && (self.ai.active_session_id.is_none()
                            || list
                                .iter()
                                .any(|s| Some(s.id) == self.ai.active_session_id))
                    {
                        self.ai.sessions = list;
                    }
                    self.refresh_file_tree_async();
                }
                BackendEvent::AiChatUsage {
                    request_id,
                    total_tokens,
                } => {
                    if request_id == self.ai.request_id {
                        self.ai.last_usage_tokens = Some(total_tokens);
                        self.ai.last_usage_msg_count = self.ai.messages.len();
                    } else if let Some(bg) = self
                        .ai
                        .background_sessions
                        .iter_mut()
                        .find(|b| b.request_id == request_id)
                    {
                        bg.last_usage_tokens = Some(total_tokens);
                        bg.last_usage_msg_count = bg.messages.len();
                    }
                }
                BackendEvent::AiChatInLoopCompacted {
                    request_id,
                    freed_tokens,
                } => {
                    let freed_label = format_compact_tokens_short(freed_tokens);
                    let notice = format!("上下文已自动压缩（释放 ~{freed_label} tokens）");
                    if request_id == self.ai.request_id {
                        self.ai.compact_notice = Some(notice.clone());
                        self.set_status_message(notice);
                    } else if let Some(bg) = self
                        .ai
                        .background_sessions
                        .iter_mut()
                        .find(|b| b.request_id == request_id)
                    {
                        bg.compact_notice = Some(notice);
                    }
                }
                BackendEvent::AiChatFinished {
                    request_id,
                    cancelled,
                    hit_tool_round_limit,
                    truncated_by_length,
                    rounds_used,
                    result,
                } => {
                    let finish_route = self.ai_notice_route_for_request(request_id);
                    if request_id == self.ai.request_id {
                        self.ai.sending = false;
                        Self::finalize_incomplete_ai_tool_calls(&mut self.ai.messages);
                        if let Some(started) = self.ai.thinking_started_at.take()
                            && let Some(msg) = self.ai.messages.last_mut()
                            && msg.role == AiRole::Assistant
                            && !msg.reasoning.is_empty()
                            && msg.thinking_secs.is_none()
                        {
                            msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                            msg.reasoning_expanded = false;
                        }
                        let mut finish_notice: Option<(String, String, NoticeTone, bool)> = None;
                        match result {
                            Ok(()) => {
                                let mut finished_cleanly = false;
                                let mut reply_excerpt = String::new();
                                if let Some(msg) = self.ai.messages.last()
                                    && msg.role == AiRole::Assistant
                                {
                                    if msg.content.trim().is_empty()
                                        && msg.reasoning.trim().is_empty()
                                        && msg.tool_calls.is_empty()
                                    {
                                        self.ai.messages.pop();
                                        if !cancelled {
                                            self.ai.last_error =
                                                Some("AI 返回了空回复".to_owned());
                                        }
                                    } else {
                                        self.ai.plugin_draft =
                                            extract_ai_plugin_draft(&msg.content);
                                        reply_excerpt = Self::summarize_ai_notice_body(&msg.content);
                                        finished_cleanly = !cancelled;
                                    }
                                }
                                self.ai.hit_tool_round_limit = !cancelled && hit_tool_round_limit;
                                self.ai.last_rounds_used = if self.ai.hit_tool_round_limit {
                                    rounds_used
                                } else {
                                    0
                                };
                                self.ai.truncated_by_length = !cancelled && truncated_by_length;
                                self.persist_current_ai_session();
                                if !cancelled
                                    && let Some(ref route) = finish_route
                                    && !route.is_visible
                                {
                                    let chat_title = &route.title;
                                    let (title, body, tone) = if self.ai.hit_tool_round_limit {
                                        (
                                            format!("AI 已暂停 · {chat_title}"),
                                            "已达到单轮工具调用上限，点击继续查看".to_owned(),
                                            NoticeTone::Warning,
                                        )
                                    } else if let Some(err) = self.ai.last_error.as_deref() {
                                        (
                                            format!("AI 回复异常 · {chat_title}"),
                                            Self::summarize_ai_notice_body(err),
                                            NoticeTone::Danger,
                                        )
                                    } else {
                                        let body = if reply_excerpt.is_empty() {
                                            "任务已完成，点击查看回复".to_owned()
                                        } else {
                                            reply_excerpt
                                        };
                                        (
                                            format!("AI 任务完成 · {chat_title}"),
                                            body,
                                            NoticeTone::Success,
                                        )
                                    };
                                    finish_notice = Some((title, body, tone, true));
                                }
                                if finished_cleanly
                                    && !self.ai.hit_tool_round_limit
                                    && !self.ai.queued_prompts.is_empty()
                                {
                                    let next = self.ai.queued_prompts.remove(0);
                                    self.send_ai_prompt_with_attachments(
                                        next.prompt,
                                        next.attached_context,
                                        next.attached_mentions,
                                        next.images,
                                    );
                                }
                            }
                            Err(err) => {
                                if let Some(msg) = self.ai.messages.last()
                                    && msg.role == AiRole::Assistant
                                    && msg.content.trim().is_empty()
                                    && msg.reasoning.trim().is_empty()
                                    && msg.tool_calls.is_empty()
                                {
                                    self.ai.messages.pop();
                                }
                                self.ai.hit_tool_round_limit = false;
                                self.ai.last_rounds_used = 0;
                                self.ai.truncated_by_length = false;
                                if !cancelled
                                    && let Some(ref route) = finish_route
                                    && !route.is_visible
                                {
                                    finish_notice = Some((
                                        format!("AI 回复异常 · {}", route.title),
                                        Self::summarize_ai_notice_body(&err),
                                        NoticeTone::Danger,
                                        true,
                                    ));
                                }
                                self.ai.last_error = Some(err);
                                self.persist_current_ai_session();
                            }
                        }
                        if let Some((title, body, tone, count_unread)) = finish_notice
                            && let Some(route) = finish_route
                        {
                            self.push_ai_chat_notice(
                                Some(format!("ai-done:{}", route.session_gen)),
                                route.session_gen,
                                route.tab_id,
                                route.chat_path,
                                title,
                                body,
                                tone,
                                if count_unread { 6_000 } else { 4_500 },
                                count_unread,
                            );
                        }
                    } else if let Some(bg_idx) = self
                        .ai
                        .background_sessions
                        .iter()
                        .position(|b| b.request_id == request_id)
                    {
                        let mut finish_notice: Option<(String, String, NoticeTone)> = None;
                        if let Some(bg) = self.ai.background_sessions.get_mut(bg_idx) {
                            bg.sending = false;
                            Self::finalize_incomplete_ai_tool_calls(&mut bg.messages);
                            if let Some(started) = bg.thinking_started_at.take()
                                && let Some(msg) = bg.messages.last_mut()
                                && msg.role == AiRole::Assistant
                                && !msg.reasoning.is_empty()
                                && msg.thinking_secs.is_none()
                            {
                                msg.thinking_secs = Some(started.elapsed().as_secs_f32());
                                msg.reasoning_expanded = false;
                            }
                            match result {
                                Ok(()) => {
                                    let mut reply_excerpt = String::new();
                                    if let Some(msg) = bg.messages.last()
                                        && msg.role == AiRole::Assistant
                                    {
                                        if msg.content.trim().is_empty()
                                            && msg.reasoning.trim().is_empty()
                                            && msg.tool_calls.is_empty()
                                        {
                                            bg.messages.pop();
                                            if !cancelled {
                                                bg.last_error =
                                                    Some("AI 返回了空回复".to_owned());
                                            }
                                        } else {
                                            bg.plugin_draft =
                                                extract_ai_plugin_draft(&msg.content);
                                            reply_excerpt =
                                                Self::summarize_ai_notice_body(&msg.content);
                                        }
                                    }
                                    bg.hit_tool_round_limit =
                                        !cancelled && hit_tool_round_limit;
                                    bg.last_rounds_used = if bg.hit_tool_round_limit {
                                        rounds_used
                                    } else {
                                        0
                                    };
                                    bg.truncated_by_length = !cancelled && truncated_by_length;
                                    if !cancelled
                                        && let Some(ref route) = finish_route
                                    {
                                        let chat_title = &route.title;
                                        let (title, body, tone) = if bg.hit_tool_round_limit {
                                            (
                                                format!("AI 已暂停 · {chat_title}"),
                                                "已达到单轮工具调用上限，点击继续查看".to_owned(),
                                                NoticeTone::Warning,
                                            )
                                        } else if let Some(err) = bg.last_error.as_deref() {
                                            (
                                                format!("AI 回复异常 · {chat_title}"),
                                                Self::summarize_ai_notice_body(err),
                                                NoticeTone::Danger,
                                            )
                                        } else {
                                            let body = if reply_excerpt.is_empty() {
                                                "后台 AI 任务已完成，点击查看回复".to_owned()
                                            } else {
                                                reply_excerpt
                                            };
                                            (
                                                format!("AI 任务完成 · {chat_title}"),
                                                body,
                                                NoticeTone::Success,
                                            )
                                        };
                                        finish_notice = Some((title, body, tone));
                                    }
                                }
                                Err(err) => {
                                    if let Some(msg) = bg.messages.last()
                                        && msg.role == AiRole::Assistant
                                        && msg.content.trim().is_empty()
                                        && msg.reasoning.trim().is_empty()
                                        && msg.tool_calls.is_empty()
                                    {
                                        bg.messages.pop();
                                    }
                                    bg.hit_tool_round_limit = false;
                                    bg.last_rounds_used = 0;
                                    bg.truncated_by_length = false;
                                    if !cancelled
                                        && let Some(ref route) = finish_route
                                    {
                                        finish_notice = Some((
                                            format!("AI 回复异常 · {}", route.title),
                                            Self::summarize_ai_notice_body(&err),
                                            NoticeTone::Danger,
                                        ));
                                    }
                                    bg.last_error = Some(err);
                                }
                            }
                        }
                        self.persist_parked_ai_session(bg_idx);
                        if let Some((title, body, tone)) = finish_notice
                            && let Some(route) = finish_route
                        {
                            self.push_ai_chat_notice(
                                Some(format!("ai-done:{}", route.session_gen)),
                                route.session_gen,
                                route.tab_id,
                                route.chat_path,
                                title,
                                body,
                                tone,
                                6_000,
                                true,
                            );
                        }
                    }
                }
                BackendEvent::AiContextCompacted {
                    request_id,
                    session_gen,
                    auto,
                    compacted_count,
                    keep_tail,
                    tokens_before,
                    result,
                } => {
                    if request_id == self.ai.compact_request_id
                        && session_gen == self.ai.session_gen
                    {
                        self.ai.compacting = false;
                        match result {
                            Ok(summary) => {
                                let insert_pos = self.ai.messages.len().saturating_sub(keep_tail);
                                self.ai.next_msg_id = self.ai.next_msg_id.saturating_add(1);
                                let compact_id = self.ai.next_msg_id;
                                let summary_tokens = estimate_tokens(&summary);
                                let freed = tokens_before.saturating_sub(summary_tokens);
                                self.ai.messages.insert(
                                    insert_pos,
                                    AiChatMessage {
                                        id: compact_id,
                                        role: AiRole::Compact,
                                        content: summary,
                                        reasoning: String::new(),
                                        thinking_secs: None,
                                        reasoning_expanded: false,
                                        context_label: None,
                                        wire_content: String::new(),
                                        images: Vec::new(),
                                        tool_calls: Vec::new(),
                                        interrupted: false,
                                        compacted_count,
                                        compact_expanded: false,
                                        created_at: Some(
                                            floatsuite_core::chat_store::now_unix_secs(),
                                        ),
                                    },
                                );
                                self.ai.compact_earlier_expanded = false;
                                self.ai.last_usage_tokens = None;
                                self.ai.last_usage_msg_count = 0;
                                let freed_label = format_compact_tokens_short(freed);
                                let notice = if auto {
                                    format!("上下文已自动压缩（释放 ~{freed_label} tokens）")
                                } else {
                                    format!("上下文已压缩（释放 ~{freed_label} tokens）")
                                };
                                self.ai.compact_notice = Some(notice.clone());
                                self.set_status_message(notice);
                                self.ai.scroll_to_bottom_requested = true;
                                self.persist_current_ai_session();
                            }
                            Err(err) => {
                                self.ai.last_error = Some(err);
                            }
                        }
                        if let Some(pending) = self.ai.pending_after_compact.take() {
                            self.send_ai_prompt_with_images_inner(
                                pending.prompt,
                                pending.attached_context,
                                pending.attached_mentions,
                                pending.images,
                            );
                        }
                    } else if let Some(bg_idx) = self.ai.background_sessions.iter().position(|b| {
                        b.compact_request_id == request_id && b.session_gen == session_gen
                    }) {
                        self.ai.next_msg_id = self.ai.next_msg_id.saturating_add(1);
                        let compact_id = self.ai.next_msg_id;
                        if let Some(bg) = self.ai.background_sessions.get_mut(bg_idx) {
                            bg.compacting = false;
                            match result {
                                Ok(summary) => {
                                    let insert_pos = bg.messages.len().saturating_sub(keep_tail);
                                    let summary_tokens = estimate_tokens(&summary);
                                    let freed = tokens_before.saturating_sub(summary_tokens);
                                    bg.messages.insert(
                                        insert_pos,
                                        AiChatMessage {
                                            id: compact_id,
                                            role: AiRole::Compact,
                                            content: summary,
                                            reasoning: String::new(),
                                            thinking_secs: None,
                                            reasoning_expanded: false,
                                            context_label: None,
                                            wire_content: String::new(),
                                            images: Vec::new(),
                                            tool_calls: Vec::new(),
                                            interrupted: false,
                                            compacted_count,
                                            compact_expanded: false,
                                            created_at: Some(
                                                floatsuite_core::chat_store::now_unix_secs(),
                                            ),
                                        },
                                    );
                                    bg.compact_earlier_expanded = false;
                                    bg.last_usage_tokens = None;
                                    bg.last_usage_msg_count = 0;
                                    let freed_label = format_compact_tokens_short(freed);
                                    bg.compact_notice = Some(if auto {
                                        format!("上下文已自动压缩（释放 ~{freed_label} tokens）")
                                    } else {
                                        format!("上下文已压缩（释放 ~{freed_label} tokens）")
                                    });
                                }
                                Err(err) => {
                                    bg.last_error = Some(err);
                                }
                            }
                            bg.pending_after_compact = None;
                        }
                        self.persist_parked_ai_session(bg_idx);
                    }
                }
                BackendEvent::AiConnectionTested { request_id, result } => {
                    if request_id == self.ai.settings_draft.test_request_id {
                        match result {
                            Ok((models, latency_ms)) => {
                                let count = models.len();
                                self.ai.models = models;
                                self.ai.models_error = None;
                                self.sync_plugin_ai_config();
        self.sync_plugin_browser_config();
                                self.ai.settings_draft.test_status = AiConnectionTestStatus::Ok {
                                    model_count: count,
                                    latency_ms,
                                };
                                // Commit the verified connection draft to the tested ai.toml and update cache key.
                                self.commit_ai_settings_draft(false);
                                let eff = self.effective_config();
                                self.ai.models_key = Some(format!(
                                    "{}|{}",
                                    eff.ai_base_url.trim(),
                                    eff.ai_api_key.trim()
                                ));
                                let ai_path = self.global_dir.ai_config_path();
                                if let Ok(fresh) = fs::read_to_string(&ai_path) {
                                    let mut synced_fids = Vec::new();
                                    for (&fid, file) in &mut self.files {
                                        if file.path == ai_path {
                                            file.content = fresh.clone();
                                            file.saved_content = fresh.clone();
                                            file.dirty = false;
                                            file.clamp_offsets();
                                            synced_fids.push(fid);
                                        }
                                    }
                                    for fid in synced_fids {
                                        if let Some(tab) = self
                                            .tabs
                                            .iter_mut()
                                            .find(|t| t.kind == TabKind::File(fid))
                                        {
                                            tab.dirty = false;
                                        }
                                    }
                                    if let Some(doc) = self.config_docs.get_mut(&ai_path) {
                                        doc.content = fresh.clone();
                                        doc.saved_content = fresh;
                                        doc.dirty = false;
                                        doc.clamp_offsets();
                                    }
                                }
                            }
                            Err(err) => {
                                self.ai.settings_draft.test_status =
                                    AiConnectionTestStatus::Err(err);
                            }
                        }
                    }
                }
                BackendEvent::AiModelsFetched { request_id, result } => {
                    if request_id == self.ai.models_request_id {
                        self.ai.models_loading = false;
                        match result {
                            Ok(models) => {
                                self.ai.models = models;
                                self.ai.models_error = None;
                                self.sync_plugin_ai_config();
        self.sync_plugin_browser_config();
                            }
                            Err(err) => {
                                self.ai.models_error = Some(err);
                            }
                        }
                    }
                }
                BackendEvent::AiModelInfoFetched { request_id, result } => {
                    if request_id == self.ai.model_info_request_id {
                        self.ai.model_info_loading = false;
                        match result {
                            Ok(Some(info)) => self.apply_ai_model_info(info),
                            Ok(None) => {
                                self.ai.model_info = None;
                                self.ai.model_info_not_found = true;
                                self.ai.model_info_error = None;
                            }
                            Err(err) => {
                                self.ai.model_info = None;
                                self.ai.model_info_error = Some(err);
                            }
                        }
                    }
                }
                BackendEvent::McpStatusUpdated { servers } => {
                    self.ai.mcp_servers = servers;
                }
                BackendEvent::BrowsersScanned { browsers } => {
                    self.browser.scanning = false;
                    self.browser.detected = browsers;
                    self.sync_plugin_browser_config();
                }
                BackendEvent::MoliDownloadProgress {
                    downloaded,
                    total,
                    stage,
                } => {
                    if self.browser.downloading_moli {
                        self.browser.download_bytes = downloaded;
                        self.browser.download_total = total;
                        self.browser.download_stage = stage;
                    }
                }
                BackendEvent::MoliDownloadFinished { result } => {
                    self.browser.downloading_moli = false;
                    self.browser.download_cancel = None;
                    self.browser.download_stage.clear();
                    match result {
                        Ok(inst) => {
                            let ver = inst.version.as_deref().unwrap_or("已就绪");
                            let msg = format!("Moli 无头引擎安装成功（{ver}）");
                            self.browser.status_notice = Some(msg.clone());
                            self.browser.last_error = None;
                            self.set_status_message(msg);
                            self.refresh_detected_browsers();
                        }
                        Err(err) => {
                            self.browser.last_error = Some(err);
                        }
                    }
                }
                BackendEvent::BrowserConsoleConnected {
                    cdp_http_url,
                    engine_label,
                    managed_moli,
                    browser_product,
                    targets,
                } => {
                    self.browser_console.connecting = false;
                    match browser_product {
                        Ok(prod) => {
                            self.browser_console.connected = true;
                            self.browser_console.managed_moli = managed_moli;
                            self.browser_console.cdp_http_url = cdp_http_url.clone();
                            self.browser_console.cdp_url_input = cdp_http_url;
                            self.browser_console.engine_label = engine_label;
                            self.browser_console.browser_product = prod;
                            self.browser_console.targets = targets;
                            if let Some(first) = self.browser_console.targets.first() {
                                self.browser_console.selected_target_id = Some(first.id.clone());
                                self.browser_console.nav_url_input = first.url.clone();
                            } else {
                                self.browser_console.selected_target_id = None;
                            }
                            self.browser_console.last_error = None;
                            self.browser_console.completion_cache.clear();
                            self.browser_console.completion_inflight = None;
                            self.sync_plugin_browser_config();
                            self.browser_console_request_completions(String::new());
                        }
                        Err(err) => {
                            self.browser_console.connected = false;
                            self.browser_console.managed_moli = false;
                            self.browser_console.last_error = Some(err);
                            self.sync_plugin_browser_config();
                        }
                    }
                }
                BackendEvent::BrowserConsoleTargetsLoaded {
                    cdp_http_url,
                    select_target_id,
                    result,
                } => {
                    if cdp_http_url == self.browser_console.cdp_http_url {
                        match result {
                            Ok(targets) => {
                                self.browser_console.targets = targets;
                                if let Some(wanted) = select_target_id
                                    && self
                                        .browser_console
                                        .targets
                                        .iter()
                                        .any(|t| t.id == wanted)
                                {
                                    self.browser_console.selected_target_id = Some(wanted);
                                } else if !self
                                    .browser_console
                                    .selected_target_id
                                    .as_deref()
                                    .is_some_and(|id| {
                                        self.browser_console.targets.iter().any(|t| t.id == id)
                                    })
                                {
                                    self.browser_console.selected_target_id =
                                        self.browser_console.targets.first().map(|t| t.id.clone());
                                }
                                if let Some(sel) = self.browser_console.selected_target() {
                                    self.browser_console.nav_url_input = sel.url.clone();
                                }
                                self.browser_console.last_error = None;
                                self.sync_plugin_browser_config();
                            }
                            Err(err) => {
                                self.browser_console.last_error = Some(err);
                            }
                        }
                    }
                }
                BackendEvent::BrowserConsoleEvalFinished {
                    source,
                    source_label,
                    target_title,
                    code,
                    result,
                } => {
                    if source == crate::backend::BrowserConsoleSource::Manual {
                        self.browser_console.eval_busy = false;
                        // Re-query runtime globals/properties after manual eval so newly defined
                        // variables and properties appear immediately in autocomplete.
                        self.browser_console.completion_cache.clear();
                        self.browser_console.completion_inflight = None;
                        self.browser_console_request_completions(String::new());
                    }
                    match result {
                        Ok(eval) => {
                            let ok = eval.ok && eval.exception.is_none();
                            let result_text = if let Some(exc) = eval.exception {
                                format!("异常: {exc}")
                            } else {
                                eval.value_text
                            };
                            let console_logs = eval
                                .console_logs
                                .into_iter()
                                .map(|c| format!("[{}] {}", c.level, c.text))
                                .collect();
                            let dialogs = eval
                                .dialogs
                                .into_iter()
                                .map(|d| format!("[{}] {}", d.dialog_type, d.message))
                                .collect();
                            self.browser_console_push_entry(crate::backend::BrowserConsoleEntry {
                                id: 0,
                                timestamp_ms: crate::backend::now_unix_ms(),
                                source,
                                source_label,
                                target_title,
                                code_or_summary: code,
                                result_text,
                                value_type: if ok {
                                    eval.value_type
                                } else {
                                    "error".to_owned()
                                },
                                console_logs,
                                dialogs,
                                ok,
                                elapsed_ms: eval.elapsed_ms,
                            });
                        }
                        Err(err) => {
                            self.browser_console.last_error = Some(err.clone());
                            self.browser_console_push_entry(crate::backend::BrowserConsoleEntry {
                                id: 0,
                                timestamp_ms: crate::backend::now_unix_ms(),
                                source,
                                source_label,
                                target_title,
                                code_or_summary: code,
                                result_text: err,
                                value_type: "error".to_owned(),
                                console_logs: Vec::new(),
                                dialogs: Vec::new(),
                                ok: false,
                                elapsed_ms: 0,
                            });
                        }
                    }
                }
                BackendEvent::BrowserConsoleNavFinished { url, result } => {
                    self.browser_console.nav_busy = false;
                    match result {
                        Ok(final_url) => {
                            self.browser_console.nav_url_input = final_url.clone();
                            self.browser_console.completion_cache.clear();
                            self.browser_console.completion_inflight = None;
                            self.browser_console_request_completions(String::new());
                            self.browser_console_push_entry(crate::backend::BrowserConsoleEntry {
                                id: 0,
                                timestamp_ms: crate::backend::now_unix_ms(),
                                source: crate::backend::BrowserConsoleSource::Manual,
                                source_label: "导航".to_owned(),
                                target_title: final_url.clone(),
                                code_or_summary: format!("goto({url})"),
                                result_text: format!("已跳转 → {final_url}"),
                                value_type: "info".to_owned(),
                                console_logs: Vec::new(),
                                dialogs: Vec::new(),
                                ok: true,
                                elapsed_ms: 0,
                            });
                        }
                        Err(err) => {
                            self.browser_console.last_error = Some(err);
                        }
                    }
                }
                BackendEvent::BrowserConsoleEntryAppended(entry) => {
                    self.browser_console_push_entry(entry);
                }
                BackendEvent::BrowserConsoleCompletionsLoaded {
                    target_id,
                    receiver,
                    items,
                } => {
                    let key = (target_id, receiver);
                    if self.browser_console.completion_inflight.as_ref() == Some(&key) {
                        self.browser_console.completion_inflight = None;
                    }
                    // Cap cache size to keep memory bounded across long debugging sessions.
                    if self.browser_console.completion_cache.len() > 64 {
                        self.browser_console.completion_cache.clear();
                    }
                    self.browser_console.completion_cache.insert(key, items);
                }
                BackendEvent::WorkspaceFilesChanged {
                    workspace_gen,
                    paths,
                } => {
                    if workspace_gen == self.workspace_gen {
                        self.sync_workspace_files_changed(&paths);
                    }
                }
                BackendEvent::GlobalFilesChanged { paths } => {
                    self.sync_global_files_changed(&paths);
                }
                BackendEvent::FileTreeScanned {
                    workspace_gen,
                    global_tree,
                    floatsuite_tree,
                    file_tree,
                    stream_proxy_template,
                } => {
                    if let Some(gt) = global_tree {
                        self.global_tree = gt;
                    }
                    if workspace_gen == self.workspace_gen && self.workspace.is_some() {
                        if let Some(ft) = floatsuite_tree {
                            self.floatsuite_tree = ft;
                        }
                        if let Some(tree) = file_tree {
                            self.file_tree = tree;
                            self.rebuild_http_files_cache();
                        }
                        if let Some(tpl) = stream_proxy_template {
                            self.proxy.stream_proxy_template = tpl;
                        }
                        self.refresh_sidebar_pins_meta();
                    }
                }
                BackendEvent::SiteNodeLoaded {
                    workspace_gen,
                    tab_id,
                    req_id,
                    snapshot,
                } => {
                    if workspace_gen == self.workspace_gen
                        && let Some(st) = self.site_tabs.get_mut(&tab_id)
                        && st.req_id == req_id
                    {
                        st.loading = false;
                        if !st.notes_dirty {
                            st.notes_draft = snapshot.notes_content.clone().unwrap_or_default();
                        }
                        if !st.section_initialized {
                            st.section = if snapshot.direct_children.is_empty()
                                && !snapshot.own_methods.is_empty()
                            {
                                SiteViewSection::Endpoint
                            } else {
                                SiteViewSection::Children
                            };
                            st.section_initialized = true;
                        }
                        st.snapshot = Some(*snapshot);
                        st.cached_sample_key = None;
                        st.sync_selected_method_views();
                    }
                }
                BackendEvent::SiteSyncCompleted {
                    workspace_gen,
                    imported,
                    manual,
                    target_dir: _,
                    error,
                } => {
                    if workspace_gen == self.workspace_gen {
                        if let Some(err) = error {
                            self.set_status_message(format!("收录到 Site 失败: {err}"));
                        } else if manual {
                            if imported > 0 {
                                self.set_status_message(format!(
                                    "已收录 {imported} 条请求到 .floatsuite/site"
                                ));
                            } else {
                                self.set_status_message(
                                    "没有符合条件的新请求可收录（可在 scope.toml 调整范围）",
                                );
                            }
                        }
                        if imported > 0 {
                            self.refresh_file_tree();
                            let ids: Vec<u64> = self.site_tabs.keys().copied().collect();
                            for sid in ids {
                                self.refresh_site_node_tab(sid);
                            }
                        }
                    }
                }
                BackendEvent::PluginActionFinished {
                    workspace_gen,
                    plugin_name,
                    action_title,
                    repeater_tab_id,
                    proxy_req_id,
                    selection_target,
                    result,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    self.plugins.list = self.backend.plugin_manager().list_plugins();
                    self.refresh_selected_plugin_logs();
                    match result {
                        Ok(effects) => {
                            self.apply_plugin_action_effects_with_selection(
                                &plugin_name,
                                &action_title,
                                repeater_tab_id,
                                proxy_req_id,
                                selection_target,
                                *effects,
                            );
                        }
                        Err(err) => {
                            self.status_message =
                                Some(format!("插件「{plugin_name}」执行失败: {err}"));
                            self.push_notice_item(
                                None,
                                None,
                                None,
                                plugin_name.clone(),
                                format!("{action_title} 执行失败"),
                                err,
                                NoticeTone::Danger,
                                None,
                                None,
                                vec![NoticeAction {
                                    id: "open-plugins".to_owned(),
                                    label: "查看插件日志".to_owned(),
                                    variant: PluginUiButtonVariant::Outline,
                                    dismiss_popup: true,
                                    remove_notice: false,
                                    target: NoticeActionTarget::OpenPlugins { plugin_id: None },
                                }],
                                Some(NoticeActionTarget::OpenPlugins { plugin_id: None }),
                                false,
                                Some(6_000),
                                true,
                            );
                        }
                    }
                }
                BackendEvent::PluginPageRendered {
                    workspace_gen,
                    render_id,
                    plugin_id,
                    state_rev,
                    result,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    self.plugins.list = self.backend.plugin_manager().list_plugins();
                    self.refresh_selected_plugin_logs();
                    let reload_gen = self.plugins.last_reload_id;
                    let entry = self.plugin_pages.entry(plugin_id.clone()).or_default();
                    if render_id >= entry.in_flight_render_id {
                        entry.loading = false;
                        entry.rendered_reload_gen = reload_gen;
                        entry.rendered_state_rev = state_rev;
                        match result {
                            Ok(page) => {
                                entry.page = page;
                                entry.page_render_seq = entry.page_render_seq.saturating_add(1);
                                entry.error = None;
                            }
                            Err(err) => {
                                entry.error = Some(err);
                            }
                        }
                    }
                    self.ensure_active_plugin_page_fresh();
                }
                BackendEvent::PluginPageEventFinished {
                    workspace_gen,
                    render_id,
                    plugin_id,
                    state_rev,
                    result,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    self.plugins.list = self.backend.plugin_manager().list_plugins();
                    self.refresh_selected_plugin_logs();
                    let plugin_name = self
                        .plugins
                        .list
                        .iter()
                        .find(|p| p.manifest.id == plugin_id)
                        .map(|p| p.manifest.name.clone())
                        .unwrap_or_else(|| plugin_id.clone());
                    let reload_gen = self.plugins.last_reload_id;
                    let mut pending_effects: Option<ActionEffects> = None;
                    {
                        let entry = self.plugin_pages.entry(plugin_id.clone()).or_default();
                        let is_latest = render_id >= entry.in_flight_render_id;
                        if is_latest {
                            entry.loading = false;
                            entry.rendered_reload_gen = reload_gen;
                            entry.rendered_state_rev = state_rev;
                        }
                        match result {
                            Ok(outcome) => {
                                // Always apply `set_values` and `effects` even if a concurrent
                                // render superseded `render_id`, gating only page replacement.
                                for (k, v) in outcome.set_values {
                                    entry.values.insert(k, v);
                                }
                                if is_latest {
                                    if outcome.page.is_some() {
                                        entry.page = outcome.page;
                                        entry.page_render_seq =
                                            entry.page_render_seq.saturating_add(1);
                                    }
                                    entry.error = None;
                                }
                                pending_effects = Some(outcome.effects);
                            }
                            Err(err) => {
                                entry.error = Some(err);
                            }
                        }
                    }
                    if let Some(effects) = pending_effects {
                        self.apply_plugin_action_effects(
                            &plugin_name,
                            "页面交互",
                            None,
                            None,
                            effects,
                        );
                    }
                    self.ensure_active_plugin_page_fresh();
                }
                BackendEvent::PluginStateChanged {
                    workspace_gen,
                    plugin_id,
                    revision,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    let entry = self.plugin_pages.entry(plugin_id).or_default();
                    entry.latest_state_rev = entry.latest_state_rev.max(revision);
                    self.ensure_active_plugin_page_fresh();
                }
                BackendEvent::PluginHost {
                    workspace_gen,
                    event,
                } => {
                    if workspace_gen == self.workspace_gen {
                        self.apply_plugin_host_event(event);
                    }
                }
                BackendEvent::SqliteSchemaLoaded {
                    tab_id,
                    request_id,
                    result,
                } => {
                    let mut trigger_page_query = false;
                    if let Some(db) = self.databases.get_mut(&tab_id)
                        && db.schema_req_id == request_id
                    {
                        db.schema_loading = false;
                        match result {
                            Ok(schema) => {
                                db.error = None;
                                let keep_selected = db.selected_table.as_ref().is_some_and(|cur| {
                                    schema.tables.iter().any(|t| &t.name == cur)
                                });
                                if !keep_selected {
                                    db.selected_table = schema
                                        .tables
                                        .iter()
                                        .find(|t| !is_sqlite_system_table(&t.name))
                                        .or_else(|| {
                                            schema
                                                .tables
                                                .iter()
                                                .find(|t| t.row_count.is_some_and(|c| c > 0))
                                        })
                                        .or_else(|| schema.tables.first())
                                        .map(|t| t.name.clone());
                                    db.page_offset = 0;
                                    db.selected_row = None;
                                }
                                trigger_page_query = db.selected_table.is_some();
                                db.schema = Some(schema);
                            }
                            Err(err) => {
                                db.schema = None;
                                db.page = None;
                                db.error = Some(err);
                            }
                        }
                    }
                    if trigger_page_query {
                        self.query_database_tab_page(tab_id);
                    }
                }
                BackendEvent::SqlitePageLoaded {
                    tab_id,
                    request_id,
                    result,
                } => {
                    let mut clamped_requery = false;
                    if let Some(db) = self.databases.get_mut(&tab_id)
                        && db.page_req_id == request_id
                    {
                        db.page_loading = false;
                        match result {
                            Ok(page) => {
                                db.error = None;
                                if page.offset > 0 && page.rows.is_empty() && page.total_rows > 0 {
                                    let page_size = db.page_limit.max(1);
                                    let total = usize::try_from(page.total_rows).unwrap_or(usize::MAX);
                                    let last_page_offset =
                                        ((total - 1) / page_size) * page_size;
                                    if last_page_offset < page.offset {
                                        db.page_offset = last_page_offset;
                                        db.selected_row = None;
                                        clamped_requery = true;
                                    }
                                }
                                if let Some(sel) = db.selected_row
                                    && sel >= page.rows.len()
                                {
                                    db.selected_row = None;
                                }
                                db.page = Some(page);
                            }
                            Err(err) => {
                                db.error = Some(err);
                            }
                        }
                    }
                    if clamped_requery {
                        self.query_database_tab_page(tab_id);
                    }
                }
                BackendEvent::WorkspaceSearchBatch {
                    search_id,
                    files,
                    scanned,
                } => {
                    if search_id == self.global_search.active_search_id {
                        for f in files {
                            self.global_search.total_matches += f.matches.len();
                            self.global_search.results.push(f);
                        }
                        self.global_search.scanned_files =
                            self.global_search.scanned_files.max(scanned);
                    }
                }
                BackendEvent::WorkspaceSearchModuleHits {
                    search_id,
                    history,
                    sqlite,
                    plugins,
                } => {
                    if search_id == self.global_search.active_search_id {
                        self.global_search.history_hits = history;
                        self.global_search.sqlite_hits = sqlite;
                        self.global_search.plugin_hits = plugins;
                    }
                }
                BackendEvent::WorkspaceSearchDone {
                    search_id,
                    scanned,
                    truncated,
                    error,
                } => {
                    if search_id == self.global_search.active_search_id {
                        self.global_search.running = false;
                        self.global_search.cancel_flag = None;
                        self.global_search.scanned_files = scanned;
                        self.global_search.truncated = truncated;
                        self.global_search.error = error;
                    }
                }
                BackendEvent::WorkspaceReplaceDone {
                    workspace_gen,
                    files_changed,
                    replacements,
                    succeeded_paths,
                    errors,
                } => {
                    if workspace_gen != self.workspace_gen {
                        continue;
                    }
                    let ok_set: HashSet<PathBuf> = succeeded_paths.into_iter().collect();
                    let pending_tabs = std::mem::take(&mut self.pending_replace_clean_tabs);
                    let mut tabs_to_mark_clean = Vec::new();
                    for (tab_id, path, expected_rev) in pending_tabs {
                        if ok_set.contains(&path)
                            && let Some(file) = self.files.get_mut(&tab_id)
                            && file.path == path
                            && file.content_rev == expected_rev
                        {
                            file.saved_content = file.content.clone();
                            file.dirty = false;
                            tabs_to_mark_clean.push(tab_id);
                        }
                    }
                    for tab_id in tabs_to_mark_clean {
                        self.set_tab_dirty(tab_id, false);
                    }
                    if !errors.is_empty() {
                        self.status_message = Some(format!(
                            "全局替换完成（{files_changed} 个文件，{replacements} 处），{} 个错误: {}",
                            errors.len(),
                            errors[0]
                        ));
                    } else if replacements > 0 {
                        self.status_message = Some(format!(
                            "已在 {files_changed} 个磁盘文件中替换 {replacements} 处"
                        ));
                    }
                    // Refresh workspace search results to reflect the updated disk files.
                    if !self.global_search.query.is_empty() {
                        self.start_global_search();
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

        if !pending_history_added.is_empty() {
            self.flush_pending_history_added(
                &mut pending_history_added,
                &mut needs_filtered_requery,
                &mut needs_plugin_refresh,
            );
        }

        // Throttle filtered History requery & plugin stats refresh to at most once per batch
        // (and at most once per 100ms under high-rate live capture).
        if needs_filtered_requery {
            if self
                .last_live_history_requery_at
                .is_none_or(|t| t.elapsed() >= LIVE_HISTORY_THROTTLE)
            {
                self.pending_live_history_requery = false;
                self.last_live_history_requery_at = Some(Instant::now());
                self.active_history_req_id =
                    self.backend.query_history(self.history.filter.clone());
            } else {
                self.pending_live_history_requery = true;
                self.backend.schedule_wake_after(LIVE_HISTORY_THROTTLE);
            }
        }
        if needs_plugin_refresh {
            if self
                .last_live_plugin_refresh_at
                .is_none_or(|t| t.elapsed() >= LIVE_HISTORY_THROTTLE)
            {
                self.pending_live_plugin_refresh = false;
                self.last_live_plugin_refresh_at = Some(Instant::now());
                self.plugins.list = self.backend.plugin_manager().list_plugins();
                self.refresh_selected_plugin_logs();
            } else {
                self.pending_live_plugin_refresh = true;
                self.backend.schedule_wake_after(LIVE_HISTORY_THROTTLE);
            }
        }

        self.tick_status_message_timeout();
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
                self.push_notice_item(
                    Some("sys:proxy-error".to_owned()),
                    Some("proxy-error".to_owned()),
                    None,
                    "代理".to_owned(),
                    "代理运行异常".to_owned(),
                    err,
                    NoticeTone::Danger,
                    None,
                    None,
                    vec![
                        NoticeAction {
                            id: "open-proxy".to_owned(),
                            label: "查看代理".to_owned(),
                            variant: PluginUiButtonVariant::Outline,
                            dismiss_popup: true,
                            remove_notice: false,
                            target: NoticeActionTarget::OpenProxy,
                        },
                        NoticeAction {
                            id: "open-proxy-settings".to_owned(),
                            label: "检查端口设置".to_owned(),
                            variant: PluginUiButtonVariant::Ghost,
                            dismiss_popup: true,
                            remove_notice: false,
                            target: NoticeActionTarget::OpenSettings(SettingsSection::Proxy),
                        },
                    ],
                    Some(NoticeActionTarget::OpenProxy),
                    false,
                    Some(8_000),
                    true,
                );
            }
            ProxyEvent::HistoryAdded(summary) => {
                let added_id = summary.id;
                self.history.total_count = self.history.total_count.saturating_add(1);
                if self.history.filter == HistoryFilter::default() {
                    self.history.rows.insert(0, summary);
                } else {
                    self.active_history_req_id =
                        self.backend.query_history(self.history.filter.clone());
                }
                if let Some(site_dir) = self.workspace.as_ref().map(|ws| ws.site_dir()) {
                    self.backend
                        .sync_history_ids_to_site(site_dir, vec![added_id], false);
                }
                if !self.plugins.list.is_empty() {
                    self.plugins.list = self.backend.plugin_manager().list_plugins();
                    self.refresh_selected_plugin_logs();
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
        self.flush_all_running_ai_sessions_sync();
        self.save_workspace_session_sync();
        self.terminals.clear();
        self.bottom_terminals.clear();
        self.backend.close_workspace();
        if let Some(dir) = self.temp_config_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl App for FloatSuiteApp {
    fn close_requested(&mut self, _window: cpui::Window) -> bool {
        self.flush_all_running_ai_sessions_sync();
        self.save_workspace_session_sync();
        true
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if !self.waker_installed {
            self.backend.set_waker(app.waker());
            self.waker_installed = true;
        }
        self.process_backend_events();
        if app.windows().is_empty() {
            app.quit();
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if !self.waker_installed {
            self.backend.set_waker(ui.waker());
            self.waker_installed = true;
        }
        self.tick_status_message_timeout();
        if self.keymap_needs_sync || ui.keymap().keys(Cmd::ToggleSidebar).next().is_none() {
            ui.set_keymap(build_keymap_for(self.keymap_preset));
            self.keymap_needs_sync = false;
        }
        views::show_workbench(self, ui);
        self.tick_workspace_session_autosave(ui);
    }
}

fn payload_mode_to_str(mode: PayloadViewMode) -> &'static str {
    match mode {
        PayloadViewMode::Raw => "raw",
        PayloadViewMode::Pretty => "pretty",
        PayloadViewMode::Render => "render",
    }
}

fn payload_mode_from_str(s: &str) -> PayloadViewMode {
    match s {
        "raw" => PayloadViewMode::Raw,
        "render" => PayloadViewMode::Render,
        _ => PayloadViewMode::Pretty,
    }
}

/// Replaces 1-based inclusive line range `start_line..=end_line` in `content` with `replacement`
/// (matches `views::markdown_doc::replace_source_lines` so `save_active_tab` commits inline edits).
fn replace_source_lines_for_save(
    content: &str,
    start_line: usize,
    end_line: usize,
    replacement: &str,
) -> String {
    let had_trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let s = start_line.saturating_sub(1).min(lines.len());
    let e = end_line.min(lines.len()).max(s);
    let rep_lines: Vec<String> = if replacement.is_empty() {
        Vec::new()
    } else {
        replacement.lines().map(ToOwned::to_owned).collect()
    };
    lines.splice(s..e, rep_lines);
    let mut out = lines.join("\n");
    if had_trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Formats up to `cap` bytes into a canonical 16-column offset + hex + ASCII dump.
pub(crate) fn format_hex_dump(bytes: &[u8], cap: usize) -> String {
    use std::fmt::Write;
    let slice = &bytes[..bytes.len().min(cap)];
    let mut out = String::with_capacity(slice.len() * 4 + 64);
    for (i, chunk) in slice.chunks(16).enumerate() {
        let offset = i * 16;
        let _ = write!(out, "{offset:08x}  ");
        for j in 0..16 {
            if let Some(&b) = chunk.get(j) {
                let _ = write!(out, "{b:02x} ");
            } else {
                out.push_str("   ");
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    if bytes.len() > cap {
        let _ = writeln!(out, "... ({} more bytes truncated)", bytes.len() - cap);
    }
    out
}

/// Extracts the first JavaScript / `.plugin` code block from an AI assistant reply.
///
/// Recognizes ```` ```js ```` / ```` ```javascript ```` / ```` ```mjs ```` / ```` ```plugin ```` /
/// bare fences whose body exports `manifest` or a hook function, and reads an optional first-line
/// `// plugin: name.plugin` (or `.js`) directive for the target filename (defaults to
/// `ai-plugin.plugin`).
pub fn extract_ai_plugin_draft(content: &str) -> Option<AiPluginDraft> {
    let mut rest = content;
    while let Some(open) = rest.find("```") {
        let after_open = &rest[open + 3..];
        let Some(newline_rel) = after_open.find('\n') else {
            break;
        };
        let lang = after_open[..newline_rel].trim().to_ascii_lowercase();
        let is_js = matches!(lang.as_str(), "" | "js" | "javascript" | "mjs" | "jsx" | "plugin");
        let body_start = open + 3 + newline_rel + 1;
        let tail = &rest[body_start..];
        let Some(close_rel) = tail.find("```") else {
            break;
        };
        let block = tail[..close_rel].trim_end_matches(['\r', '\n']);
        if is_js
            && (block.contains("export const manifest") || block.contains("export function"))
        {
            let file_name = extract_plugin_file_name(block);
            return Some(AiPluginDraft {
                file_name,
                source: format!("{block}\n"),
            });
        }
        rest = &rest[body_start + close_rel + 3..];
    }
    None
}

fn extract_plugin_file_name(block: &str) -> String {
    for line in block.lines().take(6) {
        let trimmed = line.trim();
        let Some(comment) = trimmed.strip_prefix("//") else {
            continue;
        };
        let inner = comment.trim();
        let lower = inner.to_ascii_lowercase();
        let candidate = if lower.starts_with("plugin:") {
            inner.get(7..)
        } else if lower.starts_with("@plugin:") {
            inner.get(8..)
        } else if lower.starts_with("file:") {
            inner.get(5..)
        } else {
            None
        };
        if let Some(raw) = candidate {
            let raw = raw.trim().trim_matches(['`', '"', '\'']).trim();
            if raw.is_empty() {
                continue;
            }
            let cleaned = raw
                .trim_end_matches("/index.js")
                .trim_end_matches("\\index.js")
                .trim_end_matches("/plugin.js")
                .trim_end_matches("\\plugin.js");
            let base = cleaned.rsplit(['/', '\\']).next().unwrap_or(cleaned).trim();
            if base.is_empty() {
                continue;
            }
            let stem = base
                .strip_suffix(".plugin")
                .or_else(|| base.strip_suffix(".PLUGIN"))
                .or_else(|| base.strip_suffix(".js"))
                .or_else(|| base.strip_suffix(".JS"))
                .unwrap_or(base)
                .trim();
            if stem.is_empty() {
                continue;
            }
            return format!("{stem}.plugin");
        }
    }
    "ai-plugin.plugin".to_owned()
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn prune_nested_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut unique: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !unique.contains(p) {
            unique.push(p.clone());
        }
    }
    unique.sort_by_key(|p| p.components().count());
    let mut out: Vec<PathBuf> = Vec::new();
    for p in unique {
        if !out.iter().any(|anc| p.starts_with(anc)) {
            out.push(p);
        }
    }
    out
}

fn collect_http_files_into(nodes: &[FileTreeNode], out: &mut Vec<PathBuf>) {
    for node in nodes {
        if node.is_dir {
            collect_http_files_into(&node.children, out);
        } else if node.is_http_file {
            out.push(node.path.clone());
        }
    }
}

/// Formats a display file name from a path.
pub fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

/// Interprets a byte slice truncated at a fixed byte cap as UTF-8, trimming an
/// incomplete trailing multi-byte sequence so valid UTF-8 never degrades into hex.
fn utf8_prefix_str(slice: &[u8]) -> Option<&str> {
    if slice.contains(&0) {
        return None;
    }
    match std::str::from_utf8(slice) {
        Ok(s) => Some(s),
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&slice[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

const HEX_PREVIEW_MAX_BYTES: usize = 1024;
const TEXT_PREVIEW_MAX_BYTES: usize = 16 * 1024;

/// Returns `true` iff a request body is UTF-8 and fits inside [`MAX_INLINE_EDIT_BYTES`].
pub fn is_inline_editable_body(body: &RequestBody) -> bool {
    matches!(body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)
}

/// Splits a UTF-8 HTTP request editor string using earliest CRLFCRLF or LFLF boundary.
fn extract_header_value_ci(head: &str, name_lower: &str) -> Option<String> {
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name_lower)
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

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

    if body.is_empty() {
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
        let rendered = match utf8_prefix_str(slice) {
            Some(text) => format!("{text}\n... (已截断)"),
            None => format_hex_preview(slice, HEX_PREVIEW_MAX_BYTES),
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

    // Pretty mode with single-pass decompression + size cap guard (no double decompression).
    if let Some(decompressed) =
        decompress_body_prefix(body, content_encoding, MAX_INLINE_EDIT_BYTES + 1)
    {
        if decompressed.len() > MAX_INLINE_EDIT_BYTES {
            let notice = "解压后报文体超过 512 KiB，已启用截断预览".to_owned();
            let slice = &decompressed[..TEXT_PREVIEW_MAX_BYTES.min(decompressed.len())];
            let rendered = match utf8_prefix_str(slice) {
                Some(text) => format!("{text}\n... (已截断)"),
                None => format_hex_preview(slice, HEX_PREVIEW_MAX_BYTES),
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
            format_pretty_message(raw_head, &decompressed, content_type, None),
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
        format_pretty_message(raw_head, body, content_type, None),
        None,
    )
}

/// Builds the full URL string for a History summary row.
pub fn format_history_url(summary: &HistorySummary) -> String {
    let query = summary.query.strip_prefix('?').unwrap_or(&summary.query);
    if summary.path.starts_with("http://") || summary.path.starts_with("https://") {
        return if query.is_empty() || summary.path.contains('?') {
            summary.path.clone()
        } else {
            format!("{}?{query}", summary.path)
        };
    }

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
    if summary.path == "*" {
        return if query.is_empty() {
            format!("{}://{authority}", summary.scheme)
        } else {
            format!("{}://{authority}?{query}", summary.scheme)
        };
    }
    let base = if summary.path.is_empty() {
        format!("{}://{authority}/", summary.scheme)
    } else if summary.path.starts_with('/') {
        format!("{}://{authority}{}", summary.scheme, summary.path)
    } else {
        format!("{}://{authority}/{}", summary.scheme, summary.path)
    };
    if query.is_empty() {
        base
    } else {
        format!("{base}?{query}")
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
    let fallback_target = if detail.summary.query.is_empty() {
        detail.summary.path.clone()
    } else {
        let q = detail
            .summary
            .query
            .strip_prefix('?')
            .unwrap_or(&detail.summary.query);
        format!("{}?{q}", detail.summary.path)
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
            .unwrap_or(fallback_target),
        version: parsed
            .as_ref()
            .map(|p| format!("HTTP/1.{}", p.minor_version))
            .unwrap_or_else(|| "HTTP/1.1".to_owned()),
        host_header: parsed.as_ref().and_then(|p| p.framing.host_header.clone()),
        content_length: match &parsed {
            Some(p) => p.framing.content_length,
            None => (!body_bytes.is_empty()).then_some(body_bytes.len()),
        },
        is_chunked: parsed.as_ref().is_some_and(|p| p.framing.is_chunked),
        keep_alive: parsed.as_ref().is_some_and(|p| p.keep_alive),
    };
    to_curl_command(&target, &req)
}

fn parse_raw_header_pairs(raw_head: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw_head);
    let mut lines = text.split('\n');
    let _start_line = lines.next();
    let mut out = Vec::new();
    for line in lines {
        let trimmed = line.trim_end_matches('\r');
        if let Some((name, val)) = trimmed.split_once(':') {
            let k = name.trim();
            if !k.is_empty() {
                out.push((k.to_owned(), val.trim().to_owned()));
            }
        }
    }
    out
}

fn apply_selection_replace_on_buffer(
    buf: &mut String,
    canvas: &mut FileTabState,
    range: &std::ops::Range<usize>,
    expected: &str,
    replacement: &str,
) -> bool {
    if buf.get(range.clone()) != Some(expected) {
        return false;
    }
    if canvas.undo_stack.len() >= 200 {
        canvas.undo_stack.remove(0);
    }
    canvas.undo_stack.push(EditorSnapshot {
        content: buf.clone(),
        cursor: canvas.cursor,
        anchor: canvas.anchor,
    });
    canvas.redo_stack.clear();
    let norm = replacement.replace("\r\n", "\n").replace('\r', "\n");
    buf.replace_range(range.clone(), &norm);
    canvas.anchor = range.start;
    canvas.cursor = range.start + norm.len();
    canvas.preferred_col = None;
    canvas.find.cache_valid = false;
    canvas.pending_focus_editor = true;
    true
}

fn parse_request_start_line(head_text: &str) -> (String, String) {
    let first = head_text.lines().next().unwrap_or("").trim();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    (method, target)
}

fn parse_status_reason(raw_head: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw_head);
    let first = text.lines().next().unwrap_or("").trim();
    let mut parts = first.splitn(3, ' ');
    let _ver = parts.next();
    let _code = parts.next();
    parts.next().unwrap_or("OK").trim().to_owned()
}

fn parse_status_code_from_head(raw_head: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(raw_head);
    let first = text.lines().next()?.trim();
    let mut parts = first.split_whitespace();
    let ver = parts.next()?;
    if !ver.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn parse_host_port_value(raw: &str, default_port: u16) -> (String, u16) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((ipv6, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return (ipv6.to_owned(), port);
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (host.trim().to_owned(), port);
    }
    (trimmed.to_owned(), default_port)
}

/// Parses either a `.http` document (with `### target: ...` metadata) or raw HTTP/1.x request text
/// into an [`HttpFileDoc`] suitable for opening in Repeater or handing to a plugin action.
pub(crate) fn parse_raw_http_request_to_doc(
    raw_text: &str,
    fallback_target: Option<TargetEndpoint>,
) -> Option<HttpFileDoc> {
    if raw_text.trim().is_empty() {
        return None;
    }
    if let Ok(doc) = parse_http_file(raw_text) {
        return Some(doc);
    }

    let (head_text, body_text) = split_head_and_body_str(raw_text);
    let first_line = head_text.lines().find(|l| !l.trim().is_empty())?.trim();
    if first_line.starts_with("HTTP/") {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let req_target = parts.next().unwrap_or("/");
    let headers = parse_raw_header_pairs(head_text.as_bytes());

    // Resolve target endpoint from absolute-form request URI, `Host:` header, or fallback target.
    let target = if let Some((scheme, rest)) = req_target
        .strip_prefix("https://")
        .map(|r| ("https", r))
        .or_else(|| req_target.strip_prefix("http://").map(|r| ("http", r)))
    {
        let authority = rest.split('/').next().unwrap_or(rest);
        let default_port = if scheme == "https" { 443 } else { 80 };
        let (host, port) = parse_host_port_value(authority, default_port);
        TargetEndpoint {
            scheme: scheme.to_owned(),
            host: if host.is_empty() {
                fallback_target
                    .as_ref()
                    .map(|t| t.host.clone())
                    .unwrap_or_else(|| "example.com".to_owned())
            } else {
                host
            },
            port,
        }
    } else if let Some((_, host_val)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("host"))
    {
        let scheme = fallback_target
            .as_ref()
            .map(|t| t.scheme.clone())
            .unwrap_or_else(|| {
                if host_val.ends_with(":80") {
                    "http".to_owned()
                } else {
                    "https".to_owned()
                }
            });
        let default_port = fallback_target
            .as_ref()
            .map(|t| t.port)
            .unwrap_or(if scheme == "http" { 80 } else { 443 });
        let (host, port) = parse_host_port_value(host_val, default_port);
        TargetEndpoint { scheme, host, port }
    } else if let Some(fb) = fallback_target {
        fb
    } else {
        TargetEndpoint {
            scheme: "https".to_owned(),
            host: "example.com".to_owned(),
            port: 443,
        }
    };

    Some(HttpFileDoc {
        target,
        auto_content_length: true,
        head_text,
        body: RequestBody::Utf8(body_text),
    })
}

pub(crate) fn http_doc_to_action_request(doc: &HttpFileDoc) -> ActionRequestData {
    let (method, target_str) = parse_request_start_line(&doc.head_text);
    let (path, query) = match target_str.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target_str, String::new()),
    };
    let headers = parse_raw_header_pairs(doc.head_text.as_bytes());
    let body: std::sync::Arc<[u8]> = match &doc.body {
        RequestBody::Utf8(s) => std::sync::Arc::from(s.as_bytes()),
        RequestBody::RawBytes(b) => std::sync::Arc::from(b.as_slice()),
    };
    ActionRequestData {
        scheme: doc.target.scheme.clone(),
        host: doc.target.host.clone(),
        port: doc.target.port,
        method,
        path,
        query,
        headers,
        body,
    }
}

pub(crate) fn parse_raw_http_response_to_action_data(raw: &[u8]) -> Option<ActionResponseData> {
    if raw.is_empty() {
        return None;
    }
    let (head_bytes, body_bytes) = split_head_and_body(raw).unwrap_or((raw, &[]));
    let status = parse_status_code_from_head(head_bytes)?;
    let reason = parse_status_reason(head_bytes);
    let headers = parse_raw_header_pairs(head_bytes);
    let content_encoding = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.clone());
    Some(ActionResponseData {
        status,
        reason,
        headers,
        body: std::sync::Arc::from(body_bytes),
        content_encoding,
    })
}

fn resolve_safe_workspace_file(workspace_root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    use std::path::Component;
    let trimmed = relative_path.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("相对路径不能为空".to_owned());
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("不允许访问工作区外路径: {relative_path}"));
            }
        }
    }
    let canon_root =
        fs::canonicalize(workspace_root).map_err(|e| format!("无法解析工作区根目录: {e}"))?;
    let full = canon_root.join(&clean);
    if !full.exists() {
        return Err(format!("文件不存在: {}", clean.display()));
    }
    let canon_full = fs::canonicalize(&full).map_err(|e| format!("无法解析目标路径: {e}"))?;
    if !canon_full.starts_with(&canon_root) {
        return Err(format!("符号链接逃逸工作区被拒绝: {relative_path}"));
    }
    Ok(canon_full)
}

/// Flattens JSON header objects (`string` or `string[]`) into `(name, value)` pairs.
pub fn flatten_json_headers(
    map: &HashMap<String, serde_json::Value>,
) -> Vec<(String, String)> {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut out = Vec::new();
    for k in keys {
        match &map[k] {
            serde_json::Value::String(s) => out.push((k.clone(), s.clone())),
            serde_json::Value::Array(arr) => {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        out.push((k.clone(), s.to_owned()));
                    } else if !v.is_null() {
                        out.push((k.clone(), v.to_string()));
                    }
                }
            }
            serde_json::Value::Null => {}
            other => out.push((k.clone(), other.to_string())),
        }
    }
    out
}

struct NormalizedRequestFields {
    scheme: String,
    host: String,
    port: u16,
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn normalized_request_fields(req: &PluginUiRequestRef) -> NormalizedRequestFields {
    let scheme = req
        .scheme
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https")
        .to_ascii_lowercase();
    let host = req
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("example.com")
        .to_owned();
    let port = req
        .port
        .unwrap_or(if scheme == "http" { 80 } else { 443 });
    let method = req
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let raw_path = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (
            p.to_owned(),
            req.query
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| q.to_owned()),
        ),
        None => (raw_path.to_owned(), req.query.clone().unwrap_or_default()),
    };
    let headers = flatten_json_headers(&req.headers);
    let body = req.body.as_deref().unwrap_or("").as_bytes().to_vec();
    NormalizedRequestFields {
        scheme,
        host,
        port,
        method,
        path,
        query,
        headers,
        body,
    }
}

/// Builds a full URL string for a [`PluginUiRequestRef`].
pub fn url_from_request_ref(req: &PluginUiRequestRef) -> String {
    let r = normalized_request_fields(req);
    format_request_url(&r.scheme, &r.host, r.port, &r.path, &r.query)
}

fn request_ref_to_repeater_spec(req: &PluginUiRequestRef) -> NewRepeaterSpec {
    let r = normalized_request_fields(req);
    NewRepeaterSpec {
        scheme: r.scheme,
        host: r.host,
        port: r.port,
        method: r.method,
        path: r.path,
        query: r.query,
        headers: r.headers,
        body: r.body,
        name: req.name.clone(),
    }
}

fn request_ref_to_action_data(req: &PluginUiRequestRef) -> ActionRequestData {
    let r = normalized_request_fields(req);
    ActionRequestData {
        scheme: r.scheme,
        host: r.host,
        port: r.port,
        method: r.method,
        path: r.path,
        query: r.query,
        headers: r.headers,
        body: Arc::from(r.body),
    }
}

/// Builds a shell-safe `curl` command from a [`PluginUiRequestRef`].
pub fn build_curl_from_request_ref(req: &PluginUiRequestRef) -> String {
    let r = normalized_request_fields(req);
    let target = TargetEndpoint {
        scheme: r.scheme,
        host: r.host.clone(),
        port: r.port,
    };
    let combined = combine_path_and_query(&r.path, &r.query);
    let mut head = format!("{} {combined} HTTP/1.1\r\n", r.method);
    let mut host_header: Option<String> = None;
    for (k, v) in &r.headers {
        if k.eq_ignore_ascii_case("host") {
            host_header = Some(v.clone());
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if host_header.is_none() {
        head.push_str("Host: ");
        head.push_str(&r.host);
        head.push_str("\r\n");
        host_header = Some(r.host);
    }
    let raw_req = RawHttpRequest {
        raw_head: head.into_bytes(),
        content_length: (!r.body.is_empty()).then_some(r.body.len()),
        body: r.body,
        method: r.method,
        target: combined,
        version: "HTTP/1.1".to_owned(),
        host_header,
        is_chunked: false,
        keep_alive: true,
    };
    to_curl_command(&target, &raw_req)
}

fn format_plugin_item_context_for_ai(ctx: &PluginUiItemContext) -> (String, String) {
    let mut sections = Vec::new();
    let mut label = ctx
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();

    if let Some(req) = ctx.request.as_ref() {
        let r = normalized_request_fields(req);
        let url = format_request_url(&r.scheme, &r.host, r.port, &r.path, &r.query);
        if label.is_empty() {
            label = format!("{} {}{}", r.method, r.host, r.path);
        }
        let mut s = format!(
            "=== Plugin Request ({url}) ===\n{} {} HTTP/1.1\n",
            r.method,
            combine_path_and_query(&r.path, &r.query)
        );
        for (k, v) in &r.headers {
            s.push_str(&format!("{k}: {v}\n"));
        }
        if !r.body.is_empty() {
            s.push('\n');
            s.push_str(&String::from_utf8_lossy(&r.body));
        }
        sections.push(s);
    }
    if let Some(resp) = ctx.response.as_ref() {
        let status = resp.status.unwrap_or(200);
        let reason = resp.reason.as_deref().unwrap_or("OK");
        let mut s = format!("=== Plugin Response ===\nHTTP/1.1 {status} {reason}\n");
        for (k, v) in flatten_json_headers(&resp.headers) {
            s.push_str(&format!("{k}: {v}\n"));
        }
        if let Some(body) = resp.body.as_deref().filter(|b| !b.is_empty()) {
            s.push('\n');
            s.push_str(body);
        }
        sections.push(s);
    }
    if let Some(text) = ctx.text.as_deref().filter(|s| !s.trim().is_empty()) {
        sections.push(format!("=== Plugin Detail ===\n{text}"));
    }
    if label.is_empty() {
        label = ctx
            .url
            .clone()
            .or_else(|| ctx.host.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "插件上下文".to_owned());
    }
    let payload = if sections.is_empty() {
        ctx.url
            .clone()
            .or_else(|| ctx.host.clone())
            .unwrap_or_else(|| label.clone())
    } else {
        sections.join("\n\n")
    };
    (label, payload)
}

/// Strips the Win32 extended-length verbatim path prefix (`\\?\` or `\\?\UNC\`) before passing a
/// canonicalized path to `explorer.exe` or `ShellExecuteW`, which reject verbatim prefixes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn strip_windows_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    }
}

#[cfg(target_os = "windows")]
fn win32_shell_open(target: &str) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_utf16().chain([0]).collect();
    // SAFETY: `verb` and `file` are NUL-terminated UTF-16 buffers valid for the duration of the call.
    let rc = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as usize;
    if rc > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed (code={rc})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floatsuite_core::storage::HistorySummary;

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_unc_and_plain_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\demo\my file.http")),
            r"C:\Users\demo\my file.http"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\a.txt")),
            r"\\server\share\a.txt"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new("/tmp/plain.txt")),
            "/tmp/plain.txt"
        );
    }

    #[test]
    fn extract_ai_plugin_draft_reads_js_fence_and_plugin_filename_directive() {
        let reply = "说明文字\n\n```js\n// plugin: header-tagger.js\nexport const manifest = { id: \"header-tagger\" };\nexport function onRequest(req) { return undefined; }\n```\n\n结束。";
        let draft = extract_ai_plugin_draft(reply).expect("plugin draft");
        assert_eq!(draft.file_name, "header-tagger.plugin");
        assert!(draft.source.starts_with("// plugin: header-tagger.js\n"));
        assert!(draft.source.contains("export const manifest"));
        assert!(draft.source.ends_with('\n'));

        let dot_plugin = "```plugin\n// plugin: dashboard.plugin\nexport const manifest = { id: \"dashboard\" };\nexport function render(ctx) { return { children: [] }; }\n```";
        let draft = extract_ai_plugin_draft(dot_plugin).expect(".plugin draft");
        assert_eq!(draft.file_name, "dashboard.plugin");

        let no_directive = "```javascript\nexport function onResponse(req, res) { return { tags: [\"ai\"] }; }\n```";
        let draft = extract_ai_plugin_draft(no_directive).expect("default file name");
        assert_eq!(draft.file_name, "ai-plugin.plugin");

        let with_path = "```js\n// @plugin: ../evil/../my-plugin\nimport x from 'y';\nexport const manifest = {};\n```";
        let draft = extract_ai_plugin_draft(with_path).expect("sanitized path directive");
        assert_eq!(draft.file_name, "my-plugin.plugin");

        assert!(extract_ai_plugin_draft("只有普通文字，没有代码块").is_none());
        assert!(extract_ai_plugin_draft("```python\nprint('export const manifest')\n```").is_none());
        assert!(
            extract_ai_plugin_draft("```js\nconst notAPlugin = 1;\n```").is_none(),
            "plain JS without manifest/hook exports is not treated as a plugin"
        );
    }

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
            tags: Vec::new(),
            note: String::new(),
        }
    }

    #[test]
    fn stale_history_summaries_request_id_is_ignored() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        app.active_history_req_id = 5;
        let ws_gen = app.workspace_gen;
        app.backend
            .inject_event_for_test(BackendEvent::HistorySummaries {
                workspace_gen: ws_gen,
                request_id: 4,
                rows: vec![sample_summary(1, "stale.example")],
            });
        app.poll_backend();
        assert!(app.history.rows.is_empty());

        app.backend
            .inject_event_for_test(BackendEvent::HistorySummaries {
                workspace_gen: ws_gen,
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
        assert!(file.rich_preview.is_some());
        file.content = "corrupted overwrite".to_owned();

        app.save_active_tab();
        assert_eq!(fs::read(&bin_path).expect("read original"), original);

        // Truly unreadable / missing file still records an error and refuses overwrite.
        let missing_path = dir.path().join("missing.txt");
        app.open_file_tab(missing_path.clone());
        let missing_active = app.active_tab_id.expect("missing active tab");
        let missing_id = match app.tabs.iter().find(|t| t.id == missing_active).unwrap().kind {
            TabKind::File(id) => id,
            other => panic!("expected file tab, got {other:?}"),
        };
        let mf = app.files.get(&missing_id).expect("missing file state");
        assert!(mf.load_failed && mf.error.is_some() && mf.rich_preview.is_none());
        app.save_active_tab();
        assert!(!missing_path.exists());
    }

    #[test]
    fn repeater_rejects_invalid_ports_and_defaults_empty_port() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        app.new_repeater_tab();
        let rep_id = *app.repeaters.keys().next().expect("repeater id");

        for bad_port in ["0", "abc", "99999", "+443", "-80"] {
            let rep = app.repeaters.get_mut(&rep_id).expect("rep");
            rep.port = bad_port.to_owned();
            rep.error = None;
            assert!(
                rep.compute_dirty(),
                "invalid port {bad_port:?} must mark repeater dirty"
            );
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

    #[test]
    fn repeater_save_blocks_invalid_port_and_preserves_file_on_disk() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let http_path = dir.path().join("check.http");
        let original = "# @target https://api.example.com:8443\n# @auto-content-length true\nGET /v1/ping HTTP/1.1\nHost: api.example.com\n\n";
        fs::write(&http_path, original).expect("write .http");

        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        app.open_repeater_file(http_path.clone());
        let rep_id = *app.repeaters.keys().next().expect("repeater id");

        for bad_port in ["abc", "0", "+443", "70000"] {
            let rep = app.repeaters.get_mut(&rep_id).expect("rep");
            rep.port = bad_port.to_owned();
            rep.dirty = rep.compute_dirty();
            assert!(rep.dirty, "bad port {bad_port:?} must be dirty");
            app.save_active_tab();
            assert_eq!(
                fs::read_to_string(&http_path).expect("read .http"),
                original,
                "invalid port {bad_port:?} must not overwrite file"
            );
            let rep = app.repeaters.get(&rep_id).expect("rep");
            assert!(
                rep.error.as_deref().is_some_and(|e| e.contains("无效端口号")),
                "expected port error for {bad_port:?}, got {:?}",
                rep.error
            );
            assert!(!rep.error_is_send);
        }
    }

    #[test]
    fn repeater_mark_saved_syncs_body_when_inline_grows_past_512kib() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let http_path = dir.path().join("grow.http");
        let initial = "# @target https://api.example.com:443\n# @auto-content-length true\nPOST /big HTTP/1.1\nHost: api.example.com\n\nsmall";
        fs::write(&http_path, initial).expect("write initial .http");

        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        app.open_repeater_file(http_path.clone());
        let rep_id = *app.repeaters.keys().next().expect("repeater id");

        let huge_body = "A".repeat(MAX_INLINE_EDIT_BYTES + 2048);
        {
            let rep = app.repeaters.get_mut(&rep_id).expect("rep");
            assert!(rep.is_inline_editable());
            rep.raw_editor = format!("POST /big HTTP/1.1\nHost: api.example.com\n\n{huge_body}");
            rep.dirty = rep.compute_dirty();
            assert!(rep.dirty);
        }

        app.save_active_tab();

        let rep = app.repeaters.get(&rep_id).expect("rep");
        assert!(!rep.dirty);
        assert!(!rep.is_inline_editable());
        assert_eq!(rep.body, RequestBody::Utf8(huge_body.clone()));
        assert!(rep.body_preview_notice.is_some());
        assert!(!rep.body_preview_text.is_empty());
        assert_eq!(rep.raw_editor, rep.head_text);
        let on_disk = fs::read_to_string(&http_path).expect("read saved .http");
        assert!(on_disk.ends_with(&huge_body));
    }

    #[test]
    fn format_history_url_handles_options_star_and_non_slash_paths() {
        let mut s = sample_summary(1, "api.example.com");
        s.path = "*".to_owned();
        assert_eq!(format_history_url(&s), "https://api.example.com");

        s.port = 8443;
        assert_eq!(format_history_url(&s), "https://api.example.com:8443");

        s.port = 443;
        s.path = "v1/items".to_owned();
        assert_eq!(format_history_url(&s), "https://api.example.com/v1/items");

        s.path = "".to_owned();
        assert_eq!(format_history_url(&s), "https://api.example.com/");

        s.path = "https://other.example/x".to_owned();
        s.query = "a=1".to_owned();
        assert_eq!(format_history_url(&s), "https://other.example/x?a=1");
    }

    #[test]
    fn build_history_curl_uses_parsed_content_length_and_handles_options_star() {
        let mut s = sample_summary(1, "api.example.com");
        s.method = "OPTIONS".to_owned();
        s.path = "*".to_owned();
        let detail = HistoryDetail {
            summary: s,
            request_raw: b"OPTIONS * HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
            response_content_encoding: None,
        };
        let curl = build_history_curl(&detail);
        assert!(curl.contains("-X OPTIONS"), "unexpected curl: {curl}");
        assert!(curl.contains("--request-target '*'"), "unexpected curl: {curl}");
        assert!(!curl.contains("--data"), "GET/OPTIONS without body must not emit --data: {curl}");
    }

    #[test]
    fn utf8_multibyte_over_512kib_truncates_on_char_boundary_not_hex() {
        // 3-byte Chinese char repeated so byte TEXT_PREVIEW_MAX_BYTES (16384 % 3 == 1) falls
        // right in the middle of a multi-byte UTF-8 sequence.
        let chinese_body = "中".repeat((MAX_INLINE_EDIT_BYTES / 3) + 100);
        assert!(chinese_body.len() > MAX_INLINE_EDIT_BYTES);
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8";

        for mode in [PayloadViewMode::Raw, PayloadViewMode::Pretty] {
            let (text, notice) = format_head_and_body_preview(
                head,
                chinese_body.as_bytes(),
                Some("application/json; charset=utf-8"),
                None,
                mode,
            );
            assert!(notice.is_some());
            assert!(
                text.contains("中中中"),
                "expected Chinese UTF-8 preview in {mode:?}, got prefix: {:?}",
                &text[..text.len().min(120)]
            );
            assert!(text.ends_with("... (已截断)"));
            assert!(!text.contains("0000  e4 b8 ad"), "must not degrade into hex dump");
        }
    }

    #[test]
    fn preview_caches_avoid_redundant_formatting_for_history_and_repeater() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        let detail = HistoryDetail {
            summary: sample_summary(42, "api.example.com"),
            request_raw: b"POST /v1/data HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/json\r\n\r\n{\"a\":1}".to_vec(),
            response_raw: b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}".to_vec(),
            response_content_encoding: None,
        };
        app.history.selected_id = Some(42);
        app.history.selected_detail = Some(detail);
        app.history.req_view = PayloadViewMode::Pretty;
        app.history.resp_view = PayloadViewMode::Pretty;

        app.sync_history_inspector();
        assert_eq!(app.history.preview_format_count, 2);
        // Steady-state repeated call does zero formatting.
        app.sync_history_inspector();
        assert_eq!(app.history.preview_format_count, 2);
        // Switching only resp_view to Raw formats ONLY response (+1), never request.
        app.history.resp_view = PayloadViewMode::Raw;
        app.sync_history_inspector();
        assert_eq!(app.history.preview_format_count, 3);
        // Switching resp_view back to Pretty hits cache (+0).
        app.history.resp_view = PayloadViewMode::Pretty;
        app.sync_history_inspector();
        assert_eq!(app.history.preview_format_count, 3);

        // Repeater preview cache test
        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_owned(),
                host: "api.example.com".to_owned(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "GET / HTTP/1.1\nHost: api.example.com".to_owned(),
            body: RequestBody::Utf8(String::new()),
        };
        let mut rep = RepeaterTabState::from_doc(None, doc);
        rep.history.push(RepeaterHistoryItem {
            status_code: 200,
            duration_ms: 10,
            response_len: 40,
            raw_response: Some(RawHttpResponse {
                raw_head: b"HTTP/1.1 200 OK\r\nContent-Type: application/json".to_vec(),
                body: br#"{"cached":true}"#.to_vec(),
                status_code: 200,
                reason: "OK".to_owned(),
                content_type: Some("application/json".to_owned()),
                content_encoding: None,
                is_chunked: false,
                keep_alive: false,
                is_upgrade_101: false,
                truncated: false,
            }),
            error: None,
        });
        rep.history_index = Some(0);
        rep.view_mode = PayloadViewMode::Pretty;
        rep.sync_response_view();
        assert_eq!(rep.preview_format_count, 1);
        rep.sync_response_view();
        assert_eq!(rep.preview_format_count, 1);
        rep.view_mode = PayloadViewMode::Raw;
        rep.sync_response_view();
        assert_eq!(rep.preview_format_count, 2);
        rep.view_mode = PayloadViewMode::Pretty;
        rep.sync_response_view();
        assert_eq!(rep.preview_format_count, 2);
    }

    #[test]
    fn open_workspace_store_failure_preserves_existing_workspace_and_store() {
        let good_dir = tempfile::tempdir().expect("good workspace");
        let bad_dir = tempfile::tempdir().expect("bad workspace");
        // Make `.floatsuite/history.flow` a directory so `HistoryStore::open` fails.
        fs::create_dir_all(bad_dir.path().join(".floatsuite/history.flow"))
            .expect("create blocking history.flow dir");

        let mut app = FloatSuiteApp::new_headless_for_test(Some(good_dir.path().to_path_buf()));
        let orig_root = app.workspace.as_ref().expect("orig ws").root.clone();
        let orig_store = app.backend.history_store().expect("orig store");
        app.backend.set_intercept_enabled(true);

        let err = app
            .open_workspace(bad_dir.path().to_path_buf())
            .expect_err("open_workspace should fail when history.flow cannot be opened");
        assert!(err.contains("打开历史数据库失败"), "unexpected error: {err}");
        assert_eq!(
            app.workspace.as_ref().expect("ws preserved").root,
            orig_root
        );
        let after_store = app.backend.history_store().expect("store preserved");
        assert!(std::sync::Arc::ptr_eq(&orig_store, &after_store));
    }

    #[test]
    fn tabs_support_rename_pin_grouping_and_closing_history_and_proxy() {
        let dir = tempfile::tempdir().expect("ws");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

        // Default workspace tab is `history.flow`.
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].title, "history.flow");
        let hist_id = app.tabs[0].id;

        app.open_proxy_tab();
        let proxy_id = app.active_tab_id.expect("proxy tab");
        app.new_repeater_tab();
        let rep_id = app.active_tab_id.expect("repeater tab");
        assert_eq!(app.tabs.len(), 3);

        // Pinning repeater moves it to the left-aligned pinned prefix.
        app.toggle_pin_tab(rep_id);
        assert_eq!(app.tabs[0].id, rep_id);
        assert!(app.tabs[0].pinned);

        // Pinned tab cannot be closed via close_tab; history & proxy can be closed.
        app.close_tab(rep_id);
        assert!(app.tabs.iter().any(|t| t.id == rep_id));
        app.close_tab(hist_id);
        assert!(!app.tabs.iter().any(|t| t.id == hist_id));
        app.close_tab(proxy_id);
        assert!(!app.tabs.iter().any(|t| t.id == proxy_id));
        assert_eq!(app.tabs.len(), 1);

        // Reopening history.flow works cleanly and renaming updates custom_title.
        app.open_path(dir.path().join(".floatsuite/history.flow"));
        let reopened_hist_id = app.active_tab_id.expect("reopened history");
        assert!(app.rename_tab(reopened_hist_id, "登录流量"));
        assert_eq!(
            app.tabs
                .iter()
                .find(|t| t.id == reopened_hist_id)
                .map(|t| (t.title.as_str(), t.custom_title)),
            Some(("登录流量", true))
        );
        assert!(!app.rename_tab(reopened_hist_id, "   "));

        // Close all unpinned tabs keeps pinned repeater tab alive.
        app.close_unpinned_tabs();
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].id, rep_id);

        // Unpinning allows closing.
        app.toggle_pin_tab(rep_id);
        assert!(!app.tabs[0].pinned);
        app.close_tab(rep_id);
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn apply_plugin_action_effects_handles_repeater_open_save_and_sandbox_rejection() {
        let dir = tempfile::tempdir().expect("ws");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

        // 1) openRepeater + copy + notify
        app.apply_plugin_action_effects(
            "demo",
            "decode",
            None,
            None,
            ActionEffects {
                notify: Some("ok-decoded".to_owned()),
                copy: Some("copied-code".to_owned()),
                replace_repeater: None,
                replace_proxy: None,
                open_repeater: Some(floatsuite_plugin::NewRepeaterSpec {
                    scheme: "https".to_owned(),
                    host: "api.example.com".to_owned(),
                    port: 443,
                    method: "POST".to_owned(),
                    path: "/v1/decoded".to_owned(),
                    query: "k=1".to_owned(),
                    headers: vec![("X-Test".to_owned(), "1".to_owned())],
                    body: b"decoded-body".to_vec(),
                    name: Some("decoded".to_owned()),
                }),
                save_file: None,
                ..ActionEffects::default()
            },
        );
        assert_eq!(app.plugins.pending_clipboard_text.as_deref(), Some("copied-code"));
        assert_eq!(app.status_message.as_deref(), Some("ok-decoded"));
        let rep_tab_id = app.active_tab_id.expect("active repeater");
        assert!(app.repeaters.contains_key(&rep_tab_id));

        // 2) replaceRepeater in place preserves unsaved live inline body edits
        {
            let rep = app.repeaters.get_mut(&rep_tab_id).expect("rep mut");
            rep.raw_editor = format!("{}\n\nunsaved-live-body", rep.head_text);
        }
        app.apply_plugin_action_effects(
            "demo",
            "resign",
            Some(rep_tab_id),
            None,
            ActionEffects {
                replace_repeater: Some(floatsuite_plugin::RepeaterMutation {
                    query: Some("k=2".to_owned()),
                    headers: Some(floatsuite_plugin::HeaderEdit::Patch(vec![(
                        "X-Sign".to_owned(),
                        Some(vec!["abc".to_owned()]),
                    )])),
                    ..Default::default()
                }),
                ..ActionEffects::default()
            },
        );
        let rep = app.repeaters.get(&rep_tab_id).expect("rep");
        assert!(rep.head_text.contains("/v1/decoded?k=2"));
        assert!(rep.head_text.contains("X-Sign: abc"));
        assert!(
            rep.raw_editor.contains("unsaved-live-body"),
            "unsaved body edit must survive header-only replaceRepeater"
        );
        assert!(rep.dirty);

        // 3) saveFile blocks `.floatsuite/` writes
        app.apply_plugin_action_effects(
            "demo",
            "evil",
            None,
            None,
            ActionEffects {
                save_file: Some(floatsuite_plugin::SaveFileSpec {
                    relative_path: ".floatsuite/plugins/pwn.js".to_owned(),
                    bytes: b"bad".to_vec(),
                    overwrite: true,
                    open: false,
                }),
                ..ActionEffects::default()
            },
        );
        assert!(!dir.path().join(".floatsuite/plugins/pwn.js").exists());
        assert!(app.status_message.as_deref().unwrap_or("").contains("拒绝"));

        // 4) saveFile writes safe workspace file and opens it
        app.apply_plugin_action_effects(
            "demo",
            "poc",
            None,
            None,
            ActionEffects {
                save_file: Some(floatsuite_plugin::SaveFileSpec {
                    relative_path: "pocs/demo.py".to_owned(),
                    bytes: b"print('hi')\n".to_vec(),
                    overwrite: false,
                    open: true,
                }),
                ..ActionEffects::default()
            },
        );
        assert!(dir.path().join("pocs/demo.py").is_file());

        // 5) replaceSelection replaces exact byte range (not other identical occurrences),
        //    pushes an Undo snapshot, and guards against stale edits.
        {
            let rep = app.repeaters.get_mut(&rep_tab_id).expect("rep mut");
            rep.raw_editor = "POST /dup HTTP/1.1\nHost: a.test\n\ntoken=foo&other=foo".to_owned();
        }
        let first_foo = app.repeaters[&rep_tab_id]
            .raw_editor
            .find("foo")
            .expect("first foo");
        let second_foo = app.repeaters[&rep_tab_id]
            .raw_editor
            .rfind("foo")
            .expect("second foo");
        assert_ne!(first_foo, second_foo);
        app.apply_plugin_action_effects_with_selection(
            "demo",
            "encode",
            Some(rep_tab_id),
            None,
            Some(PluginSelectionTarget {
                kind: PluginSelectionTargetKind::RepeaterInline {
                    tab_id: rep_tab_id,
                    rep_id: rep_tab_id,
                },
                range: second_foo..(second_foo + 3),
                expected_text: "foo".to_owned(),
            }),
            ActionEffects {
                replace_selection: Some("Zm9v".to_owned()),
                ..Default::default()
            },
        );
        let rep = &app.repeaters[&rep_tab_id];
        assert!(rep.raw_editor.ends_with("token=foo&other=Zm9v"));
        // Step 2 (replaceRepeater) + Step 5 (replaceSelection) = 2 undo snapshots
        assert_eq!(rep.req_canvas.undo_stack.len(), 2);
        assert_eq!(rep.req_canvas.anchor, second_foo);
        assert_eq!(rep.req_canvas.cursor, second_foo + 4);

        // Stale selection target must safely skip without corrupting edits.
        app.apply_plugin_action_effects_with_selection(
            "demo",
            "stale",
            Some(rep_tab_id),
            None,
            Some(PluginSelectionTarget {
                kind: PluginSelectionTargetKind::RepeaterInline {
                    tab_id: rep_tab_id,
                    rep_id: rep_tab_id,
                },
                range: second_foo..(second_foo + 3),
                expected_text: "foo".to_owned(),
            }),
            ActionEffects {
                replace_selection: Some("WRONG".to_owned()),
                ..Default::default()
            },
        );
        assert!(app.repeaters[&rep_tab_id].raw_editor.ends_with("token=foo&other=Zm9v"));

        // 6) replaceRepeater.raw updates raw request in place
        app.apply_plugin_action_effects(
            "demo",
            "raw-replace",
            Some(rep_tab_id),
            None,
            ActionEffects {
                replace_repeater: Some(floatsuite_plugin::RepeaterMutation {
                    raw: Some("PUT /raw-path HTTP/1.1\nHost: b.test\n\nraw-body".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(app.repeaters[&rep_tab_id].head_text.starts_with("PUT /raw-path HTTP/1.1"));
        assert!(app.repeaters[&rep_tab_id].raw_editor.ends_with("raw-body"));
    }

    #[test]
    fn ai_system_prompt_covers_all_plugin_hooks_and_host_apis() {
        // 1) `AGENTS.md` (`AI_SYSTEM_PROMPT`) MUST stay a thin navigation + hard-rules layer
        //    so every AI turn starts light (~1K tokens) and pulls full specs from `~/.floatsuite/docs/`.
        let prompt_tokens = estimate_tokens(AI_SYSTEM_PROMPT);
        assert!(
            prompt_tokens < 1_800,
            "DEFAULT_AGENTS_MD must stay a thin layer (< 1800 est tokens), got {prompt_tokens}"
        );
        for core_needle in [
            "~/.floatsuite/docs/PLUGIN_SDK.md",
            "~/.floatsuite/docs/AGENT_TOOLS.md",
            "~/.floatsuite/docs/TOML_UI.md",
            "package.json",
            "get_active_context",
            "check_plugin",
            "floatsuite.cache",
            "floatsuite.task.spawn",
            "floatsuite.data",
            "read_file",
        ] {
            assert!(
                AI_SYSTEM_PROMPT.contains(core_needle),
                "thin AI_SYSTEM_PROMPT is missing core reference: {core_needle}"
            );
        }

        // 2) Detailed plugin hooks, host APIs, TOML UI schema, and tool workflows live in the
        //    auto-synced `~/.floatsuite/docs/*.md` corpus.
        let full_docs = format!(
            "{}\n{}\n{}",
            floatsuite_core::workspace::DEFAULT_PLUGIN_SDK_DOC_MD,
            floatsuite_core::workspace::DEFAULT_AGENT_TOOLS_DOC_MD,
            floatsuite_core::workspace::DEFAULT_TOML_UI_DOC_MD,
        );
        for needle in [
            // Hooks & package.json manifest
            "package.json",
            "\"floatsuite\"",
            "displayName",
            "export const manifest",
            "onRequest",
            "onResponse",
            "onAction",
            "render(ctx)",
            "onEvent",
            "getHeader(name)",
            "headerHash",
            "bodyHash",
            "bodyBytes",
            "autoContentLength",
            "replaceSelection",
            "replaceRepeater",
            "replaceProxy",
            "openRepeater",
            "saveFile",
            "requiresSelection",
            "history.request",
            "history.response",
            "proxy.request",
            "proxy.response",
            "repeater.response",
            "\"folder\"",
            "\"editor\"",
            // Cross-pool cache & per-plugin workspace data directory
            "globalThis.floatsuite",
            "floatsuite.cache",
            "setIfAbsent",
            "floatsuite.data",
            "floatsuite.data.sqlite",
            "writeJson",
            "appendJsonl",
            "readJsonl",
            "queryOne",
            // Native crypto / encoding / compress / log / TLS
            "floatsuite.crypto",
            "md5Bytes",
            "hmacSha256",
            "aesCbcDecrypt",
            "aesGcmEncrypt",
            "randomBytes",
            "floatsuite.encoding",
            "base64UrlDecode",
            "utf8Decode",
            "floatsuite.compress",
            "gzipDecompress",
            "floatsuite.log",
            "floatsuite.tls.certInfo",
            // Agent plugin check & diagnostics tools
            "check_plugin",
            "get_plugin_diagnostics",
            // Free-form layout & cross-module handoff
            "httpView",
            "contextMenu",
            "sendToAi",
            "sendToTerminal",
            "openHistory",
            "openPlugin",
            // .plugin/ directory bundle resource API
            "floatsuite.bundle",
            "readText",
            "readJson",
            // Unrestricted active network, background tasks, exec/file, history & utils
            "floatsuite.http.batch",
            "fetch(",
            "floatsuite.net.tcpSend",
            "floatsuite.dns.lookup",
            "floatsuite.task.spawn",
            "onTask",
            "floatsuite.exec",
            "floatsuite.shell",
            "floatsuite.file",
            "floatsuite.env",
            "floatsuite.history",
            "floatsuite.notice.push",
            "floatsuite.notice.update",
            "floatsuite.notice.dismiss",
            "floatsuite.badge.set",
            "floatsuite.badge.clear",
            "floatsuite.notify",
            "floatsuite.clipboard",
            "floatsuite.repeater.open",
            "floatsuite.terminal.run",
            "floatsuite.httpUtil",
            "faviconHash",
            "murmur3",
            // Plugin SDK v2 golden path
            "floatsuite.http.client",
            "tryGet",
            "tryPost",
            "floatsuite.http.replay",
            "proxy: \"direct\"",
            "\"self\"",
            "\"upstream\"",
            "socks5://",
            "async function",
            "await fetch",
            "readIdleTimeoutMs",
            "floatsuite.ui",
            "ui.refresh()",
            "taskList",
            "actions?:",
            "confirm?",
            "changeEvent",
            "floatsuite.downstream",
            "ui.dialog",
            "ui.diff",
            "ui.tree",
            "ui.barChart",
            // Visual TOML metadata spec
            "[layout.groups.",
            "[layout.fields.",
        ] {
            assert!(
                full_docs.contains(needle),
                "~/.floatsuite/docs/ corpus is missing capability: {needle}"
            );
        }
    }

    #[test]
    fn apply_plugin_host_event_queues_toast_opens_repeater_and_runs_terminal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

        app.apply_plugin_host_event(PluginHostEvent::Notify {
            plugin_id: "shiro".to_owned(),
            message: "发现默认密钥".to_owned(),
            tone: PluginUiTone::Success,
        });
        assert_eq!(app.status_message.as_deref(), Some("发现默认密钥"));
        assert_eq!(app.notices.items.len(), 1);
        assert_eq!(app.notices.unread_count(), 1);
        assert_eq!(app.notices.items[0].tone, NoticeTone::Success);
        assert!(app.notices.items[0].popup_visible);

        app.apply_plugin_host_event(PluginHostEvent::CopyClipboard {
            text: "copied-key".to_owned(),
        });
        assert_eq!(
            app.plugins.pending_clipboard_text.as_deref(),
            Some("copied-key")
        );

        let before_repeaters = app.repeaters.len();
        app.apply_plugin_host_event(PluginHostEvent::OpenRepeater(NewRepeaterSpec {
            name: Some("probe".to_owned()),
            scheme: "http".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 8080,
            method: "GET".to_owned(),
            path: "/test".to_owned(),
            query: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
        }));
        assert_eq!(app.repeaters.len(), before_repeaters + 1);

        app.apply_plugin_host_event(PluginHostEvent::RunTerminal(SendToTerminalSpec {
            command: "echo hi".to_owned(),
            run: false,
            new_tab: false,
        }));
        assert!(app.bottom_terminal_open);
    }

    #[test]
    fn workspace_gen_drops_stale_events_and_chat_session_guards_prevent_desync() {
        let ws1 = tempfile::tempdir().expect("ws1");
        let ws2 = tempfile::tempdir().expect("ws2");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(ws1.path().to_path_buf()));
        let gen1 = app.workspace_gen;

        app.open_workspace(ws2.path().to_path_buf()).expect("open ws2");
        let gen2 = app.workspace_gen;
        assert!(gen2 > gen1);

        // Wait for ws2's initial async `HistoryCount { gen2, count: 0 }` to be consumed before
        // seeding `total_count = 42`, preventing a startup race from resetting it to 0.
        app.history.total_count = usize::MAX;
        let settle_deadline = Instant::now() + Duration::from_secs(2);
        while app.history.total_count != 0 && Instant::now() < settle_deadline {
            app.poll_backend();
            std::thread::sleep(Duration::from_millis(5));
        }

        // Stale workspace_gen events from ws1 MUST be ignored in ws2.
        app.history.total_count = 42;
        app.backend
            .inject_event_for_test(BackendEvent::HistoryCount {
                workspace_gen: gen1,
                count: 999,
            });
        app.backend
            .inject_event_for_test(BackendEvent::HistoryCleared {
                workspace_gen: gen1,
            });
        app.backend
            .inject_event_for_test(BackendEvent::PluginStateChanged {
                workspace_gen: gen1,
                plugin_id: "stale-plugin".to_owned(),
                revision: 5,
            });
        app.backend
            .inject_event_for_test(BackendEvent::AiSessionsLoaded {
                workspace_gen: gen1,
                load_seq: 99,
                sessions: vec![AiSessionSummary {
                    id: 123,
                    title: "stale".to_owned(),
                    created_at: 1,
                    updated_at: 1,
                    message_count: 1,
                }],
                chat_files: Vec::new(),
                auto_select: None,
            });
        app.poll_backend();
        assert_eq!(app.history.total_count, 42);
        assert!(!app.plugin_pages.contains_key("stale-plugin"));
        assert!(app.ai.sessions.is_empty());

        // Stale `AiSessionSaved` (old `session_gen`) MUST NOT hijack a fresh unsaved `AiChat` tab!
        app.open_ai_chat_tab(None);
        let new_tab_id = app.active_tab_id.unwrap();
        let current_sgen = app.ai.session_gen;
        let stale_path = ws2.path().join(".floatsuite/chat/old-session.chat");
        app.backend
            .inject_event_for_test(BackendEvent::AiSessionSaved {
                workspace_gen: gen2,
                session_gen: current_sgen - 1,
                session_id: Some(77),
                saved_path: Some(stale_path.clone()),
                old_path: None,
                sessions: None,
                chat_files: None,
            });
        app.poll_backend();
        assert_eq!(
            app.ai_chat_tabs.get(&new_tab_id).and_then(|v| v.as_ref()),
            None,
            "stale AiSessionSaved must not bind to an unsaved active AiChat tab"
        );

        // Stale `AiSessionMessagesLoaded` (wrong `session_gen` or while `sending`) is dropped.
        app.ai.active_chat_path = Some(stale_path.clone());
        app.ai.active_session_id = Some(77);
        app.backend
            .inject_event_for_test(BackendEvent::AiSessionMessagesLoaded {
                workspace_gen: gen2,
                session_gen: current_sgen - 1,
                session_id: 77,
                chat_path: stale_path.clone(),
                messages: vec![PersistedAiMessage {
                    role: "user".to_owned(),
                    content: "stale msg".to_owned(),
                    reasoning: String::new(),
                    thinking_secs: None,
                    context_label: None,
                    wire_content: String::new(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    interrupted: false,
                    compacted_count: 0,
                    created_at: None,
                }],
                corrupt_lines: 0,
            });
        app.poll_backend();
        assert!(app.ai.messages.is_empty());

        // `remap_open_paths` and `sidebar_delete_many` keep `.chat` tabs and `self.ai` synced.
        let chat_a = ws2.path().join(".floatsuite/chat/alpha.chat");
        let chat_b = ws2.path().join(".floatsuite/chat/beta.chat");
        fs::create_dir_all(chat_a.parent().unwrap()).expect("mkdir chat");
        fs::write(&chat_a, "").expect("write alpha.chat");
        app.open_ai_chat_tab(Some(chat_a.clone()));
        let chat_tid = app.active_tab_id.unwrap();
        assert_eq!(app.ai.active_chat_path.as_deref(), Some(chat_a.as_path()));

        app.remap_open_paths(&chat_a, &chat_b);
        assert_eq!(
            app.ai_chat_tabs.get(&chat_tid).and_then(|o| o.as_deref()),
            Some(chat_b.as_path())
        );
        assert_eq!(app.ai.active_chat_path.as_deref(), Some(chat_b.as_path()));
        assert_eq!(
            app.tabs.iter().find(|t| t.id == chat_tid).unwrap().title,
            "beta"
        );

        fs::rename(&chat_a, &chat_b).expect("rename alpha->beta");
        app.sidebar_delete_many(std::slice::from_ref(&chat_b))
            .expect("delete beta.chat");
        assert!(
            app.ai.active_chat_path.is_none(),
            "deleting active .chat file must clear self.ai.active_chat_path"
        );
    }

    #[test]
    fn history_live_ingest_coalesces_batch_and_status_message_auto_clears_after_4s() {
        let mut app = FloatSuiteApp::new_headless_for_test(None);
        for id in 1..=200i64 {
            app.backend
                .inject_event_for_test(BackendEvent::Proxy(ProxyEvent::HistoryAdded(
                    sample_summary(id, "live.example"),
                )));
        }
        app.poll_backend();
        assert_eq!(app.history.total_count, 200);
        assert_eq!(app.history.rows.len(), 200);
        assert_eq!(app.history.rows[0].id, 200);
        assert_eq!(app.history.rows[199].id, 1);

        // Status message sets `status_message_set_at` and auto-clears after 4 seconds.
        app.set_status_message("临时提示");
        assert_eq!(app.status_message.as_deref(), Some("临时提示"));
        assert!(app.status_message_set_at.is_some());
        app.status_message_set_at = Some(Instant::now() - Duration::from_secs(5));
        app.poll_backend();
        assert!(app.status_message.is_none());
        assert!(app.status_message_set_at.is_none());
    }

    #[test]
    fn broken_startup_config_blocks_programmatic_overwrite() {
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_root = cfg_dir.path().join("global_floatsuite");
        let cfg_subdir = global_root.join("config");
        fs::create_dir_all(&cfg_subdir).expect("mkdir config");
        let broken_proxy = "listen_addr = [broken syntax";
        fs::write(cfg_subdir.join("proxy.toml"), broken_proxy).expect("write broken proxy.toml");

        let mut app = FloatSuiteApp::with_config_dir(
            cfg_dir.path().to_path_buf(),
            global_root.clone(),
            Clipboard::new_headless(),
            None,
        );
        assert!(app.failed_config_files.contains(&cfg_subdir.join("proxy.toml")));
        assert!(app.status_message.is_some());

        // Attempting programmatic save must NOT overwrite the user's broken proxy.toml!
        app.proxy.listen_addr_input = "127.0.0.1:9999".to_owned();
        app.persist_workspace_config();
        assert_eq!(
            fs::read_to_string(cfg_subdir.join("proxy.toml")).unwrap(),
            broken_proxy
        );
    }

    #[test]
    fn ai_compact_checkpoint_reduces_context_usage_and_slices_wire_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

        let long_body = "排查 HTTP 401 鉴权失败的详细报文分析与插件调试记录。".repeat(80);
        for i in 1..=6u64 {
            let role = if i % 2 == 1 {
                AiRole::User
            } else {
                AiRole::Assistant
            };
            app.ai.messages.push(AiChatMessage {
                id: i,
                role,
                content: format!("第 {i} 条长消息：{long_body}"),
                reasoning: String::new(),
                thinking_secs: None,
                reasoning_expanded: false,
                context_label: None,
                wire_content: if role == AiRole::User {
                    format!("第 {i} 条长消息：{long_body}")
                } else {
                    String::new()
                },
                images: Vec::new(),
                tool_calls: Vec::new(),
                interrupted: false,
                compacted_count: 0,
                compact_expanded: false,
                created_at: None,
            });
        }
        app.ai.next_msg_id = 6;

        let before_usage = app.ai_context_usage();
        let before_wire = app.build_ai_wire_messages();
        assert_eq!(before_wire.len(), 7, "1 system + 6 messages");
        assert!(before_usage.history_tokens > 3_000);

        // Insert a compact checkpoint before the last 2 messages (keeping all 6 originals intact).
        app.ai.messages.insert(
            4,
            AiChatMessage {
                id: 7,
                role: AiRole::Compact,
                content: "摘要：已完成前 4 条 401 排查，准备修复插件。".to_owned(),
                reasoning: String::new(),
                thinking_secs: None,
                reasoning_expanded: false,
                context_label: None,
                wire_content: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                interrupted: false,
                compacted_count: 4,
                compact_expanded: false,
                created_at: Some(123456),
            },
        );
        app.ai.last_usage_tokens = None;

        let after_usage = app.ai_context_usage();
        assert!(
            after_usage.history_tokens < before_usage.history_tokens / 2,
            "history_tokens must drop sharply after compact checkpoint: before={}, after={}",
            before_usage.history_tokens,
            after_usage.history_tokens
        );
        assert_eq!(app.latest_compact_index(), Some(4));
        assert_eq!(app.ai_uncompacted_message_count(), 2);

        let after_wire = app.build_ai_wire_messages();
        assert_eq!(
            after_wire.len(),
            4,
            "1 system + 1 compact handoff + 2 tail messages"
        );
        assert_eq!(after_wire[0].role, "system");
        assert_eq!(after_wire[1].role, "system");
        assert!(after_wire[1].text.contains("已压缩 4 条消息"));
        assert!(after_wire[1].text.contains("已完成前 4 条 401 排查"));
        assert!(after_wire[2].text.contains("第 5 条长消息"));
        assert!(after_wire[3].text.contains("第 6 条长消息"));
        assert!(
            !after_wire.iter().any(|m| m.text.contains("第 1 条长消息")),
            "messages before compact checkpoint must not be sent on the wire"
        );
    }

    #[test]
    fn ai_running_agent_survives_tab_switch_close_reopen_and_background_chat_switch() {
        use floatsuite_core::chat_store::read_chat_file;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        let ws = app.workspace.clone().expect("workspace");
        let chat_dir = ws.chat_dir();
        fs::create_dir_all(&chat_dir).expect("mkdir chat");

        // 1) Open an unsaved AiChat tab and simulate an in-flight agent turn.
        let history_tid = app.active_tab_id.expect("history tab");
        app.open_ai_chat_tab(None);
        let chat_a_tid = app.active_tab_id.expect("chat A tab");
        let chat_a_gen = app.ai.session_gen;
        let chat_a_req = app.next_ai_request_id();
        app.ai.messages.push(AiChatMessage {
            id: 1,
            role: AiRole::User,
            content: "升级了SDK 你重写吧".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: "升级了SDK 你重写吧".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        app.ai.messages.push(AiChatMessage {
            id: 2,
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: true,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        app.ai.sending = true;
        app.ai.save_in_flight = true;

        // 2) Switch to History tab BEFORE AiSessionSaved returns, then switch back to the
        //    unsaved AiChat tab — MUST NOT call new_ai_session() or wipe the running agent!
        app.activate_tab(history_tid);
        assert!(app.is_ai_chat_tab_busy(chat_a_tid));
        app.activate_tab(chat_a_tid);
        assert!(app.ai.sending, "returning to unsaved running AiChat tab must keep sending=true");
        assert_eq!(app.ai.messages.len(), 2);

        // 3) Switch to History again and receive AiSessionSaved while History is active —
        //    the background unsaved AiChat tab MUST bind to `saved_path` automatically!
        app.activate_tab(history_tid);
        let chat_a_path = chat_dir.join("升级了SDK 你重写吧.chat");
        app.backend
            .inject_event_for_test(BackendEvent::AiSessionSaved {
                workspace_gen: app.workspace_gen,
                session_gen: chat_a_gen,
                session_id: Some(chat_path_session_id(&chat_a_path)),
                saved_path: Some(chat_a_path.clone()),
                old_path: None,
                sessions: None,
                chat_files: None,
            });
        app.backend
            .inject_event_for_test(BackendEvent::AiToolCallEvent {
                request_id: chat_a_req,
                call_id: "tc-1".to_owned(),
                name: "read_file".to_owned(),
                summary: "读取 framework-fingerprint.plugin/index.js".to_owned(),
                output_preview: "200 行".to_owned(),
                output_detail: "File: framework-fingerprint.plugin/index.js (lines 1-200 of 200)\n1: export const manifest = {};".to_owned(),
                ok: true,
                done: true,
            });
        app.poll_backend();
        assert_eq!(
            app.ai_chat_tabs.get(&chat_a_tid).and_then(|p| p.as_deref()),
            Some(chat_a_path.as_path()),
            "AiSessionSaved must bind its owning AiChat tab even when another tab is active"
        );
        assert_eq!(app.ai.messages[1].tool_calls.len(), 1);

        // 4) Close the AiChat tab while agent is STILL running, then reopen via
        //    `open_latest_ai_chat_tab` — live agent & tool calls MUST survive!
        app.close_tab(chat_a_tid);
        assert!(app.ai.sending);
        app.open_latest_ai_chat_tab();
        assert!(app.ai.sending);
        assert_eq!(app.ai.active_chat_path.as_deref(), Some(chat_a_path.as_path()));
        assert_eq!(app.ai.messages[1].tool_calls.len(), 1);

        // 5) Open a DIFFERENT `.chat` file while Chat A is still running — Chat A must park
        //    into `background_sessions` and keep receiving tool calls + deltas!
        let chat_b_path = chat_dir.join("另一个会话.chat");
        write_chat_file(
            &chat_b_path,
            &ChatFileDocument {
                meta: ChatFileMeta {
                    id: "chat-b".to_owned(),
                    title: "另一个会话".to_owned(),
                    created_at: 1,
                    updated_at: 1,
                    model: None,
                    reasoning_effort: None,
                },
                messages: Vec::new(),
            },
        )
        .expect("write chat B");
        app.open_ai_chat_tab(Some(chat_b_path.clone()));
        assert!(!app.ai.sending, "chat B itself is idle");
        assert!(app.has_any_ai_busy(), "chat A must still be running in background");
        assert_eq!(app.ai.background_sessions.len(), 1);

        // Background agent A receives another tool call and streaming reply while user views B.
        app.backend
            .inject_event_for_test(BackendEvent::AiToolCallEvent {
                request_id: chat_a_req,
                call_id: "tc-2".to_owned(),
                name: "edit_file".to_owned(),
                summary: "编辑 framework-fingerprint.plugin/index.js".to_owned(),
                output_preview: String::new(),
                output_detail: String::new(),
                ok: true,
                done: false,
            });
        app.backend
            .inject_event_for_test(BackendEvent::AiChatDelta {
                request_id: chat_a_req,
                content: "已完成第一阶段重构，正在继续校验。".to_owned(),
                reasoning: "先迁移 ctx.tasks.ref".to_owned(),
            });
        app.poll_backend();

        // 6) Switch back to Chat A — all background tool calls, reasoning, and live stream
        //    must restore immediately with zero cancellation!
        app.open_ai_chat_tab(Some(chat_a_path.clone()));
        assert!(app.ai.sending, "restored Chat A must still be actively streaming");
        assert_eq!(app.ai.messages.len(), 2);
        assert_eq!(app.ai.messages[1].tool_calls.len(), 2);
        assert_eq!(app.ai.messages[1].reasoning, "先迁移 ctx.tasks.ref");
        assert!(app.ai.messages[1].content.contains("已完成第一阶段重构"));

        // 7) Synchronous flush on app close / workspace switch writes all tool calls + partial
        //    text to disk (marking unfinished tool calls as 已中断) so reopening never loses them.
        app.flush_all_running_ai_sessions_sync();
        let disk_doc = read_chat_file(&chat_a_path).expect("read flushed chat A");
        assert_eq!(disk_doc.messages.len(), 2);
        assert_eq!(disk_doc.messages[1].role, "assistant");
        assert!(disk_doc.messages[1].interrupted);
        assert!(disk_doc.messages[1].content.contains("已完成第一阶段重构"));
        assert!(disk_doc.messages[1].reasoning.contains("ctx.tasks.ref"));
        assert!(disk_doc.messages[1].tools_json.contains("tc-1"));
        assert!(disk_doc.messages[1].tools_json.contains("tc-2"));
        assert!(disk_doc.messages[1].tools_json.contains("已中断"));
    }

    #[test]
    fn ai_task_completion_approval_and_notify_user_emit_notices_and_jump_to_exact_tab() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));

        // Open Chat A, mark an in-flight request, then switch away to Proxy.
        app.open_ai_chat_tab(None);
        let chat_a_tid = app.active_tab_id.expect("chat A tab");
        let chat_a_req = app.next_ai_request_id();
        app.ai.messages.push(AiChatMessage {
            id: 1,
            role: AiRole::User,
            content: "排查 Shiro 登录接口".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: "排查 Shiro 登录接口".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        app.ai.messages.push(AiChatMessage {
            id: 2,
            role: AiRole::Assistant,
            content: "已确认 rememberMe 存在默认密钥".to_owned(),
            reasoning: String::new(),
            thinking_secs: None,
            reasoning_expanded: false,
            context_label: None,
            wire_content: String::new(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            interrupted: false,
            compacted_count: 0,
            compact_expanded: false,
            created_at: None,
        });
        app.ai.sending = true;

        app.open_proxy_tab();
        let proxy_tid = app.active_tab_id.expect("proxy tab");
        assert_ne!(proxy_tid, chat_a_tid);

        // 1) AI proactively emits `notify_user` while user is on Proxy -> clickable notice jumps to Chat A.
        app.backend
            .inject_event_for_test(BackendEvent::AiNoticeRequested {
                request_id: chat_a_req,
                title: Some("AI 阶段发现".to_owned()),
                message: "命中疑似 Shiro 端点".to_owned(),
                tone: "warning".to_owned(),
            });
        app.poll_backend();
        let notice_id = app.notices.items[0].id;
        assert_eq!(app.notices.items[0].title, "AI 阶段发现");
        assert!(app.notices.items[0].unread);
        app.click_notice(notice_id);
        assert_eq!(
            app.active_tab_id,
            Some(chat_a_tid),
            "clicking notify_user notice must jump straight to Chat A tab"
        );

        // 2) Open a second independent Chat B so Chat A is parked in `background_sessions`,
        //    then finish Chat A in the background -> emits completion notice that jumps back to Chat A!
        app.open_ai_chat_tab(None);
        let chat_b_tid = app.active_tab_id.expect("chat B tab");
        assert_ne!(chat_b_tid, chat_a_tid);
        assert_eq!(app.ai.background_sessions.len(), 1);

        app.backend
            .inject_event_for_test(BackendEvent::AiChatFinished {
                request_id: chat_a_req,
                cancelled: false,
                hit_tool_round_limit: false,
                truncated_by_length: false,
                rounds_used: 2,
                result: Ok(()),
            });
        app.poll_backend();
        let done_notice = app
            .notices
            .items
            .iter()
            .find(|n| n.title.starts_with("AI 任务完成"))
            .expect("background AI completion notice");
        assert!(done_notice.message.contains("rememberMe"));
        let done_id = done_notice.id;
        app.click_notice(done_id);
        assert_eq!(
            app.active_tab_id,
            Some(chat_a_tid),
            "clicking background AI completion notice must restore and activate Chat A tab"
        );
        assert!(!app.ai.sending);
        assert!(
            app.ai
                .messages
                .iter()
                .any(|m| m.content.contains("rememberMe"))
        );

        // 3) When user IS already viewing Chat A, neither `notify_user` nor `AiChatFinished`
        //    pushes a redundant notification!
        let notices_before = app.notices.items.len();
        let req2 = app.next_ai_request_id();
        app.ai.sending = true;
        app.backend
            .inject_event_for_test(BackendEvent::AiNoticeRequested {
                request_id: req2,
                title: Some("不应弹窗".to_owned()),
                message: "当前就在本页".to_owned(),
                tone: "info".to_owned(),
            });
        app.backend
            .inject_event_for_test(BackendEvent::AiChatFinished {
                request_id: req2,
                cancelled: false,
                hit_tool_round_limit: false,
                truncated_by_length: false,
                rounds_used: 3,
                result: Ok(()),
            });
        app.poll_backend();
        assert_eq!(
            app.notices.items.len(),
            notices_before,
            "viewing the active AI chat tab must suppress redundant completion/progress notifications"
        );
    }
}
