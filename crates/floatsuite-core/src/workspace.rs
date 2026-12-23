//! Folder-based workspace manager, config persistence, tree scanning, and `.http` creation.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::http_file::{HttpFileDoc, serialize_http_file};

const WORKSPACE_META_DIR: &str = ".floatsuite";
const CONFIG_FILENAME: &str = "config.toml";
const HISTORY_DB_FILENAME: &str = "history.db";
const REPEATER_DIR: &str = "repeater";
const RECENT_FILENAME: &str = "recent.json";
const MAX_RECENT_WORKSPACES: usize = 20;
const MAX_SLUG_LEN: usize = 64;
const SKIPPED_DIRS: &[&str] = &[".git", ".floatsuite", "target", "node_modules"];

/// Workspace-level configuration persisted in `<root>/.floatsuite/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub listen_addr: String,
    pub intercept_on_start: bool,
    pub strict_upstream_tls: bool,
    pub open_tabs: Vec<String>,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8080".to_string(),
            intercept_on_start: false,
            strict_upstream_tls: false,
            open_tabs: Vec::new(),
        }
    }
}

/// Entry in the workspace file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_http_file: bool,
    pub children: Vec<FileTreeNode>,
}

/// Open folder workspace handle.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub name: String,
    pub config: WorkspaceConfig,
}

/// Recent workspace history stored in `<config_dir>/recent.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentWorkspaces {
    pub paths: Vec<PathBuf>,
}

/// Errors produced by workspace filesystem and config operations.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace path is not a directory: {0}")]
    NotADirectory(PathBuf),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl Workspace {
    /// Opens an existing folder as a FloatSuite workspace, creating `.floatsuite/config.toml`
    /// if it does not yet exist.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        if !root.is_dir() {
            return Err(WorkspaceError::NotADirectory(root));
        }

        let meta_dir = root.join(WORKSPACE_META_DIR);
        fs::create_dir_all(&meta_dir)?;

        let config_path = meta_dir.join(CONFIG_FILENAME);
        let config = if config_path.is_file() {
            let content = fs::read_to_string(&config_path)?;
            toml::from_str(&content)?
        } else {
            let default_cfg = WorkspaceConfig::default();
            let serialized = toml::to_string_pretty(&default_cfg)?;
            fs::write(&config_path, serialized)?;
            default_cfg
        };

        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| root.display().to_string());

        Ok(Self { root, name, config })
    }

    /// Returns the path to `<root>/.floatsuite/history.db`.
    pub fn history_db_path(&self) -> PathBuf {
        self.root.join(WORKSPACE_META_DIR).join(HISTORY_DB_FILENAME)
    }

    /// Persists `self.config` to `<root>/.floatsuite/config.toml`.
    pub fn save_config(&self) -> Result<(), WorkspaceError> {
        let meta_dir = self.root.join(WORKSPACE_META_DIR);
        fs::create_dir_all(&meta_dir)?;
        let serialized = toml::to_string_pretty(&self.config)?;
        fs::write(meta_dir.join(CONFIG_FILENAME), serialized)?;
        Ok(())
    }

    /// Recursively scans the workspace directory tree, excluding build/VCS/internal folders.
    pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        scan_dir_recursive(&self.root)
    }

    /// Writes `doc` to a unique sequential `.http` file under `<root>/repeater/`.
    pub fn create_repeater_file(
        &self,
        suggested_slug: &str,
        doc: &HttpFileDoc,
    ) -> Result<PathBuf, WorkspaceError> {
        let repeater_dir = self.root.join(REPEATER_DIR);
        fs::create_dir_all(&repeater_dir)?;

        let slug = sanitize_slug(suggested_slug);
        let serialized = serialize_http_file(doc);

        let mut seq = 1u32;
        loop {
            let candidate = repeater_dir.join(format!("{seq:03}-{slug}.http"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut file) => {
                    file.write_all(serialized.as_bytes())?;
                    return Ok(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    seq = seq.saturating_add(1);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn scan_dir_recursive(dir: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let mut nodes = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED_DIRS.contains(&name.as_str()) {
            continue;
        }

        let path = entry.path();
        let file_type = entry.file_type()?;
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_dir_recursive(&path)?
        } else {
            Vec::new()
        };

        nodes.push(FileTreeNode {
            name,
            path,
            is_dir,
            is_http_file,
            children,
        });
    }

    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(nodes)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            if out.len() >= MAX_SLUG_LEN {
                break;
            }
            out.push(ch);
            last_dash = ch == '-';
        } else if !last_dash && !out.is_empty() && out.len() < MAX_SLUG_LEN {
            out.push('-');
            last_dash = true;
        }
    }

    let trimmed = out.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        "request".to_string()
    } else {
        trimmed.to_string()
    }
}

impl RecentWorkspaces {
    /// Loads recent workspaces from `<config_dir>/recent.json`, returning empty on error/missing.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(RECENT_FILENAME);
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    /// Moves `path` to the front of recent workspaces (deduplicated) and persists `recent.json`.
    pub fn record_and_save(config_dir: &Path, path: PathBuf) -> Result<Self, WorkspaceError> {
        fs::create_dir_all(config_dir)?;
        let mut recent = Self::load(config_dir);
        recent.paths.retain(|p| p != &path);
        recent.paths.insert(0, path);
        recent.paths.truncate(MAX_RECENT_WORKSPACES);

        let serialized = serde_json::to_string_pretty(&recent)?;
        fs::write(config_dir.join(RECENT_FILENAME), serialized)?;
        Ok(recent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_file::parse_http_file;
    use crate::http_wire::{RequestBody, TargetEndpoint};

    #[test]
    fn workspace_open_creates_dot_floatsuite_scans_tree_and_generates_unique_http_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".git")).expect("create .git");
        std::fs::write(dir.path().join(".git/config"), "").expect("write .git/config");
        std::fs::create_dir_all(dir.path().join("target")).expect("create target");
        std::fs::create_dir_all(dir.path().join("node_modules")).expect("create node_modules");
        std::fs::write(dir.path().join("notes.md"), "hi").expect("write notes.md");
        std::fs::write(dir.path().join("probe.HTTP"), "GET / HTTP/1.1\nHost: a.test\n\n")
            .expect("write probe.HTTP");

        let ws = Workspace::open(dir.path().to_path_buf()).expect("workspace open");
        let cfg_path = dir.path().join(".floatsuite/config.toml");
        assert!(cfg_path.is_file());
        assert_eq!(ws.history_db_path(), dir.path().join(".floatsuite/history.db"));

        let tree = ws.scan_tree().expect("scan tree");
        let names: Vec<&str> = tree.iter().map(|n| n.name.as_str()).collect();
        assert!(!names.contains(&".floatsuite"));
        assert!(!names.contains(&".git"));
        assert!(!names.contains(&"target"));
        assert!(!names.contains(&"node_modules"));
        assert_eq!(names, vec!["notes.md", "probe.HTTP"]);
        assert!(!tree[0].is_http_file);
        assert!(tree[1].is_http_file);

        let doc = HttpFileDoc {
            target: TargetEndpoint {
                scheme: "https".to_string(),
                host: "api.example.com".to_string(),
                port: 443,
            },
            auto_content_length: true,
            head_text: "POST /v1/login HTTP/1.1\nHost: api.example.com".to_string(),
            body: RequestBody::Utf8("{}".to_string()),
        };

        let p1 = ws
            .create_repeater_file("POST-v1-login", &doc)
            .expect("create first repeater file");
        let p2 = ws
            .create_repeater_file("POST-v1-login", &doc)
            .expect("create second repeater file");
        assert_ne!(p1, p2);
        assert_eq!(p1.parent(), Some(dir.path().join("repeater").as_path()));
        assert_eq!(p2.parent(), Some(dir.path().join("repeater").as_path()));
        assert!(p1.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));
        assert!(p2.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));

        let reloaded = parse_http_file(&std::fs::read_to_string(&p1).expect("read p1"))
            .expect("parse generated .http");
        assert_eq!(reloaded, doc);

        // Tree sorts directories before files.
        let updated_tree = ws.scan_tree().expect("rescan tree");
        assert!(updated_tree[0].is_dir);
        assert_eq!(updated_tree[0].name, "repeater");
        assert_eq!(updated_tree[0].children.len(), 2);

        // RecentWorkspaces round-trip and deduplication.
        let cfg_dir = tempfile::tempdir().expect("cfg tempdir");
        let other = tempfile::tempdir().expect("other tempdir");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("record first");
        RecentWorkspaces::record_and_save(cfg_dir.path(), other.path().to_path_buf())
            .expect("record second");
        let saved = RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("record first again");
        assert_eq!(saved.paths, vec![dir.path().to_path_buf(), other.path().to_path_buf()]);
        assert_eq!(RecentWorkspaces::load(cfg_dir.path()), saved);
    }
}
