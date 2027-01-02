//! Workspace-isolated per-plugin data directories (`<workspace>/.floatsuite/data/<plugin-id>/`)
//! with sandboxed file, directory, and per-plugin SQLite capabilities.
//!
//! Each plugin owns its own isolated folder under `<workspace>/.floatsuite/data/<plugin-id>/`
//! and is free to store JSON, JSONL, plain text, binary files, subdirectories, or its own
//! dedicated SQLite `.db` files without any shared `data.db` or forced table-name prefixes.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::hooks::AuthAction;
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OpenFlags, ToSql};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum single file size allowed for plugin data reads/writes (`16 MiB`).
pub const MAX_PLUGIN_DATA_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum rows returned by a single per-plugin SQLite query.
pub const MAX_PLUGIN_SQL_ROWS: usize = 20_000;
/// Maximum execution time per per-plugin SQLite statement (`5s`).
pub const PLUGIN_SQL_TIMEOUT: Duration = Duration::from_secs(5);
/// SQLite progress handler polling cadence.
const PLUGIN_SQL_PROGRESS_STEP: i32 = 10_000;
/// Per-connection prepared statement cache capacity for plugin SQLite handles.
const PLUGIN_SQL_STMT_CACHE_CAPACITY: usize = 64;

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Errors returned by [`PluginStorageManager`].
#[derive(Debug, Error)]
pub enum PluginStorageError {
    #[error("no workspace is open")]
    NoWorkspace,
    #[error("invalid plugin id: {0}")]
    InvalidPluginId(String),
    #[error("invalid relative path: {0}")]
    InvalidPath(String),
    #[error("path escapes plugin data directory: {0}")]
    OutsideDataDir(String),
    #[error("file exceeds {limit_mb} MiB limit ({actual} bytes)")]
    FileTooLarge { actual: usize, limit_mb: usize },
    #[error("SQL statement rejected: {0}")]
    SqlRejected(String),
    #[error("SQLite query exceeded {secs}s timeout")]
    SqlTimeout { secs: u64 },
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Metadata for a file or directory inside a plugin's data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFileStat {
    pub is_file: bool,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at_ms: i64,
}

/// One directory listing item inside a plugin's data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at_ms: i64,
}

/// Dynamically typed value bound to or returned from per-plugin SQLite queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PluginSqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl ToSql for PluginSqlValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            Self::Null => ToSqlOutput::Borrowed(ValueRef::Null),
            Self::Integer(i) => ToSqlOutput::Borrowed(ValueRef::Integer(*i)),
            Self::Real(f) => ToSqlOutput::Borrowed(ValueRef::Real(*f)),
            Self::Text(s) => ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes())),
            Self::Blob(b) => ToSqlOutput::Borrowed(ValueRef::Blob(b.as_slice())),
        })
    }
}

impl PluginSqlValue {
    fn from_value_ref(v: ValueRef<'_>) -> Self {
        match v {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(i) => Self::Integer(i),
            ValueRef::Real(f) => Self::Real(f),
            ValueRef::Text(bytes) => Self::Text(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }
}

/// Parameter binding style for per-plugin SQLite queries (positional `?` or named `:k` / `@k` / `$k`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PluginSqlParams {
    Positional(Vec<PluginSqlValue>),
    Named(Vec<(String, PluginSqlValue)>),
}

impl Default for PluginSqlParams {
    fn default() -> Self {
        Self::Positional(Vec::new())
    }
}

/// Summary returned by [`PluginStorageManager::sqlite_exec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSqlExecResult {
    pub changes: u64,
    pub last_insert_rowid: i64,
}

/// One row returned by [`PluginStorageManager::sqlite_query`] as `(column_name, value)` pairs.
pub type PluginSqlRow = Vec<(String, PluginSqlValue)>;

type SharedSqliteConn = Arc<Mutex<Connection>>;
type PluginSqliteRelMap = HashMap<String, (PathBuf, SharedSqliteConn)>;

#[derive(Default)]
struct SqliteConnectionCache {
    /// Canonical resolved absolute DB path -> open SQLite handle.
    by_path: HashMap<PathBuf, SharedSqliteConn>,
    /// Fast-path `(plugin_id -> effective_db_rel_path -> (resolved_path, handle))` cache so
    /// repeated SQL calls skip path normalization and per-segment `lstat` symlink walks.
    by_key: HashMap<String, PluginSqliteRelMap>,
}

struct SqlTimeoutGuard<'a> {
    conn: &'a Connection,
}

impl<'a> SqlTimeoutGuard<'a> {
    fn install(conn: &'a Connection, timed_out: &'a AtomicBool, deadline: Instant) -> Self {
        let ptr = timed_out as *const AtomicBool as usize;
        // SAFETY: `timed_out` has lifetime `'a` matching `SqlTimeoutGuard<'a>`, and `Drop`
        // unconditionally clears SQLite's progress handler before `timed_out` can go out of scope.
        conn.progress_handler(
            PLUGIN_SQL_PROGRESS_STEP,
            Some(move || {
                if Instant::now() >= deadline {
                    unsafe { &*(ptr as *const AtomicBool) }.store(true, Ordering::Relaxed);
                    true
                } else {
                    false
                }
            }),
        );
        Self { conn }
    }
}

impl Drop for SqlTimeoutGuard<'_> {
    fn drop(&mut self) {
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}

/// Manages `<workspace>/.floatsuite/data/` and strictly jails each plugin to its own
/// `<workspace>/.floatsuite/data/<plugin-id>/` subdirectory, providing sandboxed file I/O
/// and cached per-plugin WAL SQLite connections.
#[derive(Clone, Default)]
pub struct PluginStorageManager {
    data_root: Arc<RwLock<Option<PathBuf>>>,
    sqlite_cache: Arc<RwLock<SqliteConnectionCache>>,
}

impl std::fmt::Debug for PluginStorageManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let root = self
            .data_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        f.debug_struct("PluginStorageManager")
            .field("data_root", &root)
            .finish()
    }
}

impl PluginStorageManager {
    /// Creates an unattached storage manager (no workspace open yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a storage manager attached to `data_root` (`<workspace>/.floatsuite/data`).
    pub fn for_root(data_root: PathBuf) -> Self {
        let mgr = Self::new();
        mgr.set_data_root(Some(data_root));
        mgr
    }

    /// Attaches or detaches `<workspace>/.floatsuite/data`, closing all cached SQLite handles
    /// from any previous workspace cleanly.
    pub fn set_data_root(&self, root: Option<PathBuf>) {
        // Drop cached SQLite connections before/while swapping root so old handles release WAL files.
        let old_handles: Vec<Arc<Mutex<Connection>>> = {
            let mut cache = self.sqlite_cache.write().unwrap_or_else(|e| e.into_inner());
            cache.by_key.clear();
            let drained = cache.by_path.drain().map(|(_, c)| c).collect();
            let mut guard = self.data_root.write().unwrap_or_else(|e| e.into_inner());
            *guard = root;
            drained
        };
        drop(old_handles);
    }

    /// Returns the currently attached `<workspace>/.floatsuite/data` root, if any.
    pub fn data_root(&self) -> Option<PathBuf> {
        self.data_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the workspace-relative display path for `plugin_id` (e.g. `.floatsuite/data/my-plugin`).
    pub fn dir_display(&self, plugin_id: &str) -> Result<String, PluginStorageError> {
        let safe_id = sanitize_plugin_dir_name(plugin_id)?;
        Ok(format!(".floatsuite/data/{safe_id}"))
    }

    /// Returns the absolute directory path for `plugin_id` inside the attached root.
    pub fn plugin_dir(&self, plugin_id: &str) -> Result<PathBuf, PluginStorageError> {
        let root = self.data_root().ok_or(PluginStorageError::NoWorkspace)?;
        let safe_id = sanitize_plugin_dir_name(plugin_id)?;
        Ok(root.join(safe_id))
    }

    /// Resolves a jailed relative path (`""` or `"."` for the plugin root) inside `plugin_id`'s
    /// directory, rejecting path traversal (`..`), absolute paths, and symlink escapes.
    pub fn resolve_path(
        &self,
        plugin_id: &str,
        rel_path: &str,
    ) -> Result<PathBuf, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, true)?;
        Ok(target)
    }

    /// Ensures `plugin_id`'s root directory exists on disk and returns its absolute path.
    pub fn ensure_plugin_dir(&self, plugin_id: &str) -> Result<PathBuf, PluginStorageError> {
        let dir = self.plugin_dir(plugin_id)?;
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn resolve_plugin_path(
        &self,
        plugin_id: &str,
        rel_path: &str,
        allow_empty: bool,
    ) -> Result<(PathBuf, PathBuf), PluginStorageError> {
        let plugin_dir = self.plugin_dir(plugin_id)?;
        let cleaned = normalize_relative_path(rel_path, allow_empty)?;
        let target = if cleaned.as_os_str().is_empty() {
            plugin_dir.clone()
        } else {
            plugin_dir.join(&cleaned)
        };
        // Reject any symlink component inside the plugin dir that escapes `plugin_dir`.
        verify_no_symlink_escape(&plugin_dir, &cleaned)?;
        Ok((plugin_dir, target))
    }

    fn close_sqlite_handles_under(&self, prefix: &Path) {
        let removed: Vec<Arc<Mutex<Connection>>> = {
            let mut cache = self.sqlite_cache.write().unwrap_or_else(|e| e.into_inner());
            cache.by_key.retain(|_, plugin_map| {
                plugin_map.retain(|_, (path, _)| !(path.as_path() == prefix || path.starts_with(prefix)));
                !plugin_map.is_empty()
            });
            let keys: Vec<PathBuf> = cache
                .by_path
                .keys()
                .filter(|k| k.as_path() == prefix || k.starts_with(prefix))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| cache.by_path.remove(&k))
                .collect()
        };
        drop(removed);
    }

    /// Returns whether `rel_path` exists inside `plugin_id`'s data directory.
    pub fn exists(&self, plugin_id: &str, rel_path: &str) -> Result<bool, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, true)?;
        Ok(target.exists())
    }

    /// Returns file/directory metadata for `rel_path` (or `None` if it does not exist).
    pub fn stat(
        &self,
        plugin_id: &str,
        rel_path: &str,
    ) -> Result<Option<PluginFileStat>, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, true)?;
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return Ok(None);
        };
        if meta.file_type().is_symlink() {
            return Err(PluginStorageError::OutsideDataDir(rel_path.to_owned()));
        }
        Ok(Some(PluginFileStat {
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            size: meta.len(),
            modified_at_ms: metadata_mtime_ms(&meta),
        }))
    }

    /// Lists files and subdirectories inside `rel_dir` (empty string / `"."` for plugin data root).
    pub fn list(
        &self,
        plugin_id: &str,
        rel_dir: &str,
    ) -> Result<Vec<PluginDirEntry>, PluginStorageError> {
        let (plugin_dir, target) = self.resolve_plugin_path(plugin_id, rel_dir, true)?;
        if !target.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&target)? {
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_hidden_sidecar(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&plugin_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.clone());
            out.push(PluginDirEntry {
                name,
                path: rel,
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified_at_ms: metadata_mtime_ms(&meta),
            });
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| cmp_ascii_icase(&a.name, &b.name))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    /// Creates directory `rel_dir` (and any missing parents) inside `plugin_id`'s data directory.
    pub fn mkdir(&self, plugin_id: &str, rel_dir: &str) -> Result<bool, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_dir, true)?;
        let existed = target.is_dir();
        fs::create_dir_all(&target)?;
        Ok(!existed)
    }

    /// Reads raw bytes from `rel_path` (`None` if the file does not exist).
    pub fn read_bytes(
        &self,
        plugin_id: &str,
        rel_path: &str,
    ) -> Result<Option<Vec<u8>>, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, false)?;
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return Ok(None);
        };
        if meta.file_type().is_symlink() {
            return Err(PluginStorageError::OutsideDataDir(rel_path.to_owned()));
        }
        if !meta.is_file() {
            return Err(PluginStorageError::InvalidPath(format!(
                "path is not a file: {rel_path}"
            )));
        }
        let len = meta.len() as usize;
        if len > MAX_PLUGIN_DATA_FILE_BYTES {
            return Err(PluginStorageError::FileTooLarge {
                actual: len,
                limit_mb: MAX_PLUGIN_DATA_FILE_BYTES / (1024 * 1024),
            });
        }
        Ok(Some(fs::read(&target)?))
    }

    /// Reads UTF-8 text from `rel_path` (`None` if the file does not exist).
    pub fn read_text(
        &self,
        plugin_id: &str,
        rel_path: &str,
    ) -> Result<Option<String>, PluginStorageError> {
        let Some(bytes) = self.read_bytes(plugin_id, rel_path)? else {
            return Ok(None);
        };
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Atomically writes `bytes` to `rel_path` inside `plugin_id`'s data directory.
    pub fn write_bytes(
        &self,
        plugin_id: &str,
        rel_path: &str,
        bytes: &[u8],
    ) -> Result<(), PluginStorageError> {
        if bytes.len() > MAX_PLUGIN_DATA_FILE_BYTES {
            return Err(PluginStorageError::FileTooLarge {
                actual: bytes.len(),
                limit_mb: MAX_PLUGIN_DATA_FILE_BYTES / (1024 * 1024),
            });
        }
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, false)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write_bytes(&target, bytes)?;
        Ok(())
    }

    /// Atomically writes UTF-8 `text` to `rel_path` inside `plugin_id`'s data directory.
    pub fn write_text(
        &self,
        plugin_id: &str,
        rel_path: &str,
        text: &str,
    ) -> Result<(), PluginStorageError> {
        self.write_bytes(plugin_id, rel_path, text.as_bytes())
    }

    /// Appends UTF-8 `text` to `rel_path` (creating missing parent directories and the file).
    pub fn append_text(
        &self,
        plugin_id: &str,
        rel_path: &str,
        text: &str,
    ) -> Result<(), PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, false)?;
        let existing_len = fs::symlink_metadata(&target)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        let next_len = existing_len.saturating_add(text.len());
        if next_len > MAX_PLUGIN_DATA_FILE_BYTES {
            return Err(PluginStorageError::FileTooLarge {
                actual: next_len,
                limit_mb: MAX_PLUGIN_DATA_FILE_BYTES / (1024 * 1024),
            });
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&target)?;
        file.write_all(text.as_bytes())?;
        Ok(())
    }

    /// Removes a file or subdirectory inside `plugin_id`'s data directory.
    pub fn remove(&self, plugin_id: &str, rel_path: &str) -> Result<bool, PluginStorageError> {
        let (_, target) = self.resolve_plugin_path(plugin_id, rel_path, false)?;
        self.close_sqlite_handles_under(&target);
        let Ok(meta) = fs::symlink_metadata(&target) else {
            return Ok(false);
        };
        if meta.file_type().is_symlink() {
            return Err(PluginStorageError::OutsideDataDir(rel_path.to_owned()));
        }
        if meta.is_dir() {
            fs::remove_dir_all(&target)?;
        } else {
            fs::remove_file(&target)?;
            // Clean up matching SQLite sidecars if the removed file was a `.db`/`.sqlite` file.
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = target.as_os_str().to_os_string();
                sidecar.push(suffix);
                let p = PathBuf::from(sidecar);
                if p.is_file() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        Ok(true)
    }

    /// Clears all files and subdirectories inside `plugin_id`'s data directory.
    pub fn clear(&self, plugin_id: &str) -> Result<bool, PluginStorageError> {
        let plugin_dir = self.plugin_dir(plugin_id)?;
        self.close_sqlite_handles_under(&plugin_dir);
        if !plugin_dir.exists() {
            return Ok(false);
        }
        let mut removed_any = false;
        for entry in fs::read_dir(&plugin_dir)? {
            let Ok(entry) = entry else {
                continue;
            };
            let p = entry.path();
            if p.is_dir() {
                fs::remove_dir_all(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
            removed_any = true;
        }
        Ok(removed_any)
    }

    fn open_or_get_sqlite(
        &self,
        plugin_id: &str,
        db_rel_path: &str,
        create_if_missing: bool,
    ) -> Result<Option<Arc<Mutex<Connection>>>, PluginStorageError> {
        let trimmed_rel = db_rel_path.trim();
        let effective = if trimmed_rel.is_empty() {
            "store.db"
        } else {
            trimmed_rel
        };
        // Fast path: concurrent read lock, zero allocations, and zero filesystem `lstat` walks on
        // cached `(plugin_id, rel_path)` hits.
        if let Some(existing) = self
            .sqlite_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .by_key
            .get(plugin_id)
            .and_then(|m| m.get(effective))
            .map(|(_, conn)| Arc::clone(conn))
        {
            return Ok(Some(existing));
        }

        let (_, target) = self.resolve_plugin_path(plugin_id, effective, false)?;
        {
            let mut cache = self.sqlite_cache.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cache.by_path.get(&target).cloned() {
                cache
                    .by_key
                    .entry(plugin_id.to_owned())
                    .or_default()
                    .insert(effective.to_owned(), (target, Arc::clone(&existing)));
                return Ok(Some(existing));
            }
        }
        if !create_if_missing && !target.is_file() {
            return Ok(None);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&target, flags)?;
        conn.set_prepared_statement_cache_capacity(PLUGIN_SQL_STMT_CACHE_CAPACITY);
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -8192;
             PRAGMA mmap_size = 67108864;",
        )?;
        // Sandbox authorizer: allow full DDL/DML on the plugin's own `.db` file while
        // forbidding `ATTACH` / `DETACH` / `LOAD_EXTENSION` so SQLite can never escape the jail.
        conn.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| match ctx.action {
            AuthAction::Attach { .. } | AuthAction::Detach { .. } => {
                rusqlite::hooks::Authorization::Deny
            }
            AuthAction::Function { function_name }
                if function_name.eq_ignore_ascii_case("load_extension") =>
            {
                rusqlite::hooks::Authorization::Deny
            }
            _ => rusqlite::hooks::Authorization::Allow,
        }));
        let handle = Arc::new(Mutex::new(conn));
        let mut cache = self.sqlite_cache.write().unwrap_or_else(|e| e.into_inner());
        let entry = cache
            .by_path
            .entry(target.clone())
            .or_insert_with(|| Arc::clone(&handle))
            .clone();
        cache
            .by_key
            .entry(plugin_id.to_owned())
            .or_default()
            .insert(effective.to_owned(), (target, Arc::clone(&entry)));
        Ok(Some(entry))
    }

    /// Executes a SQL statement (DDL/DML/transaction control) against a plugin-owned SQLite
    /// file at `<workspace>/.floatsuite/data/<plugin-id>/<db_rel_path>`.
    pub fn sqlite_exec(
        &self,
        plugin_id: &str,
        db_rel_path: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> Result<PluginSqlExecResult, PluginStorageError> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(PluginStorageError::SqlRejected(
                "SQL statement cannot be empty".to_owned(),
            ));
        }
        let handle = self
            .open_or_get_sqlite(plugin_id, db_rel_path, true)?
            .expect("create_if_missing=true always opens connection");
        let conn = handle.lock().unwrap_or_else(|e| e.into_inner());
        let has_params = match params {
            PluginSqlParams::Positional(v) => !v.is_empty(),
            PluginSqlParams::Named(v) => !v.is_empty(),
        };
        let timed_out = AtomicBool::new(false);
        let deadline = Instant::now() + PLUGIN_SQL_TIMEOUT;
        let result = {
            let _guard = SqlTimeoutGuard::install(&conn, &timed_out, deadline);
            if !has_params && trimmed.contains(';') {
                conn.execute_batch(trimmed).map(|()| PluginSqlExecResult {
                    changes: conn.changes(),
                    last_insert_rowid: conn.last_insert_rowid(),
                })
            } else {
                (|| -> rusqlite::Result<PluginSqlExecResult> {
                    let mut stmt = conn.prepare_cached(trimmed)?;
                    let changes = execute_with_params(&mut stmt, params)? as u64;
                    Ok(PluginSqlExecResult {
                        changes,
                        last_insert_rowid: conn.last_insert_rowid(),
                    })
                })()
            }
        };
        if timed_out.load(Ordering::Relaxed) {
            return Err(PluginStorageError::SqlTimeout {
                secs: PLUGIN_SQL_TIMEOUT.as_secs(),
            });
        }
        Ok(result?)
    }

    /// Executes a read query and returns `(column_names, rows)` without repeating column-name
    /// `String` clones per row (ideal for marshalling large result sets into JS objects with
    /// interned property atoms).
    pub fn sqlite_query_table(
        &self,
        plugin_id: &str,
        db_rel_path: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> Result<(Vec<String>, Vec<Vec<PluginSqlValue>>), PluginStorageError> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(PluginStorageError::SqlRejected(
                "SQL query cannot be empty".to_owned(),
            ));
        }
        let Some(handle) = self.open_or_get_sqlite(plugin_id, db_rel_path, false)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let conn = handle.lock().unwrap_or_else(|e| e.into_inner());
        let timed_out = AtomicBool::new(false);
        let deadline = Instant::now() + PLUGIN_SQL_TIMEOUT;
        let res = {
            let _guard = SqlTimeoutGuard::install(&conn, &timed_out, deadline);
            (|| -> rusqlite::Result<(Vec<String>, Vec<Vec<PluginSqlValue>>)> {
                let mut stmt = conn.prepare_cached(trimmed)?;
                let col_names: Vec<String> = stmt
                    .column_names()
                    .into_iter()
                    .map(ToOwned::to_owned)
                    .collect();
                let col_count = col_names.len();
                let mut rows_out = Vec::new();
                let mut raw_rows = query_with_params(&mut stmt, params)?;
                while let Some(row) = raw_rows.next()? {
                    if rows_out.len() >= MAX_PLUGIN_SQL_ROWS {
                        break;
                    }
                    let mut vals = Vec::with_capacity(col_count);
                    for i in 0..col_count {
                        vals.push(PluginSqlValue::from_value_ref(row.get_ref(i)?));
                    }
                    rows_out.push(vals);
                }
                Ok((col_names, rows_out))
            })()
        };
        if timed_out.load(Ordering::Relaxed) {
            return Err(PluginStorageError::SqlTimeout {
                secs: PLUGIN_SQL_TIMEOUT.as_secs(),
            });
        }
        Ok(res?)
    }

    /// Executes a read query against `<workspace>/.floatsuite/data/<plugin-id>/<db_rel_path>`.
    /// Returns an empty `Vec` if the `.db` file has not been created yet.
    pub fn sqlite_query(
        &self,
        plugin_id: &str,
        db_rel_path: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> Result<Vec<PluginSqlRow>, PluginStorageError> {
        let (col_names, raw_rows) = self.sqlite_query_table(plugin_id, db_rel_path, sql, params)?;
        let mut rows_out = Vec::with_capacity(raw_rows.len());
        for vals in raw_rows {
            let mut cols = Vec::with_capacity(col_names.len());
            for (name, val) in col_names.iter().zip(vals) {
                cols.push((name.clone(), val));
            }
            rows_out.push(cols);
        }
        Ok(rows_out)
    }

    /// Lists user tables inside `<workspace>/.floatsuite/data/<plugin-id>/<db_rel_path>`.
    pub fn sqlite_tables(
        &self,
        plugin_id: &str,
        db_rel_path: &str,
    ) -> Result<Vec<String>, PluginStorageError> {
        let Some(handle) = self.open_or_get_sqlite(plugin_id, db_rel_path, false)? else {
            return Ok(Vec::new());
        };
        let conn = handle.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare_cached(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name ASC",
        )?;
        let iter = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for name in iter {
            out.push(name?);
        }
        Ok(out)
    }
}

fn execute_with_params(
    stmt: &mut rusqlite::Statement<'_>,
    params: &PluginSqlParams,
) -> rusqlite::Result<usize> {
    match params {
        PluginSqlParams::Positional(vals) => stmt.execute(rusqlite::params_from_iter(vals.iter())),
        PluginSqlParams::Named(pairs) => {
            let names: Vec<Cow<'_, str>> = pairs
                .iter()
                .map(|(k, _)| normalize_named_param(k))
                .collect();
            let refs: Vec<(&str, &dyn ToSql)> = names
                .iter()
                .zip(pairs.iter())
                .map(|(k, (_, v))| (k.as_ref(), v as &dyn ToSql))
                .collect();
            stmt.execute(refs.as_slice())
        }
    }
}

fn query_with_params<'a>(
    stmt: &'a mut rusqlite::Statement<'_>,
    params: &PluginSqlParams,
) -> rusqlite::Result<rusqlite::Rows<'a>> {
    match params {
        PluginSqlParams::Positional(vals) => stmt.query(rusqlite::params_from_iter(vals.iter())),
        PluginSqlParams::Named(pairs) => {
            let names: Vec<Cow<'_, str>> = pairs
                .iter()
                .map(|(k, _)| normalize_named_param(k))
                .collect();
            let refs: Vec<(&str, &dyn ToSql)> = names
                .iter()
                .zip(pairs.iter())
                .map(|(k, (_, v))| (k.as_ref(), v as &dyn ToSql))
                .collect();
            stmt.query(refs.as_slice())
        }
    }
}

#[inline]
fn cmp_ascii_icase(a: &str, b: &str) -> std::cmp::Ordering {
    for (&ab, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn normalize_named_param(key: &str) -> Cow<'_, str> {
    if key.starts_with(':') || key.starts_with('@') || key.starts_with('$') {
        Cow::Borrowed(key)
    } else {
        Cow::Owned(format!(":{key}"))
    }
}

fn sanitize_plugin_dir_name(plugin_id: &str) -> Result<String, PluginStorageError> {
    let trimmed = plugin_id.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(PluginStorageError::InvalidPluginId(plugin_id.to_owned()));
    }
    let safe: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches('.').to_owned();
    if safe.is_empty() || is_windows_reserved(&safe) {
        return Err(PluginStorageError::InvalidPluginId(plugin_id.to_owned()));
    }
    Ok(safe)
}

fn normalize_relative_path(rel: &str, allow_empty: bool) -> Result<PathBuf, PluginStorageError> {
    if rel.contains('\0') {
        return Err(PluginStorageError::InvalidPath(rel.to_owned()));
    }
    let normalized = rel.trim().replace('\\', "/");
    if normalized.is_empty() || normalized == "." {
        return if allow_empty {
            Ok(PathBuf::new())
        } else {
            Err(PluginStorageError::InvalidPath(
                "relative path cannot be empty".to_owned(),
            ))
        };
    }
    if normalized.starts_with('/') || normalized.starts_with('~') {
        return Err(PluginStorageError::OutsideDataDir(rel.to_owned()));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || is_windows_reserved(&s) || s.contains(':') {
                    return Err(PluginStorageError::InvalidPath(rel.to_owned()));
                }
                out.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PluginStorageError::OutsideDataDir(rel.to_owned()));
            }
        }
    }
    if out.as_os_str().is_empty() && !allow_empty {
        return Err(PluginStorageError::InvalidPath(rel.to_owned()));
    }
    Ok(out)
}

fn verify_no_symlink_escape(plugin_dir: &Path, rel: &Path) -> Result<(), PluginStorageError> {
    if let Ok(meta) = fs::symlink_metadata(plugin_dir)
        && meta.file_type().is_symlink()
    {
        return Err(PluginStorageError::OutsideDataDir(
            plugin_dir.display().to_string(),
        ));
    }
    let mut cur = plugin_dir.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(PluginStorageError::OutsideDataDir(
                rel.display().to_string(),
            ));
        }
    }
    Ok(())
}

fn is_windows_reserved(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim();
    if base.eq_ignore_ascii_case("CON")
        || base.eq_ignore_ascii_case("PRN")
        || base.eq_ignore_ascii_case("AUX")
        || base.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    if base.len() == 4 && base.is_ascii() {
        let prefix = &base[..3];
        let last = base.as_bytes()[3];
        if (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && (b'1'..=b'9').contains(&last)
        {
            return true;
        }
    }
    false
}

fn is_hidden_sidecar(name: &str) -> bool {
    name.ends_with("-wal")
        || name.ends_with("-shm")
        || name.ends_with("-journal")
        || name.contains(".floatsuite-tmp-")
}

fn metadata_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{name}.floatsuite-tmp-{}-{seq:x}",
        std::process::id(),
    ));
    if fs::write(&tmp, bytes).is_ok() {
        if fs::rename(&tmp, path).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
    }
    fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_storage_jails_files_and_supports_json_jsonl_binary_and_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PluginStorageManager::for_root(dir.path().join("data"));

        assert_eq!(mgr.dir_display("demo-plugin").unwrap(), ".floatsuite/data/demo-plugin");
        assert!(!mgr.exists("demo-plugin", "state.json").unwrap());
        assert_eq!(mgr.read_text("demo-plugin", "state.json").unwrap(), None);

        mgr.write_text("demo-plugin", "nested/config.json", r#"{"ok":true}"#)
            .expect("write text");
        assert!(mgr.exists("demo-plugin", "nested/config.json").unwrap());
        assert_eq!(
            mgr.read_text("demo-plugin", "nested/config.json").unwrap().as_deref(),
            Some(r#"{"ok":true}"#)
        );

        mgr.append_text("demo-plugin", "events.jsonl", "{\"a\":1}\n")
            .expect("append 1");
        mgr.append_text("demo-plugin", "events.jsonl", "{\"a\":2}\n")
            .expect("append 2");
        assert_eq!(
            mgr.read_text("demo-plugin", "events.jsonl").unwrap().as_deref(),
            Some("{\"a\":1}\n{\"a\":2}\n")
        );

        mgr.write_bytes("demo-plugin", "blob.bin", &[0, 1, 2, 255])
            .expect("write bin");
        assert_eq!(
            mgr.read_bytes("demo-plugin", "blob.bin").unwrap(),
            Some(vec![0, 1, 2, 255])
        );

        let entries = mgr.list("demo-plugin", "").expect("list root");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "nested");
        assert!(entries[0].is_dir);

        // Path traversal and absolute escapes are rejected.
        assert!(mgr.read_text("demo-plugin", "../other/secret.txt").is_err());
        assert!(mgr.write_text("demo-plugin", "/tmp/evil.txt", "x").is_err());
        assert!(mgr.write_text("demo-plugin", "CON", "x").is_err());
        assert!(mgr.write_text("demo-plugin", "COM1.txt", "x").is_err());

        // 4-byte non-ASCII UTF-8 stems never panic on char-boundary slicing.
        for name in ["a中.txt", "🔥.txt", "αβ.txt", "a中"] {
            mgr.write_text("demo-plugin", name, "utf8-ok")
                .expect("write 4-byte utf8 filename");
            assert_eq!(
                mgr.read_text("demo-plugin", name).unwrap().as_deref(),
                Some("utf8-ok")
            );
            assert!(mgr.remove("demo-plugin", name).unwrap());
        }

        // Cross-plugin isolation.
        assert_eq!(mgr.read_text("other-plugin", "events.jsonl").unwrap(), None);

        assert!(mgr.remove("demo-plugin", "nested").unwrap());
        assert!(!mgr.exists("demo-plugin", "nested").unwrap());
        assert!(mgr.clear("demo-plugin").unwrap());
        assert!(mgr.list("demo-plugin", "").unwrap().is_empty());
    }

    #[test]
    fn plugin_storage_supports_isolated_per_plugin_sqlite_and_blocks_attach() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PluginStorageManager::for_root(dir.path().join("data"));

        // Non-existent db returns empty query/tables without creating a file.
        assert!(mgr.sqlite_tables("fp", "findings.db").unwrap().is_empty());
        assert!(!dir.path().join("data/fp/findings.db").exists());

        // Plugin owns the whole `.db` file and can name tables freely (no forced prefixes).
        mgr.sqlite_exec(
            "fp",
            "findings.db",
            "CREATE TABLE findings (id INTEGER PRIMARY KEY, host TEXT NOT NULL, framework TEXT)",
            &PluginSqlParams::default(),
        )
        .expect("create table");
        assert!(dir.path().join("data/fp/findings.db").is_file());

        let ins = mgr
            .sqlite_exec(
                "fp",
                "findings.db",
                "INSERT INTO findings (host, framework) VALUES (?, ?)",
                &PluginSqlParams::Positional(vec![
                    PluginSqlValue::Text("api.example.com".to_owned()),
                    PluginSqlValue::Text("Shiro".to_owned()),
                ]),
            )
            .expect("insert");
        assert_eq!(ins.changes, 1);
        assert_eq!(ins.last_insert_rowid, 1);

        let rows = mgr
            .sqlite_query(
                "fp",
                "findings.db",
                "SELECT host, framework FROM findings WHERE host = :h",
                &PluginSqlParams::Named(vec![(
                    "h".to_owned(),
                    PluginSqlValue::Text("api.example.com".to_owned()),
                )]),
            )
            .expect("query");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            vec![
                ("host".to_owned(), PluginSqlValue::Text("api.example.com".to_owned())),
                ("framework".to_owned(), PluginSqlValue::Text("Shiro".to_owned())),
            ]
        );
        assert_eq!(
            mgr.sqlite_tables("fp", "findings.db").unwrap(),
            vec!["findings".to_owned()]
        );

        // ATTACH DATABASE is blocked by authorizer to preserve sandbox.
        let attach_err = mgr.sqlite_exec(
            "fp",
            "findings.db",
            "ATTACH DATABASE '/tmp/escape.db' AS ext",
            &PluginSqlParams::default(),
        );
        assert!(attach_err.is_err(), "ATTACH must be blocked by SQLite authorizer");

        // Deleting the `.db` file closes cached handles cleanly and removes sidecars.
        assert!(mgr.remove("fp", "findings.db").unwrap());
        assert!(!dir.path().join("data/fp/findings.db").exists());
    }

    #[test]
    fn sqlite_key_cache_binds_all_types_clears_progress_guard_and_invalidates_cleanly() {
        let dir1 = tempfile::tempdir().expect("tempdir 1");
        let dir2 = tempfile::tempdir().expect("tempdir 2");
        let mgr = PluginStorageManager::for_root(dir1.path().join("data"));

        mgr.sqlite_exec(
            "demo",
            "types.db",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, n INTEGER, r REAL, t TEXT, b BLOB, opt TEXT)",
            &PluginSqlParams::default(),
        )
        .expect("create table");

        // Bind all PluginSqlValue variants via zero-clone ToSql (positional and named).
        mgr.sqlite_exec(
            "demo",
            "types.db",
            "INSERT INTO items (n, r, t, b, opt) VALUES (?, ?, ?, ?, ?)",
            &PluginSqlParams::Positional(vec![
                PluginSqlValue::Integer(42),
                PluginSqlValue::Real(3.5),
                PluginSqlValue::Text("hello".to_owned()),
                PluginSqlValue::Blob(vec![1, 2, 3, 255]),
                PluginSqlValue::Null,
            ]),
        )
        .expect("positional insert");

        // Syntax error must cleanly drop SqlTimeoutGuard and not poison subsequent queries.
        assert!(
            mgr.sqlite_exec("demo", "types.db", "SELECT FROM INVALID SYNTAX", &PluginSqlParams::default())
                .is_err()
        );

        let rows = mgr
            .sqlite_query(
                "demo",
                "types.db",
                "SELECT n, r, t, b, opt FROM items WHERE t = :text_val AND n = :num_val",
                &PluginSqlParams::Named(vec![
                    (":text_val".to_owned(), PluginSqlValue::Text("hello".to_owned())),
                    ("num_val".to_owned(), PluginSqlValue::Integer(42)),
                ]),
            )
            .expect("named query on cache hit");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].1, PluginSqlValue::Integer(42));
        assert_eq!(rows[0][1].1, PluginSqlValue::Real(3.5));
        assert_eq!(rows[0][2].1, PluginSqlValue::Text("hello".to_owned()));
        assert_eq!(rows[0][3].1, PluginSqlValue::Blob(vec![1, 2, 3, 255]));
        assert_eq!(rows[0][4].1, PluginSqlValue::Null);

        // Switching data root invalidates `(plugin_id, rel_path)` cache completely.
        mgr.set_data_root(Some(dir2.path().join("data")));
        assert!(mgr.sqlite_query("demo", "types.db", "SELECT * FROM items", &PluginSqlParams::default()).unwrap().is_empty());

        // Detaching workspace invalidates cache and returns NoWorkspace.
        mgr.set_data_root(None);
        assert!(matches!(
            mgr.sqlite_tables("demo", "types.db"),
            Err(PluginStorageError::NoWorkspace)
        ));

        // Reattaching dir1 and calling clear() invalidates cached handles cleanly.
        mgr.set_data_root(Some(dir1.path().join("data")));
        assert_eq!(mgr.sqlite_tables("demo", "types.db").unwrap(), vec!["items".to_owned()]);
        // Verify columnar `sqlite_query_table` matches `sqlite_query` without per-row key clones.
        let (cols, table_rows) = mgr
            .sqlite_query_table("demo", "types.db", "SELECT n, t FROM items", &PluginSqlParams::default())
            .expect("sqlite_query_table");
        assert_eq!(cols, vec!["n".to_owned(), "t".to_owned()]);
        assert_eq!(
            table_rows,
            vec![vec![
                PluginSqlValue::Integer(42),
                PluginSqlValue::Text("hello".to_owned()),
            ]]
        );
        assert!(mgr.clear("demo").unwrap());
        assert!(mgr.sqlite_tables("demo", "types.db").unwrap().is_empty());
    }
}
