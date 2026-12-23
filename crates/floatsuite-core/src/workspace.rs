//! Folder-based workspace manager, config persistence, tree scanning, and `.http` creation.

use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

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
    /// and `.floatsuite/repeater/` if they do not yet exist.
    pub fn open(root: PathBuf) -> Result<Self, WorkspaceError> {
        if !root.is_dir() {
            return Err(WorkspaceError::NotADirectory(root));
        }

        let meta_dir = root.join(WORKSPACE_META_DIR);
        fs::create_dir_all(meta_dir.join(REPEATER_DIR))?;

        let config_path = meta_dir.join(CONFIG_FILENAME);
        let config = if config_path.is_file() {
            let content = fs::read_to_string(&config_path)?;
            toml::from_str(&content)?
        } else {
            let default_cfg = WorkspaceConfig::default();
            let serialized = toml::to_string_pretty(&default_cfg)?;
            atomic_write(&config_path, serialized.as_bytes())?;
            default_cfg
        };

        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| root.display().to_string());

        Ok(Self { root, name, config })
    }

    /// Returns the path to `<root>/.floatsuite`.
    pub fn floatsuite_dir(&self) -> PathBuf {
        self.root.join(WORKSPACE_META_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/repeater`.
    pub fn repeater_dir(&self) -> PathBuf {
        self.floatsuite_dir().join(REPEATER_DIR)
    }

    /// Returns the path to `<root>/.floatsuite/history.db`.
    pub fn history_db_path(&self) -> PathBuf {
        self.floatsuite_dir().join(HISTORY_DB_FILENAME)
    }

    /// Persists `self.config` to `<root>/.floatsuite/config.toml` atomically.
    pub fn save_config(&self) -> Result<(), WorkspaceError> {
        let meta_dir = self.floatsuite_dir();
        fs::create_dir_all(&meta_dir)?;
        let serialized = toml::to_string_pretty(&self.config)?;
        atomic_write(&meta_dir.join(CONFIG_FILENAME), serialized.as_bytes())?;
        Ok(())
    }

    /// Recursively scans `<root>/.floatsuite` as a single root node for the top sidebar section,
    /// hiding transient SQLite WAL/SHM/journal and atomic-write temp files.
    pub fn scan_floatsuite_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        let meta_dir = self.floatsuite_dir();
        if !meta_dir.is_dir() {
            return Ok(Vec::new());
        }
        let children = scan_floatsuite_dir_recursive(&meta_dir)?;
        Ok(vec![FileTreeNode {
            name: WORKSPACE_META_DIR.to_string(),
            path: meta_dir,
            is_dir: true,
            is_http_file: false,
            children,
        }])
    }

    /// Recursively scans the workspace directory tree, excluding build/VCS/internal folders.
    pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError> {
        scan_dir_recursive(&self.root)
    }

    /// Writes `doc` to a unique sequential `.http` file under `<root>/.floatsuite/repeater/`.
    pub fn create_repeater_file(
        &self,
        suggested_slug: &str,
        doc: &HttpFileDoc,
    ) -> Result<PathBuf, WorkspaceError> {
        let repeater_dir = self.repeater_dir();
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
                    if let Err(err) = file.write_all(serialized.as_bytes()) {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(err.into());
                    }
                    return Ok(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    seq = seq.checked_add(1).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "repeater filename sequence exhausted",
                        )
                    })?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let pid = std::process::id();

    let (mut file, tmp_path) = loop {
        let seq = TMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn is_transient_meta_file(name: &str) -> bool {
    name.ends_with("-wal")
        || name.ends_with("-shm")
        || name.ends_with("-journal")
        || name.contains(".tmp.")
}

fn scan_floatsuite_dir_recursive(dir: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let mut nodes = Vec::new();

    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_transient_meta_file(&name) {
            continue;
        }

        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_floatsuite_dir_recursive(&path).unwrap_or_default()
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
            .then_with(|| cmp_ascii_ci(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(nodes)
}

fn scan_dir_recursive(dir: &Path) -> Result<Vec<FileTreeNode>, WorkspaceError> {
    let mut nodes = Vec::new();

    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED_DIRS.contains(&name.as_str()) {
            continue;
        }

        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let is_http_file = !is_dir
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("http"));
        let children = if is_dir {
            scan_dir_recursive(&path).unwrap_or_default()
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
            .then_with(|| cmp_ascii_ci(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(nodes)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SLUG_LEN));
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
        atomic_write(&config_dir.join(RECENT_FILENAME), serialized.as_bytes())?;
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
        assert_eq!(
            p1.parent(),
            Some(dir.path().join(".floatsuite/repeater").as_path())
        );
        assert_eq!(
            p2.parent(),
            Some(dir.path().join(".floatsuite/repeater").as_path())
        );
        assert!(p1.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));
        assert!(p2.file_name().unwrap().to_string_lossy().ends_with("POST-v1-login.http"));

        let reloaded = parse_http_file(&std::fs::read_to_string(&p1).expect("read p1"))
            .expect("parse generated .http");
        assert_eq!(reloaded, doc);

        // Project root stays clean (no top-level `repeater/` created outside `.floatsuite`).
        let updated_tree = ws.scan_tree().expect("rescan tree");
        let project_names: Vec<&str> = updated_tree.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(project_names, vec!["notes.md", "probe.HTTP"]);

        // `.floatsuite` tree exposes `repeater/` (with both `.http` files) and `config.toml`,
        // skipping SQLite WAL/SHM transient files.
        std::fs::write(dir.path().join(".floatsuite/history.db-wal"), "").expect("wal");
        std::fs::write(dir.path().join(".floatsuite/history.db-shm"), "").expect("shm");
        let fs_tree = ws.scan_floatsuite_tree().expect("scan floatsuite tree");
        assert_eq!(fs_tree.len(), 1);
        assert_eq!(fs_tree[0].name, ".floatsuite");
        let meta_names: Vec<&str> = fs_tree[0]
            .children
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(meta_names, vec!["repeater", "config.toml"]);
        assert_eq!(fs_tree[0].children[0].children.len(), 2);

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

    #[test]
    fn config_and_recent_writes_are_atomic_and_leave_no_temp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        ws.config.listen_addr = "127.0.0.1:9090".to_string();
        ws.config.strict_upstream_tls = true;
        ws.save_config().expect("save_config");

        let reopened = Workspace::open(dir.path().to_path_buf()).expect("reopen");
        assert_eq!(reopened.config, ws.config);

        let mut meta_entries: Vec<String> = std::fs::read_dir(dir.path().join(WORKSPACE_META_DIR))
            .expect("read .floatsuite")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        meta_entries.sort();
        assert_eq!(
            meta_entries,
            vec![CONFIG_FILENAME.to_string(), REPEATER_DIR.to_string()]
        );

        let cfg_dir = tempfile::tempdir().expect("cfg tempdir");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("save recent 1");
        RecentWorkspaces::record_and_save(cfg_dir.path(), dir.path().to_path_buf())
            .expect("save recent 2");
        let recent_entries: Vec<String> = std::fs::read_dir(cfg_dir.path())
            .expect("read cfg_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(recent_entries, vec![RECENT_FILENAME.to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn scan_tree_skips_unreadable_subdirectories_gracefully() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let locked = dir.path().join("locked_subdir");
        let readable = dir.path().join("readable_subdir");
        std::fs::create_dir(&locked).expect("create locked");
        std::fs::write(locked.join("secret.http"), "GET / HTTP/1.1\nHost: a\n\n")
            .expect("write secret");
        std::fs::create_dir(&readable).expect("create readable");
        std::fs::write(readable.join("ok.http"), "GET / HTTP/1.1\nHost: a\n\n")
            .expect("write ok");

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");

        let ws = Workspace::open(dir.path().to_path_buf()).expect("open");
        let tree_res = ws.scan_tree();

        // Restore permissions before assertions/cleanup so TempDir can remove it cleanly.
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        let tree = tree_res.expect("scan_tree must not abort on unreadable subdir");
        let readable_node = tree
            .iter()
            .find(|n| n.name == "readable_subdir")
            .expect("readable_subdir present");
        assert_eq!(readable_node.children.len(), 1);
        assert_eq!(readable_node.children[0].name, "ok.http");
    }
}
