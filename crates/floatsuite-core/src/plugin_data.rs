//! SQLite WAL persistence store for FloatSuite plugin KV state (`plugin_kv`), structured
//! per-plugin history records (`plugin_records`), custom plugin tables (`plugin_*`), and
//! workspace AI chat sessions (`ai_sessions` / `ai_messages`).
//!
//! Backed by `<workspace>/.floatsuite/data.db` (strictly workspace-isolated project data).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum serialized payload size of a single `plugin_records` row (256 KiB).
pub const MAX_PLUGIN_RECORD_BYTES: usize = 256 * 1024;
/// Maximum number of `plugin_records` rows retained per plugin (oldest rows pruned automatically).
pub const MAX_PLUGIN_RECORDS_PER_PLUGIN: usize = 50_000;
/// Default limit for `query_records`.
pub const DEFAULT_PLUGIN_RECORD_LIMIT: usize = 50;
/// Hard maximum limit for a single `query_records` call.
pub const MAX_PLUGIN_RECORD_LIMIT: usize = 500;
/// Maximum number of custom `plugin_*` tables a single plugin may own per database.
pub const MAX_CUSTOM_TABLES_PER_PLUGIN: usize = 32;
/// Maximum number of rows returned by a single `query_plugin_sql` call.
pub const MAX_PLUGIN_SQL_QUERY_ROWS: usize = 20_000;
/// Maximum size in bytes of a single SQLite TEXT or BLOB parameter/cell in `floatsuite.db`.
pub const MAX_PLUGIN_SQL_VALUE_BYTES: usize = 1024 * 1024;
/// Hard execution timeout for a single plugin SQL statement (guards against recursive CTE DoS).
pub const PLUGIN_SQL_TIMEOUT: Duration = Duration::from_millis(5_000);
/// Reserved system table names in `data.db` inaccessible to plugin SQL.
const RESERVED_SYSTEM_TABLES: &[&str] = &[
    "plugin_kv",
    "plugin_records",
    "plugin_tables",
    "ai_sessions",
    "ai_messages",
];
/// Maximum identifier length for plugin tables, indexes, and columns.
const MAX_SQL_IDENT_LEN: usize = 64;

const BUSY_TIMEOUT_SECS: u64 = 5;
const STATEMENT_CACHE_CAPACITY: usize = 64;

const INIT_PLUGIN_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -16384;
PRAGMA mmap_size = 268435456;
PRAGMA journal_size_limit = 67108864;

CREATE TABLE IF NOT EXISTS plugin_kv (
    plugin_id  TEXT NOT NULL,
    key        TEXT NOT NULL,
    value_json TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (plugin_id, key)
);

CREATE TABLE IF NOT EXISTS plugin_records (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_id   TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    kind        TEXT NOT NULL DEFAULT '',
    host        TEXT NOT NULL DEFAULT '',
    path        TEXT NOT NULL DEFAULT '',
    title       TEXT NOT NULL DEFAULT '',
    summary     TEXT NOT NULL DEFAULT '',
    tags        TEXT NOT NULL DEFAULT '[]',
    data_json   TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS plugin_tables (
    table_name TEXT PRIMARY KEY COLLATE NOCASE,
    plugin_id  TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_id
    ON plugin_records (plugin_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_kind
    ON plugin_records (plugin_id, kind, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_host
    ON plugin_records (plugin_id, host COLLATE NOCASE, id DESC);
"#;

const INIT_AI_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS ai_sessions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    title       TEXT NOT NULL DEFAULT '新会话',
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ai_messages (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id    INTEGER NOT NULL,
    seq           INTEGER NOT NULL,
    role          TEXT NOT NULL,
    content       TEXT NOT NULL DEFAULT '',
    reasoning     TEXT NOT NULL DEFAULT '',
    thinking_secs REAL,
    context_label TEXT,
    wire_content  TEXT NOT NULL DEFAULT '',
    images_json   TEXT NOT NULL DEFAULT '[]',
    tools_json    TEXT NOT NULL DEFAULT '[]',
    interrupted   INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_ai_messages_session_seq
    ON ai_messages (session_id, seq ASC);
"#;

/// Errors returned by [`PluginDataStore`].
#[derive(Debug, Error)]
pub enum PluginDataError {
    #[error("failed to prepare plugin database directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("plugin sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("plugin record serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("{0}")]
    Limit(String),
    #[error("{0}")]
    Denied(String),
    #[error("plugin data store lock poisoned")]
    LockPoisoned,
}

/// Metadata for a registered custom `plugin_*` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTableInfo {
    pub name: String,
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    pub own: bool,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

/// Result returned from [`PluginDataStore::register_plugin_table`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterTableResult {
    pub table: String,
    #[serde(rename = "pluginId")]
    pub plugin_id: String,
    pub created: bool,
}

/// Result returned from [`PluginDataStore::exec_plugin_sql`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSqlExecResult {
    pub changes: u64,
    #[serde(rename = "lastInsertRowid")]
    pub last_insert_rowid: i64,
}

/// Index specification accepted by [`PluginDataStore::register_plugin_table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTableIndexSpec {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// Typed SQLite value used for parameter binding and query results in `fs.db`.
#[derive(Debug, Clone, PartialEq)]
pub enum PluginSqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl PluginSqlValue {
    fn validate_size(&self) -> Result<(), PluginDataError> {
        match self {
            Self::Text(s) if s.len() > MAX_PLUGIN_SQL_VALUE_BYTES => Err(PluginDataError::Limit(
                format!(
                    "SQL text value exceeded {} KiB limit ({} bytes)",
                    MAX_PLUGIN_SQL_VALUE_BYTES / 1024,
                    s.len()
                ),
            )),
            Self::Blob(b) if b.len() > MAX_PLUGIN_SQL_VALUE_BYTES => Err(PluginDataError::Limit(
                format!(
                    "SQL blob value exceeded {} KiB limit ({} bytes)",
                    MAX_PLUGIN_SQL_VALUE_BYTES / 1024,
                    b.len()
                ),
            )),
            _ => Ok(()),
        }
    }

    fn to_rusqlite(&self) -> rusqlite::types::Value {
        match self {
            Self::Null => rusqlite::types::Value::Null,
            Self::Integer(v) => rusqlite::types::Value::Integer(*v),
            Self::Real(v) => rusqlite::types::Value::Real(*v),
            Self::Text(v) => rusqlite::types::Value::Text(v.clone()),
            Self::Blob(v) => rusqlite::types::Value::Blob(v.clone()),
        }
    }
}

/// Positional or named parameters passed to [`PluginDataStore::exec_plugin_sql`] /
/// [`PluginDataStore::query_plugin_sql`].
#[derive(Debug, Clone, Default)]
pub enum PluginSqlParams {
    #[default]
    None,
    Positional(Vec<PluginSqlValue>),
    Named(Vec<(String, PluginSqlValue)>),
}

/// One row returned from [`PluginDataStore::query_plugin_sql`] as `(column_name, value)` pairs.
pub type PluginSqlRow = Vec<(String, PluginSqlValue)>;

/// Metadata summary for one persisted AI assistant conversation session in `data.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSessionSummary {
    pub id: i64,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: u64,
}

/// Serializable image attachment stored inside `ai_messages.images_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAiImage {
    pub id: u64,
    pub label: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: usize,
    pub data_url: String,
}

/// Serializable tool-call step stored inside `ai_messages.tools_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAiToolCall {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub output_preview: String,
    pub ok: bool,
    pub done: bool,
}

/// Persisted AI chat message row in `ai_messages`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedAiMessage {
    pub role: String,
    pub content: String,
    pub reasoning: String,
    pub thinking_secs: Option<f32>,
    pub context_label: Option<String>,
    pub wire_content: String,
    #[serde(default)]
    pub images: Vec<PersistedAiImage>,
    #[serde(default)]
    pub tool_calls: Vec<PersistedAiToolCall>,
    #[serde(default)]
    pub interrupted: bool,
}

/// Sort order for `plugin_records` queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginRecordOrder {
    #[default]
    Desc,
    Asc,
}

/// Input payload accepted by [`PluginDataStore::append_record`].
#[derive(Debug, Clone, Default)]
pub struct NewPluginRecord {
    pub kind: String,
    pub host: String,
    pub path: String,
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub data: serde_json::Value,
}

/// Persisted structured record returned from [`PluginDataStore::query_records`] and
/// [`PluginDataStore::get_record`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRecord {
    pub id: i64,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    pub kind: String,
    pub host: String,
    pub path: String,
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub data: serde_json::Value,
}

/// Query filter for [`PluginDataStore::query_records`] and [`PluginDataStore::count_records`].
#[derive(Debug, Clone, Default)]
pub struct PluginRecordFilter {
    pub search: Option<String>,
    pub kind: Option<String>,
    pub host: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub order: PluginRecordOrder,
}

struct PluginDataInner {
    conn: Connection,
    /// Per-plugin cached `plugin_records` row counts so `append_record` stays O(1) without
    /// scanning `SELECT COUNT(*)` on every insert.
    record_counts: HashMap<String, usize>,
}

/// Thread-safe SQLite WAL store holding `plugin_kv` and `plugin_records`.
pub struct PluginDataStore {
    inner: Mutex<PluginDataInner>,
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn parse_record_row(row: &Row<'_>) -> rusqlite::Result<PluginRecord> {
    let tags_raw: String = row.get(7)?;
    let data_raw: String = row.get(8)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    let data: serde_json::Value =
        serde_json::from_str(&data_raw).unwrap_or_else(|_| serde_json::json!({}));
    Ok(PluginRecord {
        id: row.get(0)?,
        created_at: row.get(1)?,
        kind: row.get(2)?,
        host: row.get(3)?,
        path: row.get(4)?,
        title: row.get(5)?,
        summary: row.get(6)?,
        tags,
        data,
    })
}

fn build_record_where(
    plugin_id: &str,
    filter: &PluginRecordFilter,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = vec!["plugin_id = ?".to_owned()];
    let mut bind = vec![rusqlite::types::Value::Text(plugin_id.to_owned())];

    if let Some(kind) = filter.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("kind = ?".to_owned());
        bind.push(rusqlite::types::Value::Text(kind.to_owned()));
    }
    if let Some(host) = filter.host.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("host = ? COLLATE NOCASE".to_owned());
        bind.push(rusqlite::types::Value::Text(host.to_owned()));
    }
    if let Some(tag) = filter.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("EXISTS (SELECT 1 FROM json_each(tags) WHERE value = ?)".to_owned());
        bind.push(rusqlite::types::Value::Text(tag.to_owned()));
    }
    if let Some(search) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pat = format!("%{}%", escape_like(search));
        clauses.push(
            "(host LIKE ? ESCAPE '\\' OR path LIKE ? ESCAPE '\\' OR title LIKE ? ESCAPE '\\' \
              OR summary LIKE ? ESCAPE '\\' OR tags LIKE ? ESCAPE '\\' OR data_json LIKE ? ESCAPE '\\')"
                .to_owned(),
        );
        for _ in 0..6 {
            bind.push(rusqlite::types::Value::Text(pat.clone()));
        }
    }

    (clauses.join(" AND "), bind)
}

impl PluginDataStore {
    /// Opens or creates the workspace SQLite WAL database at `path` and initializes all plugin
    /// and AI session tables.
    pub fn open(path: &Path) -> Result<Self, PluginDataError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        conn.execute_batch(INIT_PLUGIN_SQL)?;
        conn.execute_batch(INIT_AI_SQL)?;
        Ok(Self {
            inner: Mutex::new(PluginDataInner {
                conn,
                record_counts: HashMap::new(),
            }),
        })
    }

    /// Opens an ephemeral in-memory SQLite database initialized with the full plugin schema.
    /// Used for isolated sandbox plugin verification without touching workspace `data.db`.
    pub fn open_in_memory() -> Result<Self, PluginDataError> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        conn.execute_batch(INIT_PLUGIN_SQL)?;
        conn.execute_batch(INIT_AI_SQL)?;
        Ok(Self {
            inner: Mutex::new(PluginDataInner {
                conn,
                record_counts: HashMap::new(),
            }),
        })
    }

    /// Loads every persisted KV entry grouped by `plugin_id` (`plugin_id -> key -> (value, size)`).
    #[allow(clippy::type_complexity)]
    pub fn load_all_kv(
        &self,
    ) -> Result<HashMap<String, HashMap<String, (serde_json::Value, usize)>>, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner
            .conn
            .prepare_cached("SELECT plugin_id, key, value_json, size_bytes FROM plugin_kv")?;
        let mut rows = stmt.query([])?;
        let mut out: HashMap<String, HashMap<String, (serde_json::Value, usize)>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let pid: String = row.get(0)?;
            let key: String = row.get(1)?;
            let raw_json: String = row.get(2)?;
            let size: i64 = row.get(3)?;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json) {
                let bytes = usize::try_from(size).unwrap_or(raw_json.len());
                out.entry(pid).or_default().insert(key, (val, bytes));
            }
        }
        Ok(out)
    }

    /// Upserts one serialized KV entry for `plugin_id`.
    pub fn set_kv(
        &self,
        plugin_id: &str,
        key: &str,
        value_json: &str,
        size_bytes: usize,
    ) -> Result<(), PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(
            "INSERT INTO plugin_kv (plugin_id, key, value_json, size_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plugin_id, key) DO UPDATE SET
               value_json = excluded.value_json,
               size_bytes = excluded.size_bytes,
               updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![
            plugin_id,
            key,
            value_json,
            size_bytes as i64,
            now_epoch_ms()
        ])?;
        Ok(())
    }

    /// Deletes one KV key for `plugin_id`, returning whether a row was removed.
    pub fn delete_kv(&self, plugin_id: &str, key: &str) -> Result<bool, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner
            .conn
            .prepare_cached("DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2")?;
        let changed = stmt.execute(params![plugin_id, key])?;
        Ok(changed > 0)
    }

    /// Deletes all KV keys belonging to `plugin_id`, returning the removed count.
    pub fn clear_kv(&self, plugin_id: &str) -> Result<usize, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner
            .conn
            .prepare_cached("DELETE FROM plugin_kv WHERE plugin_id = ?1")?;
        let changed = stmt.execute(params![plugin_id])?;
        Ok(changed)
    }

    /// Appends a structured record to `plugin_records` for `plugin_id`, pruning the oldest rows
    /// if the plugin exceeds [`MAX_PLUGIN_RECORDS_PER_PLUGIN`].
    pub fn append_record(
        &self,
        plugin_id: &str,
        record: NewPluginRecord,
    ) -> Result<i64, PluginDataError> {
        let mut normalized_tags: Vec<String> = Vec::with_capacity(record.tags.len());
        for t in record.tags {
            let trimmed = t.trim();
            if !trimmed.is_empty() && !normalized_tags.iter().any(|e| e == trimmed) {
                normalized_tags.push(trimmed.to_owned());
            }
        }
        let tags_json = serde_json::to_string(&normalized_tags)?;
        let data_val = if record.data.is_null() {
            serde_json::json!({})
        } else {
            record.data
        };
        let data_json = serde_json::to_string(&data_val)?;
        let approx_size = record.kind.len()
            + record.host.len()
            + record.path.len()
            + record.title.len()
            + record.summary.len()
            + tags_json.len()
            + data_json.len();
        if approx_size > MAX_PLUGIN_RECORD_BYTES {
            return Err(PluginDataError::Limit(format!(
                "plugin record exceeded {} KiB limit ({} bytes)",
                MAX_PLUGIN_RECORD_BYTES / 1024,
                approx_size
            )));
        }

        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let current_count = if let Some(&cached) = inner.record_counts.get(plugin_id) {
            cached
        } else {
            let count: i64 = {
                let mut cnt_stmt = inner
                    .conn
                    .prepare_cached("SELECT COUNT(*) FROM plugin_records WHERE plugin_id = ?1")?;
                cnt_stmt.query_row(params![plugin_id], |r| r.get(0))?
            };
            let count_usize = count.max(0) as usize;
            inner.record_counts.insert(plugin_id.to_owned(), count_usize);
            count_usize
        };

        let next_count = current_count.saturating_add(1);
        let row_id = if next_count > MAX_PLUGIN_RECORDS_PER_PLUGIN {
            let excess = (next_count - MAX_PLUGIN_RECORDS_PER_PLUGIN) as i64;
            let tx = inner.conn.transaction()?;
            let id = {
                let mut ins_stmt = tx.prepare_cached(
                    "INSERT INTO plugin_records
                     (plugin_id, created_at, kind, host, path, title, summary, tags, data_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                ins_stmt.execute(params![
                    plugin_id,
                    now_epoch_ms(),
                    record.kind,
                    record.host,
                    record.path,
                    record.title,
                    record.summary,
                    tags_json,
                    data_json,
                ])?;
                tx.last_insert_rowid()
            };
            {
                let mut del_stmt = tx.prepare_cached(
                    "DELETE FROM plugin_records WHERE id IN (
                        SELECT id FROM plugin_records WHERE plugin_id = ?1 ORDER BY id ASC LIMIT ?2
                    )",
                )?;
                del_stmt.execute(params![plugin_id, excess])?;
            }
            tx.commit()?;
            inner
                .record_counts
                .insert(plugin_id.to_owned(), MAX_PLUGIN_RECORDS_PER_PLUGIN);
            id
        } else {
            let id = {
                let mut ins_stmt = inner.conn.prepare_cached(
                    "INSERT INTO plugin_records
                     (plugin_id, created_at, kind, host, path, title, summary, tags, data_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                ins_stmt.execute(params![
                    plugin_id,
                    now_epoch_ms(),
                    record.kind,
                    record.host,
                    record.path,
                    record.title,
                    record.summary,
                    tags_json,
                    data_json,
                ])?;
                inner.conn.last_insert_rowid()
            };
            inner
                .record_counts
                .insert(plugin_id.to_owned(), next_count);
            id
        };
        Ok(row_id)
    }

    /// Queries records owned by `plugin_id` matching `filter`.
    pub fn query_records(
        &self,
        plugin_id: &str,
        filter: &PluginRecordFilter,
    ) -> Result<Vec<PluginRecord>, PluginDataError> {
        let (where_sql, mut bind) = build_record_where(plugin_id, filter);
        let order_sql = match filter.order {
            PluginRecordOrder::Desc => "DESC",
            PluginRecordOrder::Asc => "ASC",
        };
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_PLUGIN_RECORD_LIMIT)
            .clamp(1, MAX_PLUGIN_RECORD_LIMIT) as i64;
        let offset = filter.offset.unwrap_or(0) as i64;
        bind.push(rusqlite::types::Value::Integer(limit));
        bind.push(rusqlite::types::Value::Integer(offset));

        let sql = format!(
            "SELECT id, created_at, kind, host, path, title, summary, tags, data_json
             FROM plugin_records
             WHERE {where_sql}
             ORDER BY id {order_sql}
             LIMIT ? OFFSET ?"
        );
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind), parse_record_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Counts records owned by `plugin_id` matching `filter`.
    pub fn count_records(
        &self,
        plugin_id: &str,
        filter: &PluginRecordFilter,
    ) -> Result<u64, PluginDataError> {
        let (where_sql, bind) = build_record_where(plugin_id, filter);
        let sql = format!("SELECT COUNT(*) FROM plugin_records WHERE {where_sql}");
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(&sql)?;
        let count: i64 = stmt.query_row(params_from_iter(bind), |r| r.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Loads one record by `id` if it belongs to `plugin_id`.
    pub fn get_record(
        &self,
        plugin_id: &str,
        id: i64,
    ) -> Result<Option<PluginRecord>, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(
            "SELECT id, created_at, kind, host, path, title, summary, tags, data_json
             FROM plugin_records WHERE plugin_id = ?1 AND id = ?2",
        )?;
        let row = stmt
            .query_row(params![plugin_id, id], parse_record_row)
            .optional()?;
        Ok(row)
    }

    /// Deletes one record by `id` if it belongs to `plugin_id`.
    pub fn delete_record(&self, plugin_id: &str, id: i64) -> Result<bool, PluginDataError> {
        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = {
            let mut stmt = inner
                .conn
                .prepare_cached("DELETE FROM plugin_records WHERE plugin_id = ?1 AND id = ?2")?;
            stmt.execute(params![plugin_id, id])?
        };
        if changed > 0
            && let Some(cnt) = inner.record_counts.get_mut(plugin_id)
        {
            *cnt = cnt.saturating_sub(changed);
        }
        Ok(changed > 0)
    }

    /// Deletes all records owned by `plugin_id`, returning the number of deleted rows.
    pub fn clear_records(&self, plugin_id: &str) -> Result<u64, PluginDataError> {
        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = {
            let mut stmt = inner
                .conn
                .prepare_cached("DELETE FROM plugin_records WHERE plugin_id = ?1")?;
            stmt.execute(params![plugin_id])?
        };
        inner.record_counts.insert(plugin_id.to_owned(), 0);
        Ok(changed as u64)
    }

    /// Registers a custom `plugin_*` table owned by `plugin_id` in this database.
    ///
    /// `table_name` is automatically prefixed with `plugin_<sanitized_plugin_id>_` (or
    /// `plugin_<sanitized_plugin_id>` when empty) unless it already carries that prefix.
    ///
    /// `definition` may be either:
    /// - A column-definition body (e.g. `"host TEXT PRIMARY KEY, hits INTEGER DEFAULT 0"`), or
    /// - A full `CREATE TABLE [IF NOT EXISTS] <resolved_table> (...)` statement.
    ///
    /// Optional `indexes` are created atomically inside the same transaction.
    /// Calling again from the same `plugin_id` is idempotent; attempting to claim a table owned by
    /// another plugin fails with [`PluginDataError::Denied`].
    pub fn register_plugin_table(
        &self,
        plugin_id: &str,
        table_name: &str,
        definition: &str,
        indexes: &[PluginTableIndexSpec],
    ) -> Result<RegisterTableResult, PluginDataError> {
        let raw_name = table_name.trim();
        let def_trimmed = definition.trim().trim_end_matches(';').trim();
        if def_trimmed.is_empty() {
            return Err(PluginDataError::Denied(
                "table definition cannot be empty".to_owned(),
            ));
        }

        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = inner.conn.transaction()?;

        let mut owners = load_table_owners(&tx)?;
        if !raw_name.is_empty() {
            let raw_lower = raw_name.to_ascii_lowercase();
            if RESERVED_SYSTEM_TABLES.iter().any(|r| *r == raw_lower) {
                return Err(PluginDataError::Denied(format!(
                    "table name '{raw_name}' is reserved by FloatSuite"
                )));
            }
            if let Some(owner) = owners.get(&raw_lower)
                && owner != plugin_id
            {
                return Err(PluginDataError::Denied(format!(
                    "table '{raw_name}' is already registered by plugin '{owner}'"
                )));
            }
        }

        let table_name = resolve_plugin_table_name(plugin_id, Some(raw_name))?;
        let table_lower = table_name.to_ascii_lowercase();

        let create_sql = if starts_with_create_table(def_trimmed) {
            def_trimmed.to_owned()
        } else {
            format!("CREATE TABLE IF NOT EXISTS \"{table_name}\" ({def_trimmed})")
        };

        let mut index_sqls = Vec::with_capacity(indexes.len());
        for idx in indexes {
            if idx.columns.is_empty() {
                return Err(PluginDataError::Denied(
                    "index must specify at least one column".to_owned(),
                ));
            }
            for col in &idx.columns {
                validate_sql_column_name(col)?;
            }
            let idx_name = match idx.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(explicit) => {
                    validate_custom_index_name(explicit)?;
                    explicit.to_owned()
                }
                None => {
                    let mut auto = format!("idx_{table_name}_{}", idx.columns.join("_"));
                    if auto.len() > MAX_SQL_IDENT_LEN {
                        auto.truncate(MAX_SQL_IDENT_LEN);
                    }
                    validate_custom_index_name(&auto)?;
                    auto
                }
            };
            let cols_sql = idx
                .columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let unique_kw = if idx.unique { "UNIQUE " } else { "" };
            index_sqls.push(format!(
                "CREATE {unique_kw}INDEX IF NOT EXISTS \"{idx_name}\" ON \"{table_name}\" ({cols_sql})"
            ));
        }

        let already_owned = match owners.get(&table_lower) {
            Some(owner) if owner == plugin_id => true,
            Some(owner) => {
                return Err(PluginDataError::Denied(format!(
                    "table '{table_name}' is already registered by plugin '{owner}'"
                )));
            }
            None => false,
        };
        if !already_owned {
            let owned_count = owners.values().filter(|p| p.as_str() == plugin_id).count();
            if owned_count >= MAX_CUSTOM_TABLES_PER_PLUGIN {
                return Err(PluginDataError::Limit(format!(
                    "plugin '{plugin_id}' reached limit of {MAX_CUSTOM_TABLES_PER_PLUGIN} custom tables"
                )));
            }
        }

        let tables_before = load_user_table_names(&tx)?;

        {
            let guard = SqlHookGuard::install_read_write(
                &tx,
                plugin_id.to_owned(),
                owners.clone(),
                Some(table_lower.clone()),
                DdlCatalogMode::CreateTable,
                PLUGIN_SQL_TIMEOUT,
            );
            let res = tx.prepare(&create_sql).and_then(|mut s| s.execute([]));
            let deny = guard.take_deny_reason();
            drop(guard);
            map_guarded_sqlite_err(res, deny)?;
        }

        // Verify the statement actually created/kept `table_name` and did not create stray tables.
        let tables_after = load_user_table_names(&tx)?;
        for t in &tables_after {
            let tl = t.to_ascii_lowercase();
            if !tables_before.contains(&tl) && tl != table_lower {
                return Err(PluginDataError::Denied(format!(
                    "registerPluginTable('{table_name}') may only create table '{table_name}', got '{t}'"
                )));
            }
        }
        if !tables_after.contains(&table_lower) {
            return Err(PluginDataError::Denied(format!(
                "DDL did not create expected table '{table_name}'"
            )));
        }

        if !already_owned {
            tx.execute(
                "INSERT INTO plugin_tables (table_name, plugin_id, created_at) VALUES (?1, ?2, ?3)",
                params![table_name, plugin_id, now_epoch_ms()],
            )?;
            owners.insert(table_lower.clone(), plugin_id.to_owned());
        }

        for idx_sql in &index_sqls {
            let guard = SqlHookGuard::install_read_write(
                &tx,
                plugin_id.to_owned(),
                owners.clone(),
                None,
                DdlCatalogMode::NonSelectDdl,
                PLUGIN_SQL_TIMEOUT,
            );
            let res = tx.prepare(idx_sql).and_then(|mut s| s.execute([]));
            let deny = guard.take_deny_reason();
            drop(guard);
            map_guarded_sqlite_err(res, deny)?;
        }

        tx.commit()?;
        Ok(RegisterTableResult {
            table: table_name,
            plugin_id: plugin_id.to_owned(),
            created: !already_owned,
        })
    }

    /// Drops a custom `plugin_*` table owned by `plugin_id` and removes its registry entry.
    ///
    /// Accepts either the short name passed to [`Self::register_plugin_table`] (e.g. `"hosts"` or
    /// `""`) or the full prefixed table name (e.g. `"plugin_shiro_detect_hosts"`).
    pub fn drop_plugin_table(
        &self,
        plugin_id: &str,
        table_name: &str,
    ) -> Result<bool, PluginDataError> {
        let raw_name = table_name.trim();

        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = inner.conn.transaction()?;
        let owners = load_table_owners(&tx)?;

        let resolved = if !raw_name.is_empty() && owners.contains_key(&raw_name.to_ascii_lowercase())
        {
            raw_name.to_owned()
        } else {
            resolve_plugin_table_name(plugin_id, Some(raw_name))?
        };
        validate_custom_table_name(&resolved)?;

        let table_lower = resolved.to_ascii_lowercase();
        match owners.get(&table_lower) {
            Some(owner) if owner == plugin_id => {}
            Some(owner) => {
                return Err(PluginDataError::Denied(format!(
                    "cannot drop table '{resolved}': owned by plugin '{owner}'"
                )));
            }
            None => return Ok(false),
        }

        let drop_sql = format!("DROP TABLE IF EXISTS \"{resolved}\"");
        {
            let guard = SqlHookGuard::install_read_write(
                &tx,
                plugin_id.to_owned(),
                owners,
                None,
                DdlCatalogMode::NonSelectDdl,
                PLUGIN_SQL_TIMEOUT,
            );
            let res = tx.prepare(&drop_sql).and_then(|mut s| s.execute([]));
            let deny = guard.take_deny_reason();
            drop(guard);
            map_guarded_sqlite_err(res, deny)?;
        }

        let deleted = tx.execute(
            "DELETE FROM plugin_tables WHERE table_name = ?1 COLLATE NOCASE AND plugin_id = ?2",
            params![resolved, plugin_id],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    /// Lists all registered custom `plugin_*` tables, marking which ones belong to `plugin_id`.
    pub fn list_plugin_tables(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<PluginTableInfo>, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(
            "SELECT table_name, plugin_id, created_at
             FROM plugin_tables
             ORDER BY table_name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let name: String = row.get(0)?;
            let owner: String = row.get(1)?;
            let created_at: i64 = row.get(2)?;
            Ok(PluginTableInfo {
                own: owner == plugin_id,
                name,
                plugin_id: owner,
                created_at,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Executes a single guarded write or DDL statement on custom `plugin_*` tables owned by
    /// `plugin_id`. Never returns result rows.
    pub fn exec_plugin_sql(
        &self,
        plugin_id: &str,
        sql: &str,
        params: &PluginSqlParams,
    ) -> Result<PluginSqlExecResult, PluginDataError> {
        let sql = sql.trim();
        if sql.is_empty() {
            return Err(PluginDataError::Denied("SQL statement cannot be empty".to_owned()));
        }
        validate_sql_params(params)?;

        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = inner.conn.transaction()?;
        let owners = load_table_owners(&tx)?;
        let tables_before = load_user_table_names_with_case(&tx)?;

        let ddl_mode = classify_ddl_catalog_mode(sql);
        let changes = {
            let guard = SqlHookGuard::install_read_write(
                &tx,
                plugin_id.to_owned(),
                owners.clone(),
                None,
                ddl_mode,
                PLUGIN_SQL_TIMEOUT,
            );
            let res = tx
                .prepare(sql)
                .and_then(|mut stmt| execute_with_params(&mut stmt, params));
            let deny = guard.take_deny_reason();
            drop(guard);
            map_guarded_sqlite_err(res, deny)?
        };
        let last_insert_rowid = tx.last_insert_rowid();

        // Sync `plugin_tables` for any `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE RENAME`
        // executed via `exec`, enforcing that every new/renamed table stays strictly inside the
        // caller's `plugin_<sanitized_id>[_*]` namespace.
        let tables_after = load_user_table_names_with_case(&tx)?;
        let mut newly_created: Vec<String> = Vec::new();
        for (lower, actual) in &tables_after {
            if !tables_before.contains_key(lower) {
                validate_plugin_owned_table_name(plugin_id, actual)?;
                if let Some(existing_owner) = owners.get(lower)
                    && existing_owner != plugin_id
                {
                    return Err(PluginDataError::Denied(format!(
                        "table '{actual}' is owned by plugin '{existing_owner}'"
                    )));
                }
                newly_created.push(actual.clone());
            }
        }
        let mut newly_dropped: Vec<String> = Vec::new();
        for lower in tables_before.keys() {
            if !tables_after.contains_key(lower) {
                newly_dropped.push(lower.clone());
            }
        }

        let current_owned = owners.values().filter(|p| p.as_str() == plugin_id).count();
        let projected_owned = current_owned
            .saturating_sub(newly_dropped.len())
            .saturating_add(newly_created.len());
        if projected_owned > MAX_CUSTOM_TABLES_PER_PLUGIN {
            return Err(PluginDataError::Limit(format!(
                "plugin '{plugin_id}' reached limit of {MAX_CUSTOM_TABLES_PER_PLUGIN} custom tables"
            )));
        }

        for lower in newly_dropped {
            tx.execute(
                "DELETE FROM plugin_tables WHERE table_name = ?1 COLLATE NOCASE AND plugin_id = ?2",
                params![lower, plugin_id],
            )?;
        }
        for actual in newly_created {
            tx.execute(
                "INSERT OR IGNORE INTO plugin_tables (table_name, plugin_id, created_at)
                 VALUES (?1, ?2, ?3)",
                params![actual, plugin_id, now_epoch_ms()],
            )?;
        }

        tx.commit()?;
        Ok(PluginSqlExecResult {
            changes: changes as u64,
            last_insert_rowid,
        })
    }

    /// Lists persisted AI chat sessions ordered by most recently updated first.
    pub fn list_ai_sessions(&self, limit: usize) -> Result<Vec<AiSessionSummary>, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = inner.conn.prepare_cached(
            "SELECT s.id, s.title, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM ai_messages m WHERE m.session_id = s.id) AS msg_cnt
             FROM ai_sessions s
             ORDER BY s.updated_at DESC, s.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![cap], |r| {
            let cnt: i64 = r.get(4)?;
            Ok(AiSessionSummary {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                updated_at: r.get(3)?,
                message_count: cnt.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Creates a new AI chat session row and returns its summary.
    pub fn create_ai_session(&self, title: &str) -> Result<AiSessionSummary, PluginDataError> {
        let now = now_epoch_ms();
        let trimmed = title.trim();
        let title = if trimmed.is_empty() { "新会话" } else { trimmed };
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner
            .conn
            .prepare_cached("INSERT INTO ai_sessions (title, created_at, updated_at) VALUES (?1, ?2, ?3)")?;
        stmt.execute(params![title, now, now])?;
        let id = inner.conn.last_insert_rowid();
        Ok(AiSessionSummary {
            id,
            title: title.to_owned(),
            created_at: now,
            updated_at: now,
            message_count: 0,
        })
    }

    /// Atomically replaces all messages belonging to `session_id` and bumps its `updated_at`
    /// timestamp (optionally updating its title).
    pub fn save_ai_session_messages(
        &self,
        session_id: i64,
        title: Option<&str>,
        messages: &[PersistedAiMessage],
    ) -> Result<(), PluginDataError> {
        let now = now_epoch_ms();
        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = inner.conn.transaction()?;
        let max_existing: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(updated_at), 0) FROM ai_sessions",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let bumped = now.max(max_existing.saturating_add(1));
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            tx.execute(
                "UPDATE ai_sessions SET title = ?1, updated_at = ?2 WHERE id = ?3",
                params![t, bumped, session_id],
            )?;
        } else {
            tx.execute(
                "UPDATE ai_sessions SET updated_at = ?1 WHERE id = ?2",
                params![bumped, session_id],
            )?;
        }
        tx.execute(
            "DELETE FROM ai_messages WHERE session_id = ?1",
            params![session_id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO ai_messages
                 (session_id, seq, role, content, reasoning, thinking_secs, context_label,
                  wire_content, images_json, tools_json, interrupted)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for (seq, m) in messages.iter().enumerate() {
                let images_json = serde_json::to_string(&m.images)?;
                let tools_json = serde_json::to_string(&m.tool_calls)?;
                stmt.execute(params![
                    session_id,
                    seq as i64,
                    m.role,
                    m.content,
                    m.reasoning,
                    m.thinking_secs.map(f64::from),
                    m.context_label,
                    m.wire_content,
                    images_json,
                    tools_json,
                    if m.interrupted { 1i64 } else { 0i64 },
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads all persisted messages for `session_id` in chronological order.
    pub fn load_ai_session_messages(
        &self,
        session_id: i64,
    ) -> Result<Vec<PersistedAiMessage>, PluginDataError> {
        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = inner.conn.prepare_cached(
            "SELECT role, content, reasoning, thinking_secs, context_label,
                    wire_content, images_json, tools_json, interrupted
             FROM ai_messages
             WHERE session_id = ?1
             ORDER BY seq ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            let thinking_secs: Option<f64> = r.get(3)?;
            let images_raw: String = r.get(6)?;
            let tools_raw: String = r.get(7)?;
            let interrupted: i64 = r.get(8)?;
            Ok(PersistedAiMessage {
                role: r.get(0)?,
                content: r.get(1)?,
                reasoning: r.get(2)?,
                thinking_secs: thinking_secs.map(|v| v as f32),
                context_label: r.get(4)?,
                wire_content: r.get(5)?,
                images: serde_json::from_str(&images_raw).unwrap_or_default(),
                tool_calls: serde_json::from_str(&tools_raw).unwrap_or_default(),
                interrupted: interrupted != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Deletes an AI chat session and all of its messages.
    pub fn delete_ai_session(&self, session_id: i64) -> Result<bool, PluginDataError> {
        let mut inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = inner.conn.transaction()?;
        tx.execute(
            "DELETE FROM ai_messages WHERE session_id = ?1",
            params![session_id],
        )?;
        let changed = tx.execute(
            "DELETE FROM ai_sessions WHERE id = ?1",
            params![session_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Executes a single read-only `SELECT` query against custom `plugin_*` tables (read-shared
    /// across plugins, system tables `plugin_kv` / `plugin_records` / `plugin_tables` / `sqlite_*`
    /// strictly denied).
    pub fn query_plugin_sql(
        &self,
        sql: &str,
        params: &PluginSqlParams,
    ) -> Result<Vec<PluginSqlRow>, PluginDataError> {
        let sql = sql.trim();
        if sql.is_empty() {
            return Err(PluginDataError::Denied("SQL query cannot be empty".to_owned()));
        }
        validate_sql_params(params)?;

        let inner = self.inner.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let conn = &inner.conn;
        let guard = SqlHookGuard::install_read_only(conn, PLUGIN_SQL_TIMEOUT);
        let res = (|| -> Result<Vec<PluginSqlRow>, PluginDataError> {
            let mut stmt = conn.prepare(sql)?;
            if !stmt.readonly() {
                return Err(PluginDataError::Denied(
                    "fs.db.query only permits read-only SELECT statements".to_owned(),
                ));
            }
            let col_names: Vec<String> = stmt
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let mut rows = query_with_params(&mut stmt, params)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                if out.len() >= MAX_PLUGIN_SQL_QUERY_ROWS {
                    return Err(PluginDataError::Limit(format!(
                        "query exceeded maximum of {MAX_PLUGIN_SQL_QUERY_ROWS} rows; add a LIMIT clause"
                    )));
                }
                let mut record = Vec::with_capacity(col_names.len());
                for (i, col) in col_names.iter().enumerate() {
                    let raw = row.get_ref(i)?;
                    let val = match raw {
                        rusqlite::types::ValueRef::Null => PluginSqlValue::Null,
                        rusqlite::types::ValueRef::Integer(n) => PluginSqlValue::Integer(n),
                        rusqlite::types::ValueRef::Real(f) => PluginSqlValue::Real(f),
                        rusqlite::types::ValueRef::Text(bytes) => {
                            if bytes.len() > MAX_PLUGIN_SQL_VALUE_BYTES {
                                return Err(PluginDataError::Limit(format!(
                                    "column '{col}' exceeded {} KiB limit",
                                    MAX_PLUGIN_SQL_VALUE_BYTES / 1024
                                )));
                            }
                            PluginSqlValue::Text(String::from_utf8_lossy(bytes).into_owned())
                        }
                        rusqlite::types::ValueRef::Blob(bytes) => {
                            if bytes.len() > MAX_PLUGIN_SQL_VALUE_BYTES {
                                return Err(PluginDataError::Limit(format!(
                                    "column '{col}' exceeded {} KiB limit",
                                    MAX_PLUGIN_SQL_VALUE_BYTES / 1024
                                )));
                            }
                            PluginSqlValue::Blob(bytes.to_vec())
                        }
                    };
                    record.push((col.clone(), val));
                }
                out.push(record);
            }
            Ok(out)
        })();
        let deny = guard.take_deny_reason();
        drop(guard);
        match res {
            Ok(rows) => Ok(rows),
            Err(PluginDataError::Sqlite(err)) => {
                if let Some(msg) = deny {
                    Err(PluginDataError::Denied(msg))
                } else if is_sqlite_interrupt(&err) {
                    Err(PluginDataError::Limit(format!(
                        "SQL query timed out after {} ms",
                        PLUGIN_SQL_TIMEOUT.as_millis()
                    )))
                } else {
                    Err(PluginDataError::Sqlite(err))
                }
            }
            Err(other) => Err(other),
        }
    }
}

/// Sanitizes an arbitrary identifier fragment (such as a kebab-case `manifest.id` like
/// `"shiro-detect"`) into lowercase SQL-safe `a-z0-9_` characters (`"shiro_detect"`).
fn sanitize_plugin_id_prefix(plugin_id: &str) -> String {
    let mut out = String::with_capacity(plugin_id.len());
    let mut prev_underscore = false;
    for ch in plugin_id.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_').to_owned();
    if trimmed.is_empty() {
        "unnamed".to_owned()
    } else {
        trimmed
    }
}

/// Resolves a short table name (or empty string) for `plugin_id` into the canonical
/// `plugin_<sanitized_plugin_id>[_<short_name>]` SQLite table name.
///
/// Examples for `plugin_id = "shiro-detect"`:
/// - `None` / `Some("")` -> `"plugin_shiro_detect"`
/// - `Some("hosts")` -> `"plugin_shiro_detect_hosts"`
/// - `Some("scan-logs")` -> `"plugin_shiro_detect_scan_logs"`
/// - `Some("plugin_shiro_detect_hosts")` -> `"plugin_shiro_detect_hosts"` (no double prefix)
pub fn resolve_plugin_table_name(
    plugin_id: &str,
    name: Option<&str>,
) -> Result<String, PluginDataError> {
    let prefix = format!("plugin_{}", sanitize_plugin_id_prefix(plugin_id));
    let raw = name.unwrap_or("").trim();
    let resolved = if raw.is_empty() {
        prefix
    } else {
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(PluginDataError::Denied(format!(
                "plugin table name may only contain ASCII letters, digits, '_', or '-' (got '{raw}')"
            )));
        }
        let norm: String = raw
            .chars()
            .map(|c| {
                if c == '-' {
                    '_'
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        let prefix_with_sep = format!("{prefix}_");
        if norm == prefix || norm.starts_with(&prefix_with_sep) {
            norm
        } else {
            let suffix = norm
                .strip_prefix("plugin_")
                .unwrap_or(&norm)
                .trim_matches('_');
            if suffix.is_empty() {
                prefix
            } else {
                format!("{prefix}_{suffix}")
            }
        }
    };
    validate_custom_table_name(&resolved)?;
    Ok(resolved)
}

/// Validates that `name` is a safe custom plugin table name starting with `plugin_` and not
/// colliding with reserved system tables (`plugin_kv`, `plugin_records`, `plugin_tables`).
pub fn validate_custom_table_name(name: &str) -> Result<(), PluginDataError> {
    if name.is_empty() || name.len() > MAX_SQL_IDENT_LEN {
        return Err(PluginDataError::Denied(format!(
            "table name must be 1..={MAX_SQL_IDENT_LEN} characters (got '{name}')"
        )));
    }
    if !name.starts_with("plugin_") || name.len() <= "plugin_".len() {
        return Err(PluginDataError::Denied(format!(
            "plugin table name must start with 'plugin_' followed by identifier characters (got '{name}')"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(PluginDataError::Denied(format!(
            "plugin table name may only contain ASCII letters, digits, and '_' (got '{name}')"
        )));
    }
    let lower = name.to_ascii_lowercase();
    if RESERVED_SYSTEM_TABLES.iter().any(|r| *r == lower) {
        return Err(PluginDataError::Denied(format!(
            "table name '{name}' is reserved by FloatSuite"
        )));
    }
    Ok(())
}

fn validate_custom_index_name(name: &str) -> Result<(), PluginDataError> {
    if name.is_empty() || name.len() > MAX_SQL_IDENT_LEN {
        return Err(PluginDataError::Denied(format!(
            "index name must be 1..={MAX_SQL_IDENT_LEN} characters (got '{name}')"
        )));
    }
    let lower = name.to_ascii_lowercase();
    if !(lower.starts_with("idx_plugin_") || lower.starts_with("plugin_")) {
        return Err(PluginDataError::Denied(format!(
            "plugin index name must start with 'idx_plugin_' or 'plugin_' (got '{name}')"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(PluginDataError::Denied(format!(
            "plugin index name may only contain ASCII letters, digits, and '_' (got '{name}')"
        )));
    }
    Ok(())
}

/// Validates a SQL column identifier used in structured `registerPluginTable` schemas.
pub fn validate_sql_column_name(name: &str) -> Result<(), PluginDataError> {
    if name.is_empty() || name.len() > MAX_SQL_IDENT_LEN {
        return Err(PluginDataError::Denied(format!(
            "column name must be 1..={MAX_SQL_IDENT_LEN} characters (got '{name}')"
        )));
    }
    let first = name.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(PluginDataError::Denied(format!(
            "column name must start with an ASCII letter or '_' (got '{name}')"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(PluginDataError::Denied(format!(
            "column name may only contain ASCII letters, digits, and '_' (got '{name}')"
        )));
    }
    Ok(())
}

fn validate_plugin_owned_table_name(plugin_id: &str, name: &str) -> Result<(), PluginDataError> {
    validate_custom_table_name(name)?;
    let prefix = format!("plugin_{}", sanitize_plugin_id_prefix(plugin_id));
    let prefix_with_sep = format!("{prefix}_");
    let lower = name.to_ascii_lowercase();
    if lower == prefix || lower.starts_with(&prefix_with_sep) {
        Ok(())
    } else {
        Err(PluginDataError::Denied(format!(
            "table name '{name}' must belong to plugin '{plugin_id}' namespace ('{prefix}' or '{prefix}_*')"
        )))
    }
}

fn is_custom_plugin_table_ci(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("plugin_")
        && lower.len() > "plugin_".len()
        && !RESERVED_SYSTEM_TABLES.iter().any(|r| *r == lower)
}

fn is_sqlite_schema_catalog(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema"
    )
}

fn is_sqlite_catalog(name: &str) -> bool {
    is_sqlite_schema_catalog(name) || name.eq_ignore_ascii_case("sqlite_sequence")
}

fn is_safe_sql_function(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "load_extension" | "fts3_tokenizer"
    )
}

fn skip_sql_leading_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = match rest.find('\n') {
                Some(idx) => &rest[idx + 1..],
                None => "",
            };
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = match rest.find("*/") {
                Some(idx) => &rest[idx + 2..],
                None => "",
            };
        } else {
            return s;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DdlCatalogMode {
    /// DML/query statements (`INSERT`, `UPDATE`, `DELETE`, `WITH`, ...): no access to SQLite catalogs.
    None,
    /// `CREATE TABLE`: SQLite may read/write `sqlite_master` internally, unless `AuthAction::Select`
    /// is encountered (which blocks `CREATE TABLE ... AS SELECT ... FROM sqlite_master`).
    CreateTable,
    /// Non-SELECT DDL (`DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX`, `REINDEX`):
    /// SQLite may read/write `sqlite_master`, `DROP TABLE` may delete from `sqlite_sequence`, and
    /// `ALTER TABLE` may update `sqlite_sequence.name` (never `seq`).
    NonSelectDdl,
}

fn classify_ddl_catalog_mode(sql: &str) -> DdlCatalogMode {
    let clean = skip_sql_leading_ws_and_comments(sql);
    let mut parts = clean
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty());
    let first = parts.next().unwrap_or("");
    let second = parts.next().unwrap_or("");
    if first.eq_ignore_ascii_case("create") {
        if second.eq_ignore_ascii_case("index") || second.eq_ignore_ascii_case("unique") {
            DdlCatalogMode::NonSelectDdl
        } else {
            DdlCatalogMode::CreateTable
        }
    } else if first.eq_ignore_ascii_case("drop")
        || first.eq_ignore_ascii_case("alter")
        || first.eq_ignore_ascii_case("reindex")
    {
        DdlCatalogMode::NonSelectDdl
    } else {
        DdlCatalogMode::None
    }
}

fn starts_with_create_table(sql: &str) -> bool {
    let mut parts = sql.split_whitespace();
    matches!(
        (parts.next(), parts.next()),
        (Some(a), Some(b))
            if a.eq_ignore_ascii_case("create") && b.eq_ignore_ascii_case("table")
    )
}

fn validate_sql_params(params: &PluginSqlParams) -> Result<(), PluginDataError> {
    match params {
        PluginSqlParams::None => Ok(()),
        PluginSqlParams::Positional(list) => {
            for v in list {
                v.validate_size()?;
            }
            Ok(())
        }
        PluginSqlParams::Named(pairs) => {
            for (_, v) in pairs {
                v.validate_size()?;
            }
            Ok(())
        }
    }
}

fn execute_with_params(
    stmt: &mut rusqlite::Statement<'_>,
    params: &PluginSqlParams,
) -> rusqlite::Result<usize> {
    match params {
        PluginSqlParams::None => stmt.execute([]),
        PluginSqlParams::Positional(list) => {
            let vals: Vec<rusqlite::types::Value> = list.iter().map(PluginSqlValue::to_rusqlite).collect();
            stmt.execute(params_from_iter(vals))
        }
        PluginSqlParams::Named(pairs) => {
            let owned: Vec<(String, rusqlite::types::Value)> = pairs
                .iter()
                .map(|(k, v)| {
                    let key = if k.starts_with(':') || k.starts_with('@') || k.starts_with('$') {
                        k.clone()
                    } else {
                        format!(":{k}")
                    };
                    (key, v.to_rusqlite())
                })
                .collect();
            let refs: Vec<(&str, &dyn rusqlite::ToSql)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v as &dyn rusqlite::ToSql))
                .collect();
            stmt.execute(refs.as_slice())
        }
    }
}

fn query_with_params<'stmt>(
    stmt: &'stmt mut rusqlite::Statement<'_>,
    params: &PluginSqlParams,
) -> rusqlite::Result<rusqlite::Rows<'stmt>> {
    match params {
        PluginSqlParams::None => stmt.query([]),
        PluginSqlParams::Positional(list) => {
            let vals: Vec<rusqlite::types::Value> = list.iter().map(PluginSqlValue::to_rusqlite).collect();
            stmt.query(params_from_iter(vals))
        }
        PluginSqlParams::Named(pairs) => {
            let owned: Vec<(String, rusqlite::types::Value)> = pairs
                .iter()
                .map(|(k, v)| {
                    let key = if k.starts_with(':') || k.starts_with('@') || k.starts_with('$') {
                        k.clone()
                    } else {
                        format!(":{k}")
                    };
                    (key, v.to_rusqlite())
                })
                .collect();
            let refs: Vec<(&str, &dyn rusqlite::ToSql)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v as &dyn rusqlite::ToSql))
                .collect();
            stmt.query(refs.as_slice())
        }
    }
}

fn load_table_owners(conn: &Connection) -> Result<HashMap<String, String>, PluginDataError> {
    let mut stmt = conn.prepare("SELECT table_name, plugin_id FROM plugin_tables")?;
    let mut rows = stmt.query([])?;
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let pid: String = row.get(1)?;
        out.insert(name.to_ascii_lowercase(), pid);
    }
    Ok(out)
}

fn load_user_table_names(conn: &Connection) -> Result<HashSet<String>, PluginDataError> {
    Ok(load_user_table_names_with_case(conn)?.into_keys().collect())
}

fn load_user_table_names_with_case(
    conn: &Connection,
) -> Result<HashMap<String, String>, PluginDataError> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        out.insert(name.to_ascii_lowercase(), name);
    }
    Ok(out)
}

fn is_sqlite_interrupt(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

fn map_guarded_sqlite_err<T>(
    res: rusqlite::Result<T>,
    deny: Option<String>,
) -> Result<T, PluginDataError> {
    match res {
        Ok(v) => Ok(v),
        Err(err) => {
            if let Some(msg) = deny {
                Err(PluginDataError::Denied(msg))
            } else if is_sqlite_interrupt(&err) {
                Err(PluginDataError::Limit(format!(
                    "SQL statement timed out after {} ms",
                    PLUGIN_SQL_TIMEOUT.as_millis()
                )))
            } else {
                Err(PluginDataError::Sqlite(err))
            }
        }
    }
}

/// RAII guard installing SQLite's `authorizer` and `progress_handler` hooks on `conn` and
/// unconditionally clearing both on drop.
struct SqlHookGuard<'a> {
    conn: &'a Connection,
    deny_reason: Arc<Mutex<Option<String>>>,
}

impl<'a> SqlHookGuard<'a> {
    fn install_read_only(conn: &'a Connection, timeout: Duration) -> Self {
        let deny_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let deny_ref = Arc::clone(&deny_reason);

        conn.authorizer(Some(move |ctx: AuthContext<'_>| -> Authorization {
            if let Some(db) = ctx.database_name
                && !db.eq_ignore_ascii_case("main")
            {
                record_deny(&deny_ref, format!("access to database '{db}' is denied"));
                return Authorization::Deny;
            }
            match ctx.action {
                AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
                AuthAction::Read { table_name, .. } => {
                    let is_cte_or_tvf = ctx.database_name.is_none()
                        && !is_sqlite_catalog(table_name)
                        && !RESERVED_SYSTEM_TABLES
                            .iter()
                            .any(|r| r.eq_ignore_ascii_case(table_name));
                    if table_name.is_empty()
                        || is_custom_plugin_table_ci(table_name)
                        || is_cte_or_tvf
                    {
                        Authorization::Allow
                    } else {
                        record_deny(
                            &deny_ref,
                            format!(
                                "reading table '{table_name}' is denied (only custom 'plugin_*' tables may be queried)"
                            ),
                        );
                        Authorization::Deny
                    }
                }
                AuthAction::Function { function_name } => {
                    if is_safe_sql_function(function_name) {
                        Authorization::Allow
                    } else {
                        record_deny(
                            &deny_ref,
                            format!("SQL function '{function_name}' is denied"),
                        );
                        Authorization::Deny
                    }
                }
                other => {
                    record_deny(
                        &deny_ref,
                        format!("fs.db.query only permits read-only SELECT statements (denied {other:?})"),
                    );
                    Authorization::Deny
                }
            }
        }));

        let deadline = Instant::now() + timeout;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline));

        Self { conn, deny_reason }
    }

    fn install_read_write(
        conn: &'a Connection,
        plugin_id: String,
        owners: HashMap<String, String>,
        expected_create_table: Option<String>,
        ddl_mode: DdlCatalogMode,
        timeout: Duration,
    ) -> Self {
        let deny_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let deny_ref = Arc::clone(&deny_reason);
        let saw_select = AtomicBool::new(false);
        let saw_drop_table = AtomicBool::new(false);
        let saw_alter_table = AtomicBool::new(false);
        let saw_user_dml = AtomicBool::new(false);

        conn.authorizer(Some(move |ctx: AuthContext<'_>| -> Authorization {
            if let Some(db) = ctx.database_name
                && !db.eq_ignore_ascii_case("main")
            {
                let internal_temp_catalog = db.eq_ignore_ascii_case("temp")
                    && ddl_mode == DdlCatalogMode::NonSelectDdl
                    && (saw_alter_table.load(Ordering::Relaxed)
                        || saw_drop_table.load(Ordering::Relaxed))
                    && matches!(
                        ctx.action,
                        AuthAction::Read { table_name, .. }
                            | AuthAction::Update { table_name, .. }
                            | AuthAction::Delete { table_name }
                            if is_sqlite_schema_catalog(table_name)
                    );
                if !internal_temp_catalog {
                    record_deny(&deny_ref, format!("access to database '{db}' is denied"));
                    return Authorization::Deny;
                }
            }
            match ctx.action {
                AuthAction::Select => {
                    saw_select.store(true, Ordering::Relaxed);
                    Authorization::Allow
                }
                AuthAction::Recursive => Authorization::Allow,
                AuthAction::Read { table_name, .. } => {
                    if is_sqlite_catalog(table_name) {
                        let allowed_schema_read = is_sqlite_schema_catalog(table_name)
                            && !saw_user_dml.load(Ordering::Relaxed)
                            && match ddl_mode {
                                DdlCatalogMode::None => false,
                                DdlCatalogMode::CreateTable => !saw_select.load(Ordering::Relaxed),
                                DdlCatalogMode::NonSelectDdl => true,
                            };
                        let allowed_seq_read = table_name.eq_ignore_ascii_case("sqlite_sequence")
                            && ddl_mode == DdlCatalogMode::NonSelectDdl
                            && (saw_drop_table.load(Ordering::Relaxed)
                                || saw_alter_table.load(Ordering::Relaxed))
                            && !saw_user_dml.load(Ordering::Relaxed);
                        if allowed_schema_read || allowed_seq_read {
                            return Authorization::Allow;
                        }
                        record_deny(
                            &deny_ref,
                            format!("reading system catalog '{table_name}' is denied"),
                        );
                        return Authorization::Deny;
                    }
                    let is_cte_or_tvf = ctx.database_name.is_none()
                        && !RESERVED_SYSTEM_TABLES
                            .iter()
                            .any(|r| r.eq_ignore_ascii_case(table_name));
                    if table_name.is_empty()
                        || is_custom_plugin_table_ci(table_name)
                        || is_cte_or_tvf
                    {
                        Authorization::Allow
                    } else {
                        record_deny(
                            &deny_ref,
                            format!("reading table '{table_name}' is denied"),
                        );
                        Authorization::Deny
                    }
                }
                AuthAction::Function { function_name } => {
                    if is_safe_sql_function(function_name) {
                        Authorization::Allow
                    } else {
                        record_deny(
                            &deny_ref,
                            format!("SQL function '{function_name}' is denied"),
                        );
                        Authorization::Deny
                    }
                }
                AuthAction::CreateTable { table_name } => {
                    if let Err(err) = validate_plugin_owned_table_name(&plugin_id, table_name) {
                        record_deny(&deny_ref, err.to_string());
                        return Authorization::Deny;
                    }
                    let lower = table_name.to_ascii_lowercase();
                    if let Some(expected) = expected_create_table.as_deref()
                        && lower != expected
                    {
                        record_deny(
                            &deny_ref,
                            format!(
                                "DDL table name '{table_name}' does not match registered name '{expected}'"
                            ),
                        );
                        return Authorization::Deny;
                    }
                    if let Some(owner) = owners.get(&lower)
                        && owner != &plugin_id
                    {
                        record_deny(
                            &deny_ref,
                            format!("table '{table_name}' is already owned by plugin '{owner}'"),
                        );
                        return Authorization::Deny;
                    }
                    Authorization::Allow
                }
                AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. }
                | AuthAction::Delete { table_name } => {
                    if is_sqlite_schema_catalog(table_name) {
                        return Authorization::Allow;
                    }
                    if table_name.eq_ignore_ascii_case("sqlite_sequence") {
                        let allowed_drop_cleanup = matches!(ctx.action, AuthAction::Delete { .. })
                            && ddl_mode == DdlCatalogMode::NonSelectDdl
                            && saw_drop_table.load(Ordering::Relaxed)
                            && !saw_user_dml.load(Ordering::Relaxed);
                        let allowed_alter_rename = matches!(
                            ctx.action,
                            AuthAction::Update { column_name, .. }
                                if column_name.eq_ignore_ascii_case("name")
                        ) && ddl_mode == DdlCatalogMode::NonSelectDdl
                            && saw_alter_table.load(Ordering::Relaxed)
                            && !saw_user_dml.load(Ordering::Relaxed);
                        if allowed_drop_cleanup || allowed_alter_rename {
                            return Authorization::Allow;
                        }
                        record_deny(
                            &deny_ref,
                            "modifying system table 'sqlite_sequence' is denied".to_owned(),
                        );
                        return Authorization::Deny;
                    }
                    if !is_custom_plugin_table_ci(table_name) {
                        record_deny(
                            &deny_ref,
                            format!(
                                "modifying table '{table_name}' is denied (only custom 'plugin_*' tables may be modified)"
                            ),
                        );
                        return Authorization::Deny;
                    }
                    let lower = table_name.to_ascii_lowercase();
                    match owners.get(&lower) {
                        Some(owner) if owner == &plugin_id => {
                            if ddl_mode != DdlCatalogMode::NonSelectDdl {
                                saw_user_dml.store(true, Ordering::Relaxed);
                            }
                            Authorization::Allow
                        }
                        Some(owner) => {
                            record_deny(
                                &deny_ref,
                                format!("table '{table_name}' is owned by plugin '{owner}'"),
                            );
                            Authorization::Deny
                        }
                        None => {
                            record_deny(
                                &deny_ref,
                                format!(
                                    "table '{table_name}' must be registered via fs.db.registerPluginTable first"
                                ),
                            );
                            Authorization::Deny
                        }
                    }
                }
                AuthAction::DropTable { table_name } => {
                    if !is_custom_plugin_table_ci(table_name) {
                        record_deny(
                            &deny_ref,
                            format!("dropping table '{table_name}' is denied"),
                        );
                        return Authorization::Deny;
                    }
                    let lower = table_name.to_ascii_lowercase();
                    match owners.get(&lower) {
                        Some(owner) if owner == &plugin_id => {
                            saw_drop_table.store(true, Ordering::Relaxed);
                            Authorization::Allow
                        }
                        Some(owner) => {
                            record_deny(
                                &deny_ref,
                                format!("cannot drop table '{table_name}': owned by plugin '{owner}'"),
                            );
                            Authorization::Deny
                        }
                        None => {
                            record_deny(
                                &deny_ref,
                                format!("cannot drop unregistered table '{table_name}'"),
                            );
                            Authorization::Deny
                        }
                    }
                }
                AuthAction::AlterTable {
                    database_name,
                    table_name,
                } => {
                    if !database_name.eq_ignore_ascii_case("main")
                        || !is_custom_plugin_table_ci(table_name)
                    {
                        record_deny(
                            &deny_ref,
                            format!("altering table '{table_name}' is denied"),
                        );
                        return Authorization::Deny;
                    }
                    let lower = table_name.to_ascii_lowercase();
                    match owners.get(&lower) {
                        Some(owner) if owner == &plugin_id => {
                            saw_alter_table.store(true, Ordering::Relaxed);
                            Authorization::Allow
                        }
                        Some(owner) => {
                            record_deny(
                                &deny_ref,
                                format!("cannot alter table '{table_name}': owned by plugin '{owner}'"),
                            );
                            Authorization::Deny
                        }
                        None => {
                            record_deny(
                                &deny_ref,
                                format!("cannot alter unregistered table '{table_name}'"),
                            );
                            Authorization::Deny
                        }
                    }
                }
                AuthAction::CreateIndex {
                    index_name,
                    table_name,
                }
                | AuthAction::DropIndex {
                    index_name,
                    table_name,
                } => {
                    if !is_custom_plugin_table_ci(table_name) {
                        record_deny(
                            &deny_ref,
                            format!("index operation on table '{table_name}' is denied"),
                        );
                        return Authorization::Deny;
                    }
                    let lower = table_name.to_ascii_lowercase();
                    let is_autoindex = index_name
                        .to_ascii_lowercase()
                        .starts_with("sqlite_autoindex_");
                    if is_autoindex {
                        // SQLite internally generates `sqlite_autoindex_<table>_N` for PRIMARY KEY
                        // / UNIQUE constraints during CREATE TABLE and removes it on DROP TABLE.
                        if let Some(owner) = owners.get(&lower)
                            && owner != &plugin_id
                        {
                            record_deny(
                                &deny_ref,
                                format!("table '{table_name}' is owned by plugin '{owner}'"),
                            );
                            return Authorization::Deny;
                        }
                        return Authorization::Allow;
                    }
                    if let Err(err) = validate_custom_index_name(index_name) {
                        record_deny(&deny_ref, err.to_string());
                        return Authorization::Deny;
                    }
                    match owners.get(&lower) {
                        Some(owner) if owner == &plugin_id => Authorization::Allow,
                        Some(owner) => {
                            record_deny(
                                &deny_ref,
                                format!("cannot modify index on '{table_name}': owned by plugin '{owner}'"),
                            );
                            Authorization::Deny
                        }
                        None => {
                            record_deny(
                                &deny_ref,
                                format!("table '{table_name}' is not registered"),
                            );
                            Authorization::Deny
                        }
                    }
                }
                AuthAction::Reindex { index_name } => {
                    if validate_custom_index_name(index_name).is_ok() {
                        Authorization::Allow
                    } else {
                        record_deny(
                            &deny_ref,
                            format!("reindexing '{index_name}' is denied"),
                        );
                        Authorization::Deny
                    }
                }
                other => {
                    record_deny(
                        &deny_ref,
                        format!("SQL operation {other:?} is not permitted in fs.db"),
                    );
                    Authorization::Deny
                }
            }
        }));

        let deadline = Instant::now() + timeout;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline));

        Self { conn, deny_reason }
    }

    fn take_deny_reason(&self) -> Option<String> {
        self.deny_reason
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }
}

impl Drop for SqlHookGuard<'_> {
    fn drop(&mut self) {
        self.conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}

fn record_deny(slot: &Arc<Mutex<Option<String>>>, msg: String) {
    if let Ok(mut guard) = slot.lock()
        && guard.is_none()
    {
        *guard = Some(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_and_records_persist_across_reopen_and_isolate_plugins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(".floatsuite/data.db");

        {
            let store = PluginDataStore::open(&db_path).expect("open");
            store
                .set_kv("p1", "secret", r#""abc""#, 5)
                .expect("set_kv p1");
            store
                .set_kv("p2", "secret", r#""xyz""#, 5)
                .expect("set_kv p2");

            let id1 = store
                .append_record(
                    "p1",
                    NewPluginRecord {
                        kind: "finding".to_owned(),
                        host: "API.Example.com".to_owned(),
                        path: "/v1/login".to_owned(),
                        title: "JWT Found".to_owned(),
                        summary: "Bearer token in response".to_owned(),
                        tags: vec!["jwt".to_owned(), "auth".to_owned()],
                        data: serde_json::json!({"severity": "high", "count": 2}),
                    },
                )
                .expect("append 1");
            let id2 = store
                .append_record(
                    "p1",
                    NewPluginRecord {
                        kind: "probe".to_owned(),
                        host: "other.local".to_owned(),
                        path: "/health".to_owned(),
                        title: "Probe".to_owned(),
                        summary: "100% ok".to_owned(),
                        tags: vec!["jwt-extra".to_owned()],
                        data: serde_json::Value::Null,
                    },
                )
                .expect("append 2");
            assert!(id2 > id1);

            // p2 cannot read or delete p1's record
            assert!(store.get_record("p2", id1).expect("get p2").is_none());
            assert!(!store.delete_record("p2", id1).expect("del p2"));

            // Exact tag matching: "jwt" matches id1 ONLY (not "jwt-extra")
            let by_tag = store
                .query_records(
                    "p1",
                    &PluginRecordFilter {
                        tag: Some("jwt".to_owned()),
                        ..Default::default()
                    },
                )
                .expect("query by tag");
            assert_eq!(by_tag.len(), 1);
            assert_eq!(by_tag[0].id, id1);
            assert_eq!(by_tag[0].data["severity"], "high");

            // Case-insensitive host filter
            let by_host = store
                .query_records(
                    "p1",
                    &PluginRecordFilter {
                        host: Some("api.example.com".to_owned()),
                        ..Default::default()
                    },
                )
                .expect("query by host");
            assert_eq!(by_host.len(), 1);

            // Escaped LIKE search matches literal '%'
            let by_pct = store
                .query_records(
                    "p1",
                    &PluginRecordFilter {
                        search: Some("100%".to_owned()),
                        ..Default::default()
                    },
                )
                .expect("query %");
            assert_eq!(by_pct.len(), 1);
            assert_eq!(by_pct[0].id, id2);
            assert_eq!(by_pct[0].data, serde_json::json!({}));

            // Oversized record is rejected
            let huge = "a".repeat(MAX_PLUGIN_RECORD_BYTES + 1);
            assert!(
                store
                    .append_record(
                        "p1",
                        NewPluginRecord {
                            summary: huge,
                            ..Default::default()
                        }
                    )
                    .is_err()
            );
        }

        // Reopen from disk and verify full persistence
        let reopened = PluginDataStore::open(&db_path).expect("reopen");
        let all_kv = reopened.load_all_kv().expect("load_all_kv");
        assert_eq!(all_kv["p1"]["secret"].0, serde_json::json!("abc"));
        assert_eq!(all_kv["p2"]["secret"].0, serde_json::json!("xyz"));
        assert_eq!(
            reopened
                .count_records("p1", &PluginRecordFilter::default())
                .expect("count"),
            2
        );
        assert_eq!(reopened.clear_records("p1").expect("clear"), 2);
        assert_eq!(
            reopened
                .count_records("p1", &PluginRecordFilter::default())
                .expect("count after clear"),
            0
        );
    }

    #[test]
    fn custom_plugin_tables_enforce_prefix_ownership_and_sqlite_authorizer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(".floatsuite/data.db");
        let store = PluginDataStore::open(&db_path).expect("open");

        // 1) Auto-prefix resolution from plugin_id + reserved / invalid name checks
        assert_eq!(
            resolve_plugin_table_name("shiro-detect", Some("hosts")).expect("resolve hosts"),
            "plugin_shiro_detect_hosts"
        );
        assert_eq!(
            resolve_plugin_table_name("shiro-detect", Some("")).expect("resolve default"),
            "plugin_shiro_detect"
        );
        assert_eq!(
            resolve_plugin_table_name("shiro-detect", Some("plugin_shiro_detect_hosts"))
                .expect("no double prefix"),
            "plugin_shiro_detect_hosts"
        );
        assert_eq!(
            resolve_plugin_table_name("shiro-detect", Some("scan-logs")).expect("kebab suffix"),
            "plugin_shiro_detect_scan_logs"
        );
        assert!(resolve_plugin_table_name("shiro-detect", Some("bad;name")).is_err());

        assert!(
            store
                .register_plugin_table("shiro-detect", "plugin_kv", "id INT", &[])
                .is_err()
        );
        assert!(
            store
                .register_plugin_table("shiro-detect", "plugin_records", "id INT", &[])
                .is_err()
        );
        assert!(
            store
                .register_plugin_table("shiro-detect", "plugin_tables", "id INT", &[])
                .is_err()
        );

        // 2) Register custom table using short name ("hosts") -> auto-prefixed `plugin_shiro_detect_hosts`
        let reg1 = store
            .register_plugin_table(
                "shiro-detect",
                "hosts",
                "host TEXT PRIMARY KEY, vuln INTEGER NOT NULL DEFAULT 0, hits INTEGER NOT NULL DEFAULT 0",
                &[PluginTableIndexSpec {
                    name: None,
                    columns: vec!["vuln".to_owned(), "hits".to_owned()],
                    unique: false,
                }],
            )
            .expect("register plugin_shiro_detect_hosts");
        assert!(reg1.created);
        assert_eq!(reg1.table, "plugin_shiro_detect_hosts");
        assert_eq!(reg1.plugin_id, "shiro-detect");

        // Idempotent repeat with either short name or full prefixed name
        let reg_again = store
            .register_plugin_table(
                "shiro-detect",
                "plugin_shiro_detect_hosts",
                "host TEXT PRIMARY KEY, vuln INTEGER NOT NULL DEFAULT 0, hits INTEGER NOT NULL DEFAULT 0",
                &[],
            )
            .expect("idempotent re-register");
        assert!(!reg_again.created);
        assert_eq!(reg_again.table, "plugin_shiro_detect_hosts");

        // Empty short name creates `plugin_shiro_detect`
        let reg_default = store
            .register_plugin_table("shiro-detect", "", "id INTEGER PRIMARY KEY", &[])
            .expect("register default table");
        assert!(reg_default.created);
        assert_eq!(reg_default.table, "plugin_shiro_detect");

        // Another plugin calling short name "hosts" gets its own isolated `plugin_other_hosts`
        let reg_other = store
            .register_plugin_table("other", "hosts", "host TEXT PRIMARY KEY", &[])
            .expect("other hosts");
        assert_eq!(reg_other.table, "plugin_other_hosts");

        // Another plugin CANNOT hijack `plugin_shiro_detect_hosts` by passing its full name
        assert!(
            store
                .register_plugin_table("other", "plugin_shiro_detect_hosts", "id INT", &[])
                .is_err()
        );

        // 3) Owner can INSERT / UPDATE / query with positional & named params
        let exec_res = store
            .exec_plugin_sql(
                "shiro-detect",
                "INSERT INTO plugin_shiro_detect_hosts (host, vuln, hits) VALUES (?, ?, ?)",
                &PluginSqlParams::Positional(vec![
                    PluginSqlValue::Text("a.target.local".to_owned()),
                    PluginSqlValue::Integer(1),
                    PluginSqlValue::Integer(5),
                ]),
            )
            .expect("insert positional");
        assert_eq!(exec_res.changes, 1);

        store
            .exec_plugin_sql(
                "shiro-detect",
                "INSERT INTO plugin_shiro_detect_hosts (host, vuln, hits) VALUES (:host, :vuln, :hits)",
                &PluginSqlParams::Named(vec![
                    ("host".to_owned(), PluginSqlValue::Text("b.target.local".to_owned())),
                    ("vuln".to_owned(), PluginSqlValue::Integer(0)),
                    ("hits".to_owned(), PluginSqlValue::Integer(2)),
                ]),
            )
            .expect("insert named");

        // 4) Read-shared across plugins; write/alter/drop strictly owned by creator
        let rows = store
            .query_plugin_sql(
                "SELECT host, vuln, hits FROM plugin_shiro_detect_hosts ORDER BY hits DESC",
                &PluginSqlParams::None,
            )
            .expect("query custom table");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0][0],
            ("host".to_owned(), PluginSqlValue::Text("a.target.local".to_owned()))
        );

        assert!(
            store
                .exec_plugin_sql(
                    "other",
                    "DELETE FROM plugin_shiro_detect_hosts",
                    &PluginSqlParams::None
                )
                .is_err()
        );
        assert!(
            store
                .exec_plugin_sql(
                    "other",
                    "DROP TABLE plugin_shiro_detect_hosts",
                    &PluginSqlParams::None
                )
                .is_err()
        );
        assert!(
            store
                .drop_plugin_table("other", "plugin_shiro_detect_hosts")
                .is_err()
        );

        // 5) System tables, catalog, and dangerous SQL are strictly blocked
        assert!(
            store
                .query_plugin_sql("SELECT * FROM plugin_kv", &PluginSqlParams::None)
                .is_err()
        );
        assert!(
            store
                .query_plugin_sql("SELECT * FROM plugin_records", &PluginSqlParams::None)
                .is_err()
        );
        assert!(
            store
                .query_plugin_sql("SELECT * FROM plugin_tables", &PluginSqlParams::None)
                .is_err()
        );
        assert!(
            store
                .query_plugin_sql("SELECT * FROM sqlite_master", &PluginSqlParams::None)
                .is_err()
        );
        assert!(
            store
                .exec_plugin_sql(
                    "shiro-detect",
                    "PRAGMA journal_mode = DELETE",
                    &PluginSqlParams::None
                )
                .is_err()
        );
        assert!(
            store
                .exec_plugin_sql(
                    "shiro-detect",
                    "ATTACH DATABASE ':memory:' AS evil",
                    &PluginSqlParams::None
                )
                .is_err()
        );
        assert!(
            store
                .exec_plugin_sql(
                    "shiro-detect",
                    "ALTER TABLE plugin_shiro_detect_hosts RENAME TO escaped_name",
                    &PluginSqlParams::None
                )
                .is_err()
        );
        assert!(
            store
                .query_plugin_sql(
                    "INSERT INTO plugin_shiro_detect_hosts (host) VALUES ('x')",
                    &PluginSqlParams::None
                )
                .is_err()
        );

        // 6) Recursive CTE DoS times out cleanly via progress_handler
        let timeout_res = store.query_plugin_sql(
            "WITH RECURSIVE inf(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM inf) SELECT COUNT(*) FROM inf",
            &PluginSqlParams::None,
        );
        assert!(
            matches!(timeout_res, Err(PluginDataError::Limit(_))),
            "expected Limit timeout error, got: {timeout_res:?}"
        );

        // 7) Listing and dropping custom tables (short name works!)
        let list_for_shiro = store.list_plugin_tables("shiro-detect").expect("list shiro");
        assert_eq!(list_for_shiro.len(), 3);
        assert_eq!(list_for_shiro.iter().filter(|t| t.own).count(), 2);

        assert!(
            store
                .drop_plugin_table("shiro-detect", "hosts")
                .expect("drop by short name")
        );
        assert!(
            store
                .drop_plugin_table("shiro-detect", "")
                .expect("drop default table")
        );
        assert!(
            store
                .drop_plugin_table("other", "hosts")
                .expect("drop other hosts")
        );
        assert!(
            store
                .list_plugin_tables("shiro-detect")
                .expect("list after drop")
                .is_empty()
        );
    }

    #[test]
    fn ai_sessions_and_messages_persist_and_are_blocked_from_plugin_sql() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(".floatsuite/data.db");
        let store = PluginDataStore::open(&db_path).expect("open");

        let s1 = store.create_ai_session("排查 Shiro 插件").expect("create s1");
        let s2 = store.create_ai_session("新会话").expect("create s2");
        assert!(s2.id > s1.id);

        store
            .save_ai_session_messages(
                s1.id,
                Some("排查 Shiro 插件"),
                &[
                    PersistedAiMessage {
                        role: "user".to_owned(),
                        content: "帮我改一下 shiro 插件".to_owned(),
                        reasoning: String::new(),
                        thinking_secs: None,
                        context_label: Some("GET target/login".to_owned()),
                        wire_content: "帮我改一下 shiro 插件".to_owned(),
                        images: vec![PersistedAiImage {
                            id: 1,
                            label: "shot.png".to_owned(),
                            mime: "image/png".to_owned(),
                            width: 100,
                            height: 50,
                            size_bytes: 120,
                            data_url: "data:image/png;base64,AAAA".to_owned(),
                        }],
                        tool_calls: Vec::new(),
                        interrupted: false,
                    },
                    PersistedAiMessage {
                        role: "assistant".to_owned(),
                        content: "已修改完成".to_owned(),
                        reasoning: "先读取文件".to_owned(),
                        thinking_secs: Some(1.5),
                        context_label: None,
                        wire_content: String::new(),
                        images: Vec::new(),
                        tool_calls: vec![PersistedAiToolCall {
                            id: "call_1".to_owned(),
                            name: "edit_file".to_owned(),
                            summary: "edit_file .floatsuite/plugins/shiro.plugin".to_owned(),
                            output_preview: "ok".to_owned(),
                            ok: true,
                            done: true,
                        }],
                        interrupted: false,
                    },
                ],
            )
            .expect("save s1");

        let sessions = store.list_ai_sessions(20).expect("list");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, s1.id); // s1 updated most recently
        assert_eq!(sessions[0].message_count, 2);

        let loaded = store.load_ai_session_messages(s1.id).expect("load s1");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].images[0].label, "shot.png");
        assert_eq!(loaded[1].tool_calls[0].name, "edit_file");

        // Plugins cannot read ai_sessions or ai_messages via fs.db.query
        assert!(
            store
                .query_plugin_sql("SELECT * FROM ai_sessions", &PluginSqlParams::None)
                .is_err()
        );
        assert!(
            store
                .query_plugin_sql("SELECT * FROM ai_messages", &PluginSqlParams::None)
                .is_err()
        );

        assert!(store.delete_ai_session(s1.id).expect("delete s1"));
        assert!(store.load_ai_session_messages(s1.id).expect("load after del").is_empty());
        assert_eq!(store.list_ai_sessions(20).expect("list after del").len(), 1);
    }

    #[test]
    fn plugin_sql_sandbox_blocks_sqlite_sequence_sqlite_master_and_cross_plugin_squatting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(".floatsuite/data.db");
        let store = PluginDataStore::open(&db_path).expect("open");

        // Seed AUTOINCREMENT tables (`ai_sessions`, `plugin_records`) so `sqlite_sequence` exists.
        let _ = store.create_ai_session("seed").expect("create ai session");
        let _ = store
            .append_record(
                "victim",
                NewPluginRecord {
                    title: "seed".to_owned(),
                    ..Default::default()
                },
            )
            .expect("append victim record");

        store
            .register_plugin_table("evil", "own", "id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT", &[])
            .expect("register evil table");

        // 1) Writable `sqlite_sequence` bypasses MUST be blocked.
        for sql in [
            "UPDATE sqlite_sequence SET seq = 9223372036854775807 WHERE name = 'ai_sessions'",
            "DELETE FROM sqlite_sequence WHERE name = 'plugin_records'",
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('ai_messages', 9223372036854775807)",
        ] {
            let err = store
                .exec_plugin_sql("evil", sql, &PluginSqlParams::None)
                .expect_err(&format!("must deny sqlite_sequence DML: {sql}"));
            assert!(
                matches!(err, PluginDataError::Denied(_)),
                "expected Denied for {sql}, got {err:?}"
            );
        }

        // AUTOINCREMENT on ai_sessions and plugin_records still succeeds.
        assert!(store.create_ai_session("after-attack").is_ok());
        assert!(
            store
                .append_record(
                    "victim",
                    NewPluginRecord {
                        title: "after".to_owned(),
                        ..Default::default()
                    }
                )
                .is_ok()
        );

        // 2) `sqlite_master` / `sqlite_schema` / `sqlite_sequence` catalog exfiltration via DML/DDL MUST be blocked.
        for sql in [
            "INSERT INTO plugin_evil_own (v) SELECT sql FROM sqlite_master",
            "INSERT INTO plugin_evil_own (v) SELECT sql FROM sqlite_schema",
            "INSERT INTO plugin_evil_own (v) SELECT name FROM sqlite_sequence",
            "CREATE TABLE plugin_evil_leak AS SELECT sql FROM sqlite_master",
            "UPDATE plugin_evil_own SET v = (SELECT sql FROM sqlite_master LIMIT 1)",
            "DELETE FROM plugin_evil_own WHERE v IN (SELECT sql FROM sqlite_master)",
            "UPDATE plugin_evil_own SET v = (SELECT name FROM sqlite_sequence LIMIT 1)",
        ] {
            let err = store
                .exec_plugin_sql("evil", sql, &PluginSqlParams::None)
                .expect_err(&format!("must deny catalog read: {sql}"));
            assert!(
                matches!(err, PluginDataError::Denied(_)),
                "expected Denied for {sql}, got {err:?}"
            );
        }

        // 3) Cross-plugin namespace squatting via CREATE TABLE and ALTER TABLE RENAME TO MUST be blocked.
        assert!(matches!(
            store.exec_plugin_sql(
                "evil",
                "CREATE TABLE plugin_victim_hosts (host TEXT)",
                &PluginSqlParams::None,
            ),
            Err(PluginDataError::Denied(_))
        ));
        assert!(matches!(
            store.exec_plugin_sql(
                "evil",
                "ALTER TABLE plugin_evil_own RENAME TO plugin_victim_hosts",
                &PluginSqlParams::None,
            ),
            Err(PluginDataError::Denied(_))
        ));
        // Prefix boundary check: `plugin_evil2` must NOT match `plugin_evil`!
        assert!(matches!(
            store.exec_plugin_sql(
                "evil",
                "CREATE TABLE plugin_evil2_hosts (host TEXT)",
                &PluginSqlParams::None,
            ),
            Err(PluginDataError::Denied(_))
        ));

        // 4) Legitimate own-namespace DDL/DML (including AUTOINCREMENT table drop & rename) still works.
        store
            .exec_plugin_sql(
                "evil",
                "INSERT INTO plugin_evil_own (v) VALUES ('ok')",
                &PluginSqlParams::None,
            )
            .expect("insert own");
        store
            .exec_plugin_sql(
                "evil",
                "ALTER TABLE plugin_evil_own RENAME TO plugin_evil_own2",
                &PluginSqlParams::None,
            )
            .expect("rename within own namespace");
        assert!(
            store
                .drop_plugin_table("evil", "plugin_evil_own2")
                .expect("drop own autoincrement table")
        );
    }
}
