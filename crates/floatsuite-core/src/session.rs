//! Per-workspace workbench session & Hot-Exit unsaved buffer persistence.
//!
//! Stored atomically at `<workspace>/.floatsuite/session.json` so reopening the same workspace
//! restores open tabs (in exact order, pinned state, custom titles, active tab), layout panels,
//! expanded sidebar folders, unsaved file/repeater edits, untitled scratch text buffers,
//! cursor/scroll positions, Fuzzer configurations, and unsent AI composer drafts.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Relative filename inside `<workspace>/.floatsuite/` storing workspace session state.
pub const SESSION_FILENAME: &str = "session.json";

/// Schema version for forward-compatible deserialization.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Hard cap per stored unsaved text buffer (4 MiB) to avoid bloating `session.json`.
pub const MAX_HOT_EXIT_BUFFER_BYTES: usize = 4 * 1024 * 1024;

static SESSION_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Complete persisted state for one FloatSuite workspace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSession {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_true")]
    pub sidebar_visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default = "default_sidebar_mode")]
    pub sidebar_mode: String,
    #[serde(default)]
    pub ai_panel_visible: bool,
    #[serde(default = "default_ai_panel_width")]
    pub ai_panel_width: f32,
    #[serde(default)]
    pub bottom_terminal_open: bool,
    #[serde(default = "default_bottom_terminal_height")]
    pub bottom_terminal_height: f32,
    #[serde(default)]
    pub tree_expanded: Vec<String>,
    #[serde(default)]
    pub ai_input_draft: String,
    #[serde(default)]
    pub active_tab_index: Option<usize>,
    #[serde(default)]
    pub tabs: Vec<PersistedTab>,
    #[serde(default)]
    pub history: PersistedHistoryState,
    #[serde(default)]
    pub proxy: PersistedProxyState,
    #[serde(default)]
    pub plugins_selected_id: Option<String>,
}

impl Default for WorkspaceSession {
    fn default() -> Self {
        Self {
            version: SESSION_SCHEMA_VERSION,
            sidebar_visible: true,
            sidebar_width: default_sidebar_width(),
            sidebar_mode: default_sidebar_mode(),
            ai_panel_visible: false,
            ai_panel_width: default_ai_panel_width(),
            bottom_terminal_open: false,
            bottom_terminal_height: default_bottom_terminal_height(),
            tree_expanded: Vec::new(),
            ai_input_draft: String::new(),
            active_tab_index: None,
            tabs: Vec::new(),
            history: PersistedHistoryState::default(),
            proxy: PersistedProxyState::default(),
            plugins_selected_id: None,
        }
    }
}

/// Persisted History tab view filters & layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PersistedHistoryState {
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub search_payload: bool,
    #[serde(default = "default_all")]
    pub method_filter: String,
    #[serde(default = "default_all")]
    pub status_filter: String,
    #[serde(default)]
    pub hide_static: bool,
    #[serde(default)]
    pub split_size: Option<f32>,
    #[serde(default)]
    pub req_view_mode: Option<String>,
    #[serde(default)]
    pub resp_view_mode: Option<String>,
}

/// Persisted Proxy tab layout & view mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PersistedProxyState {
    #[serde(default)]
    pub split_size: Option<f32>,
    #[serde(default)]
    pub view_mode: Option<String>,
}

/// Persisted metadata + payload for one open tab in the tab bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedTab {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub custom_title: bool,
    #[serde(default)]
    pub pinned: bool,
    pub kind: PersistedTabKind,
}

/// Persisted payload set configuration for a Repeater tab's integrated Fuzzer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PersistedFuzzPayloadSet {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub list_text: String,
    #[serde(default)]
    pub num_start: String,
    #[serde(default)]
    pub num_end: String,
    #[serde(default)]
    pub num_step: String,
    #[serde(default)]
    pub num_pad: String,
    #[serde(default)]
    pub num_hex: bool,
    #[serde(default)]
    pub builtin: String,
    #[serde(default)]
    pub file_path: String,
    #[serde(default)]
    pub url_encode: bool,
    #[serde(default)]
    pub base64_encode: bool,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    #[serde(default = "default_true")]
    pub skip_empty: bool,
}

/// Persisted Fuzzer settings attached to a Repeater tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PersistedRepeaterFuzz {
    #[serde(default)]
    pub attack_mode: String,
    #[serde(default)]
    pub payload_sets: Vec<PersistedFuzzPayloadSet>,
    #[serde(default)]
    pub active_set_index: usize,
    #[serde(default)]
    pub concurrency_text: String,
    #[serde(default)]
    pub delay_ms_text: String,
    #[serde(default)]
    pub timeout_secs_text: String,
    #[serde(default)]
    pub grep_pattern: String,
    #[serde(default)]
    pub grep_regex: bool,
    #[serde(default)]
    pub hide_404: bool,
}

/// Tagged union describing each restorable workbench tab type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PersistedTabKind {
    History,
    Proxy,
    Plugins,
    Settings {
        #[serde(default)]
        section: String,
    },
    File {
        /// Workspace-relative path (or virtual name for scratch buffers, or absolute path for
        /// external/global files).
        path: String,
        #[serde(default)]
        is_scratch: bool,
        /// Full unsaved buffer text (always populated for scratch buffers and dirty disk files).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unsaved_content: Option<String>,
        #[serde(default)]
        cursor: usize,
        #[serde(default)]
        anchor: usize,
        #[serde(default)]
        scroll_x: f32,
        #[serde(default)]
        scroll_y: f32,
        #[serde(default)]
        toml_mode: Option<String>,
        #[serde(default)]
        md_mode: Option<String>,
    },
    Repeater {
        /// Path to the `.http` file (workspace-relative when inside workspace), or `None` for
        /// an in-memory unsaved Repeater tab.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default)]
        mode: String,
        #[serde(default)]
        scheme: String,
        #[serde(default)]
        host: String,
        #[serde(default)]
        port: String,
        #[serde(default = "default_true")]
        auto_content_length: bool,
        /// Unsaved raw HTTP editor buffer when dirty or unbacked by a file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unsaved_raw_editor: Option<String>,
        #[serde(default)]
        split_ratio: Option<f32>,
        #[serde(default)]
        view_mode: Option<String>,
        #[serde(default)]
        cursor: usize,
        #[serde(default)]
        anchor: usize,
        #[serde(default)]
        scroll_y: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fuzz: Option<Box<PersistedRepeaterFuzz>>,
    },
    Plugin {
        bundle_dir: String,
    },
    Database {
        path: String,
        #[serde(default)]
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_table: Option<String>,
        #[serde(default)]
        search_input: String,
    },
    SiteNode {
        path: String,
        #[serde(default)]
        section: String,
        #[serde(default = "default_true")]
        group_by_apex: bool,
        #[serde(default)]
        filter_query: String,
    },
    AiChat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Terminal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
}

fn default_version() -> u32 {
    SESSION_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

fn default_sidebar_width() -> f32 {
    240.0
}

fn default_sidebar_mode() -> String {
    "files".to_owned()
}

fn default_ai_panel_width() -> f32 {
    340.0
}

fn default_bottom_terminal_height() -> f32 {
    240.0
}

fn default_all() -> String {
    "ALL".to_owned()
}

/// Returns the canonical path `<workspace_root>/.floatsuite/session.json`.
pub fn session_file_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".floatsuite").join(SESSION_FILENAME)
}

/// Encodes `path` relative to `workspace_root` using `/` separators when inside the workspace;
/// otherwise preserves the absolute path string.
pub fn encode_session_path(workspace_root: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        rel.to_string_lossy().replace('\\', "/")
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// Decodes a path stored by [`encode_session_path`] back into a local [`PathBuf`].
pub fn decode_session_path(workspace_root: &Path, stored: &str) -> PathBuf {
    let p = Path::new(stored);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace_root.join(p)
    }
}

/// Loads `<workspace_root>/.floatsuite/session.json` if present and valid.
///
/// Returns `Ok(None)` when no session file exists yet; ignores corrupt files gracefully by
/// returning `Err(...)` so callers can fall back to the default workspace state cleanly.
pub fn load_workspace_session(workspace_root: &Path) -> Result<Option<WorkspaceSession>, String> {
    let path = session_file_path(workspace_root);
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read session.json failed: {e}")),
    };
    let parsed: WorkspaceSession =
        serde_json::from_str(&raw).map_err(|e| format!("parse session.json failed: {e}"))?;
    Ok(Some(parsed))
}

/// Atomically writes `session` to `<workspace_root>/.floatsuite/session.json`.
pub fn save_workspace_session(
    workspace_root: &Path,
    session: &WorkspaceSession,
) -> Result<(), String> {
    let path = session_file_path(workspace_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir .floatsuite failed: {e}"))?;
    }
    let json = serde_json::to_string_pretty(session)
        .map_err(|e| format!("serialize session.json failed: {e}"))?;
    let seq = SESSION_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".session.json.floatsuite-tmp-{}-{seq}",
        std::process::id()
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.flush()?;
        drop(f);
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| format!("write session.json failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_session_roundtrips_tabs_hot_exit_buffers_and_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        let rel = encode_session_path(root, &root.join("src/main.rs"));
        assert_eq!(rel, "src/main.rs");
        assert_eq!(decode_session_path(root, &rel), root.join("src/main.rs"));

        let session = WorkspaceSession {
            sidebar_visible: false,
            sidebar_width: 280.0,
            sidebar_mode: "modules".to_owned(),
            ai_panel_visible: true,
            ai_panel_width: 390.0,
            bottom_terminal_open: true,
            bottom_terminal_height: 260.0,
            tree_expanded: vec![".floatsuite".to_owned(), "src".to_owned()],
            ai_input_draft: "帮我检查这个接口".to_owned(),
            active_tab_index: Some(1),
            tabs: vec![
                PersistedTab {
                    title: "history.flow".to_owned(),
                    custom_title: false,
                    pinned: true,
                    kind: PersistedTabKind::History,
                },
                PersistedTab {
                    title: "草稿 1.md".to_owned(),
                    custom_title: true,
                    pinned: false,
                    kind: PersistedTabKind::File {
                        path: "scratch-1.md".to_owned(),
                        is_scratch: true,
                        unsaved_content: Some("# 未保存的临时草稿\nHello".to_owned()),
                        cursor: 12,
                        anchor: 0,
                        scroll_x: 0.0,
                        scroll_y: 42.0,
                        toml_mode: None,
                        md_mode: Some("source".to_owned()),
                    },
                },
            ],
            ..WorkspaceSession::default()
        };

        save_workspace_session(root, &session).expect("save session");
        let loaded = load_workspace_session(root)
            .expect("load session")
            .expect("session present");
        assert_eq!(loaded, session);
    }
}
