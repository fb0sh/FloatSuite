//! SQLite WAL history store with lazy raw-payload loading and decompressed text search.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params, params_from_iter};
use thiserror::Error;

use crate::http_wire::{MAX_CAPTURE_BODY_BYTES, decompress_body_prefix, split_head_and_body};
use crate::ws_wire::{WsDirection, WsOpcode};

/// Maximum decompressed payload size indexed for full-text substring search (2 MiB).
pub const MAX_SEARCH_DECOMPRESS_BYTES: usize = 2 * 1024 * 1024;
/// Maximum cumulative payload bytes scanned during non-FTS `search_global` fallback (32 MiB).
const MAX_FALLBACK_PAYLOAD_SCAN_BYTES: usize = 32 * 1024 * 1024;

const BUSY_TIMEOUT_SECS: u64 = 5;
const STATEMENT_CACHE_CAPACITY: usize = 64;

const SUMMARY_COLUMNS: &str = "id, timestamp_ms, scheme, host, port, method, path, query, status_code, \
     response_len, mime_type, duration_ms, tls, edited, truncated, tags, note";

const INSERT_META_SQL: &str = "INSERT INTO history (
    timestamp_ms, scheme, host, port, method, path, query, status_code,
    response_len, mime_type, duration_ms, tls, edited, truncated,
    tags, note, is_static
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
    ?9, ?10, ?11, ?12, ?13, ?14,
    ?15, ?16, ?17
)";

const INSERT_PAYLOAD_SQL: &str = "INSERT INTO history_payloads (
    history_id, request_raw, response_raw, response_content_encoding,
    request_search_text, response_search_text
) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

const INSERT_META_FTS_SQL: &str = "INSERT INTO history_meta_fts (
    rowid, host, path, query, method, tags, note, status_text
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const INSERT_PAYLOAD_FTS_SQL: &str = "INSERT INTO history_fts (
    rowid, host, path, query, method, tags, note, status_text,
    request_search_text, response_search_text
) VALUES (?1, '', '', '', '', '', '', '', ?2, ?3)";

const DETAIL_SQL: &str = "SELECT h.id, h.timestamp_ms, h.scheme, h.host, h.port, h.method, h.path, \
     h.query, h.status_code, h.response_len, h.mime_type, h.duration_ms, h.tls, h.edited, \
     h.truncated, h.tags, h.note, p.request_raw, p.response_raw, p.response_content_encoding \
     FROM history h \
     JOIN history_payloads p ON p.history_id = h.id \
     WHERE h.id = ?1";

const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    ".css", ".js", ".mjs", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp", ".woff",
    ".woff2", ".ttf", ".eot", ".map",
];

const WRITE_PRAGMAS_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -32768;
PRAGMA mmap_size = 268435456;
PRAGMA journal_size_limit = 67108864;
"#;

const READ_PRAGMAS_SQL: &str = r#"
PRAGMA query_only = ON;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -32768;
PRAGMA mmap_size = 268435456;
"#;

const INIT_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timestamp_ms INTEGER NOT NULL,
    scheme TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    method TEXT NOT NULL,
    path TEXT NOT NULL,
    query TEXT NOT NULL,
    status_code INTEGER NOT NULL,
    response_len INTEGER NOT NULL,
    mime_type TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    tls INTEGER NOT NULL,
    edited INTEGER NOT NULL,
    truncated INTEGER NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    is_static INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS history_payloads (
    history_id INTEGER PRIMARY KEY,
    request_raw BLOB NOT NULL,
    response_raw BLOB NOT NULL,
    response_content_encoding TEXT,
    request_search_text TEXT NOT NULL,
    response_search_text TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS history_meta_fts USING fts5(
    host,
    path,
    query,
    method,
    tags,
    note,
    status_text,
    content='',
    contentless_delete=1,
    tokenize='trigram'
);

CREATE VIRTUAL TABLE IF NOT EXISTS history_fts USING fts5(
    host,
    path,
    query,
    method,
    tags,
    note,
    status_text,
    request_search_text,
    response_search_text,
    content='',
    contentless_delete=1,
    tokenize='trigram'
);

CREATE TABLE IF NOT EXISTS ws_connections (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    history_id INTEGER,
    timestamp_ms INTEGER NOT NULL,
    scheme TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    path TEXT NOT NULL,
    query TEXT NOT NULL,
    tls INTEGER NOT NULL,
    request_head BLOB NOT NULL,
    response_head BLOB NOT NULL,
    closed_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS ws_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    connection_id INTEGER NOT NULL,
    timestamp_ms INTEGER NOT NULL,
    direction INTEGER NOT NULL,
    opcode INTEGER NOT NULL,
    payload_len INTEGER NOT NULL,
    preview TEXT NOT NULL DEFAULT '',
    edited INTEGER NOT NULL DEFAULT 0,
    dropped INTEGER NOT NULL DEFAULT 0,
    truncated INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS ws_message_payloads (
    message_id INTEGER PRIMARY KEY,
    payload BLOB NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS ws_messages_fts USING fts5(
    host,
    path,
    payload_text,
    note,
    content='',
    contentless_delete=1,
    tokenize='trigram'
);
"#;

const INIT_INDEXES_SQL: &str = r#"
DROP INDEX IF EXISTS idx_history_method;
DROP INDEX IF EXISTS idx_history_status_code;
DROP INDEX IF EXISTS idx_history_host;
DROP INDEX IF EXISTS idx_history_timestamp_ms;
DROP INDEX IF EXISTS idx_history_static_method_id;

CREATE INDEX IF NOT EXISTS idx_history_method_nocase ON history (method COLLATE NOCASE, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_status_code_id ON history (status_code, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_method_status_id ON history (method COLLATE NOCASE, status_code, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_host_nocase ON history (host COLLATE NOCASE, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_port_id ON history (port, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_static_id ON history (is_static, id DESC);
CREATE INDEX IF NOT EXISTS idx_history_static_method_status_id ON history (is_static, method COLLATE NOCASE, id DESC, status_code);
CREATE INDEX IF NOT EXISTS idx_history_static_status_id ON history (is_static, status_code, id DESC);
CREATE INDEX IF NOT EXISTS idx_ws_messages_conn_id ON ws_messages (connection_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_ws_messages_dir_id ON ws_messages (direction, id DESC);
CREATE INDEX IF NOT EXISTS idx_ws_connections_ts ON ws_connections (timestamp_ms DESC);
"#;

/// Errors returned by [`HistoryStore`] operations.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("history query cancelled")]
    Cancelled,
    #[error("history store lock poisoned")]
    LockPoisoned,
}

/// Input payload for inserting a captured HTTP exchange into [`HistoryStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHistoryEntry {
    pub timestamp_ms: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub status_code: u16,
    pub mime_type: String,
    pub duration_ms: u64,
    pub tls: bool,
    pub edited: bool,
    pub truncated: bool,
    pub tags: Vec<String>,
    pub note: String,
    pub request_raw: Vec<u8>,
    pub response_raw: Vec<u8>,
    pub response_content_encoding: Option<String>,
}

/// Lightweight metadata row returned by [`HistoryStore::query_summaries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySummary {
    pub id: i64,
    pub timestamp_ms: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub method: String,
    pub path: String,
    pub query: String,
    pub status_code: u16,
    pub response_len: usize,
    pub mime_type: String,
    pub duration_ms: u64,
    pub tls: bool,
    pub edited: bool,
    pub truncated: bool,
    pub tags: Vec<String>,
    pub note: String,
}

/// Full persisted HTTP exchange loaded lazily by [`HistoryStore::get_detail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryDetail {
    pub summary: HistorySummary,
    pub request_raw: Vec<u8>,
    pub response_raw: Vec<u8>,
    pub response_content_encoding: Option<String>,
}

/// Filter criteria for [`HistoryStore::query_summaries`] and [`HistoryStore::count_filtered`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub search: String,
    pub search_payload: bool,
    pub method: Option<String>,
    pub host: Option<String>,
    pub status_class: Option<u16>,
    pub hide_static: bool,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// Which part of a captured HTTP exchange matched a global search query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySearchSection {
    Meta,
    Request,
    Response,
}

/// Single matched history item returned by [`HistoryStore::search_global`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchHit {
    pub id: i64,
    pub method: String,
    pub host: String,
    pub path: String,
    pub query: String,
    pub status_code: u16,
    pub section: HistorySearchSection,
    pub preview: String,
    pub highlight: std::ops::Range<usize>,
}

/// Thread-safe SQLite-backed history store operating in WAL mode with separate writer and
/// read-only query connections so concurrent UI searches never stall proxy inserts.
pub struct HistoryStore {
    write_conn: Mutex<Connection>,
    read_conn: Mutex<Connection>,
}

struct QueryProgressGuard<'a> {
    conn: &'a Connection,
}

impl<'a> QueryProgressGuard<'a> {
    fn install(conn: &'a Connection, cancel: Option<&AtomicBool>) -> Self {
        if let Some(flag) = cancel {
            let ptr = flag as *const AtomicBool as usize;
            // SAFETY: `flag` outlives `QueryProgressGuard` (which drops before `query_summaries`
            // returns) and `Drop` unconditionally clears the SQLite progress handler.
            conn.progress_handler(
                256,
                Some(move || unsafe { &*(ptr as *const AtomicBool) }.load(Ordering::Acquire)),
            );
        }
        Self { conn }
    }
}

impl Drop for QueryProgressGuard<'_> {
    fn drop(&mut self) {
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}

impl HistoryStore {
    /// Opens (or initializes) a SQLite WAL history database at `db_path`.
    pub fn open(db_path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let mut write_conn = Connection::open(db_path)?;
        write_conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        write_conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        write_conn.execute_batch(WRITE_PRAGMAS_SQL)?;
        write_conn.execute_batch(INIT_TABLES_SQL)?;
        migrate_history_schema(&mut write_conn)?;
        write_conn.execute_batch(INIT_INDEXES_SQL)?;

        let read_conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        read_conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        read_conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        read_conn.execute_batch(READ_PRAGMAS_SQL)?;

        Ok(Self {
            write_conn: Mutex::new(write_conn),
            read_conn: Mutex::new(read_conn),
        })
    }

    /// Inserts a captured exchange, enforcing [`MAX_CAPTURE_BODY_BYTES`] truncation and indexing
    /// searchable header/body text (decompressing text-like responses up to
    /// [`MAX_SEARCH_DECOMPRESS_BYTES`]).
    pub fn insert(&self, entry: NewHistoryEntry) -> Result<HistorySummary, StorageError> {
        let prepared = prepare_entry(entry);

        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let id = {
            let mut meta_stmt = tx.prepare_cached(INSERT_META_SQL)?;
            let mut payload_stmt = tx.prepare_cached(INSERT_PAYLOAD_SQL)?;
            let mut meta_fts_stmt = tx.prepare_cached(INSERT_META_FTS_SQL)?;
            let mut payload_fts_stmt = tx.prepare_cached(INSERT_PAYLOAD_FTS_SQL)?;
            execute_prepared_insert(
                &tx,
                &mut meta_stmt,
                &mut payload_stmt,
                &mut meta_fts_stmt,
                &mut payload_fts_stmt,
                &prepared,
            )?
        };
        tx.commit()?;
        Ok(prepared.into_summary(id))
    }

    /// Inserts multiple captured exchanges inside a single SQLite transaction using cached
    /// prepared statements, preprocessing truncation and search text before acquiring the lock.
    pub fn insert_batch(
        &self,
        entries: Vec<NewHistoryEntry>,
    ) -> Result<Vec<HistorySummary>, StorageError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let prepared: Vec<PreparedEntry> = entries.into_iter().map(prepare_entry).collect();
        let mut summaries = Vec::with_capacity(prepared.len());

        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        {
            let mut meta_stmt = tx.prepare_cached(INSERT_META_SQL)?;
            let mut payload_stmt = tx.prepare_cached(INSERT_PAYLOAD_SQL)?;
            let mut meta_fts_stmt = tx.prepare_cached(INSERT_META_FTS_SQL)?;
            let mut payload_fts_stmt = tx.prepare_cached(INSERT_PAYLOAD_FTS_SQL)?;
            for item in prepared {
                let id = execute_prepared_insert(
                    &tx,
                    &mut meta_stmt,
                    &mut payload_stmt,
                    &mut meta_fts_stmt,
                    &mut payload_fts_stmt,
                    &item,
                )?;
                summaries.push(item.into_summary(id));
            }
        }
        tx.commit()?;
        Ok(summaries)
    }

    /// Queries lightweight summary rows matching `filter` (honoring optional `host`, `limit`,
    /// and `offset`), aborting early with [`StorageError::Cancelled`] when `cancel` is set to
    /// `true` (including mid-scan inside SQLite via `progress_handler`).
    pub fn query_summaries(
        &self,
        filter: &HistoryFilter,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<HistorySummary>, StorageError> {
        check_cancelled(cancel)?;

        let (where_sql, mut values) = build_history_where(filter);
        let mut sql = format!("SELECT {SUMMARY_COLUMNS} FROM history{where_sql} ORDER BY id DESC");
        if let Some(limit) = filter.limit {
            values.push(Value::Integer(limit.min(i64::MAX as usize) as i64));
            let lim_idx = values.len();
            sql.push_str(&format!(" LIMIT ?{lim_idx}"));
            if let Some(offset) = filter.offset
                && offset > 0
            {
                values.push(Value::Integer(offset.min(i64::MAX as usize) as i64));
                let off_idx = values.len();
                sql.push_str(&format!(" OFFSET ?{off_idx}"));
            }
        } else if let Some(offset) = filter.offset
            && offset > 0
        {
            values.push(Value::Integer(offset.min(i64::MAX as usize) as i64));
            let off_idx = values.len();
            sql.push_str(&format!(" LIMIT -1 OFFSET ?{off_idx}"));
        }

        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(cancel)?;
        let _progress_guard = QueryProgressGuard::install(&conn, cancel);

        let mut stmt = conn.prepare_cached(&sql).map_err(map_query_sqlite_err)?;
        let mut rows = stmt
            .query(params_from_iter(values))
            .map_err(map_query_sqlite_err)?;
        let mut summaries = Vec::with_capacity(filter.limit.unwrap_or(256).min(4096));

        while let Some(row) = rows.next().map_err(map_query_sqlite_err)? {
            check_cancelled(cancel)?;
            summaries.push(row_to_summary(row)?);
        }

        check_cancelled(cancel)?;
        Ok(summaries)
    }

    /// Queries a bounded page of summary rows matching `filter` using SQL `LIMIT`/`OFFSET`.
    pub fn query_summaries_page(
        &self,
        filter: &HistoryFilter,
        limit: usize,
        offset: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<HistorySummary>, StorageError> {
        let mut paged = filter.clone();
        paged.limit = Some(limit);
        paged.offset = Some(offset);
        self.query_summaries(&paged, cancel)
    }

    /// Counts history rows matching `filter` directly in SQL (ignoring `limit`/`offset`).
    pub fn count_filtered(
        &self,
        filter: &HistoryFilter,
        cancel: Option<&AtomicBool>,
    ) -> Result<usize, StorageError> {
        check_cancelled(cancel)?;

        let (where_sql, values) = build_history_where(filter);
        let sql = format!("SELECT COUNT(*) FROM history{where_sql}");

        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(cancel)?;
        let _progress_guard = QueryProgressGuard::install(&conn, cancel);

        let mut stmt = conn.prepare_cached(&sql).map_err(map_query_sqlite_err)?;
        let n: i64 = stmt
            .query_row(params_from_iter(values), |row| row.get(0))
            .map_err(map_query_sqlite_err)?;
        check_cancelled(cancel)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Queries lightweight summary rows for an exact host (case-insensitive) and optional port,
    /// directly using `idx_history_host_nocase` without a `TEMP B-TREE` sort or full-table scan.
    pub fn query_summaries_for_exact_host(
        &self,
        host: &str,
        port: Option<u16>,
        limit: Option<usize>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<HistorySummary>, StorageError> {
        check_cancelled(cancel)?;
        let trimmed = host.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let mut values = vec![Value::Text(trimmed.to_owned())];
        let mut sql = format!("SELECT {SUMMARY_COLUMNS} FROM history WHERE host = ?1 COLLATE NOCASE");
        if let Some(p) = port {
            values.push(Value::Integer(i64::from(p)));
            sql.push_str(&format!(" AND port = ?{}", values.len()));
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(lim) = limit {
            values.push(Value::Integer(lim.min(i64::MAX as usize) as i64));
            sql.push_str(&format!(" LIMIT ?{}", values.len()));
        }

        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(cancel)?;
        let _progress_guard = QueryProgressGuard::install(&conn, cancel);

        let mut stmt = conn.prepare_cached(&sql).map_err(map_query_sqlite_err)?;
        let mut rows = stmt
            .query(params_from_iter(values))
            .map_err(map_query_sqlite_err)?;
        let mut summaries = Vec::with_capacity(limit.unwrap_or(256).min(4096));
        while let Some(row) = rows.next().map_err(map_query_sqlite_err)? {
            check_cancelled(cancel)?;
            summaries.push(row_to_summary(row)?);
        }
        check_cancelled(cancel)?;
        Ok(summaries)
    }

    /// Lazily fetches lightweight summary rows for a batch of `ids` without reading raw payload
    /// blobs (ideal for pre-filtering against scope rules before loading details).
    pub fn get_summaries_by_ids(&self, ids: &[i64]) -> Result<Vec<HistorySummary>, StorageError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut out = Vec::with_capacity(ids.len());
        // Chunk to stay comfortably below SQLite's bind parameter limit (999/32766).
        for chunk in ids.chunks(256) {
            if chunk.len() == 1 {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, timestamp_ms, scheme, host, port, method, path, query, status_code, \
                     response_len, mime_type, duration_ms, tls, edited, truncated, tags, note \
                     FROM history WHERE id = ?1",
                )?;
                if let Some(summary) = stmt.query_row(params![chunk[0]], row_to_summary).optional()? {
                    out.push(summary);
                }
                continue;
            }
            let mut sql = String::with_capacity(
                SUMMARY_COLUMNS.len() + 64 + chunk.len() * 5,
            );
            sql.push_str("SELECT ");
            sql.push_str(SUMMARY_COLUMNS);
            sql.push_str(" FROM history WHERE id IN (");
            for i in 1..=chunk.len() {
                if i > 1 {
                    sql.push_str(", ");
                }
                let _ = write!(sql, "?{i}");
            }
            sql.push_str(") ORDER BY id ASC");
            if chunk.len() == 256 {
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                while let Some(row) = rows.next()? {
                    out.push(row_to_summary(row)?);
                }
            } else {
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                while let Some(row) = rows.next()? {
                    out.push(row_to_summary(row)?);
                }
            }
        }
        Ok(out)
    }

    /// Lazily fetches full raw request and response payloads for a batch of `ids` in a single
    /// chunked SQL query per 128 IDs instead of N+1 `get_detail` calls.
    pub fn get_details_by_ids(&self, ids: &[i64]) -> Result<Vec<HistoryDetail>, StorageError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(128) {
            if chunk.len() == 1 {
                let mut stmt = conn.prepare_cached(DETAIL_SQL)?;
                if let Some(detail) = stmt
                    .query_row(params![chunk[0]], |row| {
                        let summary = row_to_summary(row)?;
                        let request_raw: Vec<u8> = row.get(17)?;
                        let response_raw: Vec<u8> = row.get(18)?;
                        let response_content_encoding: Option<String> = row.get(19)?;
                        Ok(HistoryDetail {
                            summary,
                            request_raw,
                            response_raw,
                            response_content_encoding,
                        })
                    })
                    .optional()?
                {
                    out.push(detail);
                }
                continue;
            }
            let mut sql = String::with_capacity(320 + chunk.len() * 5);
            sql.push_str(
                "SELECT h.id, h.timestamp_ms, h.scheme, h.host, h.port, h.method, h.path, \
                        h.query, h.status_code, h.response_len, h.mime_type, h.duration_ms, h.tls, h.edited, \
                        h.truncated, h.tags, h.note, p.request_raw, p.response_raw, p.response_content_encoding \
                 FROM history h \
                 JOIN history_payloads p ON p.history_id = h.id \
                 WHERE h.id IN (",
            );
            for i in 1..=chunk.len() {
                if i > 1 {
                    sql.push_str(", ");
                }
                let _ = write!(sql, "?{i}");
            }
            sql.push_str(") ORDER BY h.id ASC");
            let mut collect_rows = |rows: &mut rusqlite::Rows<'_>| -> Result<(), StorageError> {
                while let Some(row) = rows.next()? {
                    let summary = row_to_summary(row)?;
                    let request_raw: Vec<u8> = row.get(17)?;
                    let response_raw: Vec<u8> = row.get(18)?;
                    let response_content_encoding: Option<String> = row.get(19)?;
                    out.push(HistoryDetail {
                        summary,
                        request_raw,
                        response_raw,
                        response_content_encoding,
                    });
                }
                Ok(())
            };
            if chunk.len() == 128 {
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                collect_rows(&mut rows)?;
            } else {
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
                collect_rows(&mut rows)?;
            }
        }
        Ok(out)
    }

    /// Lazily fetches the full raw request and response payloads for `id`.
    pub fn get_detail(&self, id: i64) -> Result<Option<HistoryDetail>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(DETAIL_SQL)?;
        stmt.query_row(params![id], |row| {
            let summary = row_to_summary(row)?;
            let request_raw: Vec<u8> = row.get(17)?;
            let response_raw: Vec<u8> = row.get(18)?;
            let response_content_encoding: Option<String> = row.get(19)?;
            Ok(HistoryDetail {
                summary,
                request_raw,
                response_raw,
                response_content_encoding,
            })
        })
        .optional()
        .map_err(StorageError::from)
    }

    /// Searches across captured HTTP history (metadata + request/response search text) for the
    /// unified Global Search panel.
    ///
    /// Uses the FTS5 trigram index on literal queries `>= 3` chars for sub-millisecond candidate
    /// narrowing, then verifies exact `CompiledMatcher` semantics (`case_sensitive`, `whole_word`,
    /// `is_regex`) and returns highlighted snippets with cooperative cancellation.
    pub fn search_global(
        &self,
        query: &crate::search::SearchQuery,
        matcher: &crate::search::CompiledMatcher,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<HistorySearchHit>, StorageError> {
        check_cancelled(Some(cancel))?;
        if limit == 0 || query.pattern.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(Some(cancel))?;
        let _progress_guard = QueryProgressGuard::install(&conn, Some(cancel));

        let use_fts = !query.is_regex
            && query.pattern.chars().count() >= 3
            && !query.pattern.contains('\0');

        let mut hits = Vec::with_capacity(limit.min(64));
        let mut meta_line = String::with_capacity(256);

        if use_fts {
            let can_match_status = query.pattern.bytes().all(|b| b.is_ascii_digit());
            let meta_fts_query = build_meta_fts5_trigram_query(&query.pattern, can_match_status);
            let payload_fts_query = build_payload_fts5_trigram_query(&query.pattern);
            let cand_limit = (limit.saturating_mul(4)).clamp(limit, 2000) as i64;
            // Fetch metadata columns first; only look up multi-MB `history_payloads` by PK when
            // `meta_line` does not already produce a match.
            let mut meta_stmt = conn
                .prepare_cached(
                    "SELECT id, method, host, path, query, status_code, tags, note \
                     FROM history \
                     WHERE id IN ( \
                         SELECT id FROM ( \
                             SELECT rowid AS id FROM history_meta_fts WHERE history_meta_fts MATCH ?1 \
                             UNION \
                             SELECT rowid AS id FROM history_fts WHERE history_fts MATCH ?2 \
                         ) \
                         ORDER BY id DESC LIMIT ?3 \
                     ) \
                     ORDER BY id DESC",
                )
                .map_err(map_query_sqlite_err)?;
            let mut payload_stmt = conn
                .prepare_cached(
                    "SELECT COALESCE(request_search_text, ''), \
                            COALESCE(response_search_text, '') \
                     FROM history_payloads \
                     WHERE history_id = ?1",
                )
                .map_err(map_query_sqlite_err)?;
            let mut rows = meta_stmt
                .query(params![meta_fts_query, payload_fts_query, cand_limit])
                .map_err(map_query_sqlite_err)?;
            while let Some(row) = rows.next().map_err(map_query_sqlite_err)? {
                check_cancelled(Some(cancel))?;
                let id: i64 = row.get(0)?;
                let method = row.get_ref(1)?.as_str().unwrap_or("");
                let host = row.get_ref(2)?.as_str().unwrap_or("");
                let path = row.get_ref(3)?.as_str().unwrap_or("");
                let qstr = row.get_ref(4)?.as_str().unwrap_or("");
                let status_code = u16::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
                let tags = row.get_ref(6)?.as_str().unwrap_or("");
                let note = row.get_ref(7)?.as_str().unwrap_or("");

                meta_line.clear();
                if qstr.is_empty() {
                    let _ = write!(meta_line, "{method} {host}{path} {status_code} {tags} {note}");
                } else {
                    let _ = write!(
                        meta_line,
                        "{method} {host}{path}?{qstr} {status_code} {tags} {note}"
                    );
                }
                if let Some((_, preview, highlight)) =
                    crate::search::extract_first_snippet(&meta_line, matcher)
                {
                    hits.push(HistorySearchHit {
                        id,
                        method: method.to_owned(),
                        host: host.to_owned(),
                        path: path.to_owned(),
                        query: qstr.to_owned(),
                        status_code,
                        section: HistorySearchSection::Meta,
                        preview,
                        highlight,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                    continue;
                }

                // Scan borrowed SQLite payload slices directly inside `query_row` so multi-MB
                // request/response search text is never copied onto the Rust heap.
                let matched_opt = payload_stmt
                    .query_row(params![id], |p_row| {
                        let req_text = p_row.get_ref(0)?.as_str().unwrap_or("");
                        let resp_text = p_row.get_ref(1)?.as_str().unwrap_or("");
                        let hit = crate::search::extract_first_snippet(req_text, matcher)
                            .map(|(_, p, hl)| (HistorySearchSection::Request, p, hl))
                            .or_else(|| {
                                crate::search::extract_first_snippet(resp_text, matcher)
                                    .map(|(_, p, hl)| (HistorySearchSection::Response, p, hl))
                            });
                        Ok(hit)
                    })
                    .optional()
                    .map_err(map_query_sqlite_err)?
                    .flatten();
                if let Some((section, preview, highlight)) = matched_opt {
                    hits.push(HistorySearchHit {
                        id,
                        method: method.to_owned(),
                        host: host.to_owned(),
                        path: path.to_owned(),
                        query: qstr.to_owned(),
                        status_code,
                        section,
                        preview,
                        highlight,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            // Regex or sub-3-char search: scan metadata columns first and only fetch payloads
            // by primary key when metadata does not match, capping total scanned payload bytes.
            let mut meta_stmt = conn
                .prepare_cached(
                    "SELECT id, method, host, path, query, status_code, tags, note \
                     FROM history \
                     ORDER BY id DESC \
                     LIMIT 5000",
                )
                .map_err(map_query_sqlite_err)?;
            let mut payload_stmt = conn
                .prepare_cached(
                    "SELECT COALESCE(request_search_text, ''), \
                            COALESCE(response_search_text, '') \
                     FROM history_payloads \
                     WHERE history_id = ?1",
                )
                .map_err(map_query_sqlite_err)?;
            let mut rows = meta_stmt.query([]).map_err(map_query_sqlite_err)?;
            let mut scanned_payload_bytes = 0usize;
            while let Some(row) = rows.next().map_err(map_query_sqlite_err)? {
                check_cancelled(Some(cancel))?;
                let id: i64 = row.get(0)?;
                let method = row.get_ref(1)?.as_str().unwrap_or("");
                let host = row.get_ref(2)?.as_str().unwrap_or("");
                let path = row.get_ref(3)?.as_str().unwrap_or("");
                let qstr = row.get_ref(4)?.as_str().unwrap_or("");
                let status_code = u16::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
                let tags = row.get_ref(6)?.as_str().unwrap_or("");
                let note = row.get_ref(7)?.as_str().unwrap_or("");

                meta_line.clear();
                if qstr.is_empty() {
                    let _ = write!(meta_line, "{method} {host}{path} {status_code} {tags} {note}");
                } else {
                    let _ = write!(
                        meta_line,
                        "{method} {host}{path}?{qstr} {status_code} {tags} {note}"
                    );
                }
                if let Some((_, preview, highlight)) =
                    crate::search::extract_first_snippet(&meta_line, matcher)
                {
                    hits.push(HistorySearchHit {
                        id,
                        method: method.to_owned(),
                        host: host.to_owned(),
                        path: path.to_owned(),
                        query: qstr.to_owned(),
                        status_code,
                        section: HistorySearchSection::Meta,
                        preview,
                        highlight,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                    continue;
                }

                if scanned_payload_bytes >= MAX_FALLBACK_PAYLOAD_SCAN_BYTES {
                    continue;
                }
                let payload_res = payload_stmt
                    .query_row(params![id], |p_row| {
                        let req_text = p_row.get_ref(0)?.as_str().unwrap_or("");
                        let resp_text = p_row.get_ref(1)?.as_str().unwrap_or("");
                        let bytes = req_text.len().saturating_add(resp_text.len());
                        let hit = crate::search::extract_first_snippet(req_text, matcher)
                            .map(|(_, p, hl)| (HistorySearchSection::Request, p, hl))
                            .or_else(|| {
                                crate::search::extract_first_snippet(resp_text, matcher)
                                    .map(|(_, p, hl)| (HistorySearchSection::Response, p, hl))
                            });
                        Ok((bytes, hit))
                    })
                    .optional()
                    .map_err(map_query_sqlite_err)?;
                let Some((bytes, matched)) = payload_res else {
                    continue;
                };
                scanned_payload_bytes = scanned_payload_bytes.saturating_add(bytes);
                if let Some((section, preview, highlight)) = matched {
                    hits.push(HistorySearchHit {
                        id,
                        method: method.to_owned(),
                        host: host.to_owned(),
                        path: path.to_owned(),
                        query: qstr.to_owned(),
                        status_code,
                        section,
                        preview,
                        highlight,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                }
            }
        }

        check_cancelled(Some(cancel))?;
        Ok(hits)
    }

    /// Deletes a single history row by `id`.
    pub fn delete(&self, id: i64) -> Result<(), StorageError> {
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        {
            let mut del_h = tx.prepare_cached("DELETE FROM history WHERE id = ?1")?;
            del_h.execute(params![id])?;
            let mut del_p = tx.prepare_cached("DELETE FROM history_payloads WHERE history_id = ?1")?;
            del_p.execute(params![id])?;
            let mut del_mf = tx.prepare_cached("DELETE FROM history_meta_fts WHERE rowid = ?1")?;
            del_mf.execute(params![id])?;
            let mut del_f = tx.prepare_cached("DELETE FROM history_fts WHERE rowid = ?1")?;
            del_f.execute(params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Removes all rows from the history table.
    pub fn clear(&self) -> Result<(), StorageError> {
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM history", [])?;
        tx.execute("DELETE FROM history_payloads", [])?;
        tx.execute(
            "INSERT INTO history_meta_fts(history_meta_fts) VALUES('delete-all')",
            [],
        )?;
        tx.execute("INSERT INTO history_fts(history_fts) VALUES('delete-all')", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Returns the total number of stored history rows.
    pub fn count(&self) -> Result<usize, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached("SELECT COUNT(*) FROM history")?;
        let n: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Replaces the deduplicated tags for history row `id`. Returns `Ok(true)` if the row existed.
    pub fn update_tags(&self, id: i64, tags: &[String]) -> Result<bool, StorageError> {
        let normalized = normalize_tags(tags.to_vec());
        let encoded = encode_tags(&normalized);
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let changed = {
            let mut stmt = tx.prepare_cached("UPDATE history SET tags = ?1 WHERE id = ?2")?;
            stmt.execute(params![encoded, id])?
        };
        if changed > 0 {
            refresh_meta_fts_row(&tx, id)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Appends a single tag to history row `id` (deduplicated). Returns `Ok(true)` if the row existed.
    pub fn add_tag(&self, id: i64, tag: &str) -> Result<bool, StorageError> {
        let trimmed = tag.trim();
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let existing: Option<String> = {
            let mut sel = tx.prepare_cached("SELECT tags FROM history WHERE id = ?1")?;
            sel.query_row(params![id], |row| row.get(0)).optional()?
        };
        let Some(raw) = existing else {
            return Ok(false);
        };
        if trimmed.is_empty() {
            return Ok(true);
        }
        let mut tags = decode_tags(&raw);
        if tags.iter().any(|existing_tag| existing_tag == trimmed) {
            return Ok(true);
        }
        tags.push(trimmed.to_owned());
        let normalized = normalize_tags(tags);
        let encoded = encode_tags(&normalized);
        {
            let mut upd = tx.prepare_cached("UPDATE history SET tags = ?1 WHERE id = ?2")?;
            upd.execute(params![encoded, id])?;
        }
        refresh_meta_fts_row(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Updates the free-form note attached to history row `id`. Returns `Ok(true)` if the row existed.
    pub fn update_note(&self, id: i64, note: &str) -> Result<bool, StorageError> {
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let changed = {
            let mut stmt = tx.prepare_cached("UPDATE history SET note = ?1 WHERE id = ?2")?;
            stmt.execute(params![note, id])?
        };
        if changed > 0 {
            refresh_meta_fts_row(&tx, id)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Atomically appends `text` to the free-form note attached to history row `id`, joining with
    /// `sep` when an existing note is non-empty. Returns `Ok(true)` if the row existed.
    pub fn append_note(&self, id: i64, text: &str, sep: &str) -> Result<bool, StorageError> {
        let piece = text.trim();
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let existing: Option<String> = {
            let mut stmt = tx.prepare_cached("SELECT note FROM history WHERE id = ?1")?;
            stmt.query_row(params![id], |row| row.get(0)).optional()?
        };
        let Some(existing) = existing else {
            tx.commit()?;
            return Ok(false);
        };
        if piece.is_empty() {
            tx.commit()?;
            return Ok(true);
        }
        let next = if existing.trim().is_empty() {
            piece.to_owned()
        } else {
            format!("{existing}{sep}{piece}")
        };
        {
            let mut stmt = tx.prepare_cached("UPDATE history SET note = ?1 WHERE id = ?2")?;
            stmt.execute(params![next, id])?;
        }
        refresh_meta_fts_row(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }
}

fn map_query_sqlite_err(err: rusqlite::Error) -> StorageError {
    if matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.code == rusqlite::ErrorCode::OperationInterrupted
    ) {
        StorageError::Cancelled
    } else {
        StorageError::Sqlite(err)
    }
}

const DISTINCT_PORTS_LOOSE_SCAN_CTE: &str = "WITH RECURSIVE distinct_ports(p) AS (\
    SELECT MIN(port) FROM history \
    UNION ALL \
    SELECT (SELECT MIN(port) FROM history WHERE port > p) FROM distinct_ports WHERE p IS NOT NULL\
) SELECT p FROM distinct_ports WHERE p IS NOT NULL AND CAST(p AS TEXT) LIKE";

fn is_valid_host_fragment(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
}

fn is_valid_port_prefix_or_empty(s: &str) -> bool {
    if s.is_empty() || s == "0" {
        return true;
    }
    if !(1..=5).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) || s.starts_with('0') {
        return false;
    }
    s.len() < 5 || s.parse::<u16>().is_ok()
}

fn escape_like_prefix(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 1);
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn build_history_where(filter: &HistoryFilter) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    let mut push_param = |value: Value| -> usize {
        values.push(value);
        values.len()
    };

    let search = filter.search.trim();
    if !search.is_empty() {
        let can_match_status = search.bytes().all(|b| b.is_ascii_digit());
        if search.chars().count() >= 3 && !search.contains('\0') {
            // Fast FTS5 trigram index lookup (O(matches) instead of full-table scan).
            let meta_fts_query = build_meta_fts5_trigram_query(search, can_match_status);
            let meta_idx = push_param(Value::Text(meta_fts_query));
            let mut union_branches = vec![format!(
                "SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{meta_idx}"
            )];

            if filter.search_payload {
                let payload_fts_query = build_payload_fts5_trigram_query(search);
                let payload_idx = push_param(Value::Text(payload_fts_query));
                union_branches.push(format!(
                    "SELECT rowid FROM history_fts WHERE history_fts MATCH ?{payload_idx}"
                ));
            }

            // Only attach a `host:port` branch when `search` can actually match `host:port`
            // outside of `host` alone (URLs, HTTP headers, JSON pairs, and >5-digit numbers
            // skip this branch completely and stay on O(matches) FTS5!).
            if can_match_status {
                if search.len() == 5 {
                    if !search.starts_with('0')
                        && let Ok(exact_port) = search.parse::<u16>()
                    {
                        let p_idx = push_param(Value::Integer(i64::from(exact_port)));
                        union_branches
                            .push(format!("SELECT id FROM history WHERE port = ?{p_idx}"));
                    }
                } else if search.len() <= 4 {
                    let port_pat = escape_like_pattern(search);
                    let p_idx = push_param(Value::Text(port_pat));
                    union_branches.push(format!(
                        "SELECT id FROM history WHERE port IN ({DISTINCT_PORTS_LOOSE_SCAN_CTE} ?{p_idx} ESCAPE '\\')"
                    ));
                }
            } else if let Some((host_part, port_part)) = search.rsplit_once(':')
                && is_valid_host_fragment(host_part)
                && is_valid_port_prefix_or_empty(port_part)
            {
                let hp_pattern = escape_like_pattern(&search.to_lowercase());
                let hp_idx = push_param(Value::Text(hp_pattern));
                if host_part.chars().count() >= 3 {
                    let host_fts = build_host_fts5_trigram_query(host_part);
                    let hf_idx = push_param(Value::Text(host_fts));
                    union_branches.push(format!(
                        "SELECT id FROM history \
                         WHERE id IN (SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx}) \
                           AND (host || ':' || port) LIKE ?{hp_idx} ESCAPE '\\'"
                    ));
                } else if !port_part.is_empty() {
                    let port_prefix = escape_like_prefix(port_part);
                    let pp_idx = push_param(Value::Text(port_prefix));
                    union_branches.push(format!(
                        "SELECT id FROM history \
                         WHERE port IN ({DISTINCT_PORTS_LOOSE_SCAN_CTE} ?{pp_idx} ESCAPE '\\') \
                           AND (host || ':' || port) LIKE ?{hp_idx} ESCAPE '\\'"
                    ));
                } else {
                    union_branches.push(format!(
                        "SELECT id FROM history WHERE (host || ':' || port) LIKE ?{hp_idx} ESCAPE '\\'"
                    ));
                }
            }

            clauses.push(format!("id IN ({})", union_branches.join(" UNION ")));
        } else {
            // Sub-3-character search: fall back to LIKE (trigram requires >= 3 characters).
            let pattern = escape_like_pattern(&search.to_lowercase());
            let idx = push_param(Value::Text(pattern));
            let status_clause = if can_match_status {
                format!(" OR CAST(status_code AS TEXT) LIKE ?{idx} ESCAPE '\\'")
            } else {
                String::new()
            };
            let host_port_clause = if can_match_status || search.contains(':') {
                format!(" OR (host || ':' || port) LIKE ?{idx} ESCAPE '\\'")
            } else {
                String::new()
            };
            if filter.search_payload {
                clauses.push(format!(
                    "(host LIKE ?{idx} ESCAPE '\\'\
                      {host_port_clause} \
                      OR path LIKE ?{idx} ESCAPE '\\' \
                      OR query LIKE ?{idx} ESCAPE '\\' \
                      OR method LIKE ?{idx} ESCAPE '\\' \
                      OR tags LIKE ?{idx} ESCAPE '\\' \
                      OR note LIKE ?{idx} ESCAPE '\\'\
                      {status_clause} \
                      OR EXISTS (SELECT 1 FROM history_payloads p \
                                 WHERE p.history_id = history.id \
                                   AND (p.request_search_text LIKE ?{idx} ESCAPE '\\' \
                                        OR p.response_search_text LIKE ?{idx} ESCAPE '\\')))"
                ));
            } else {
                clauses.push(format!(
                    "(host LIKE ?{idx} ESCAPE '\\'\
                      {host_port_clause} \
                      OR path LIKE ?{idx} ESCAPE '\\' \
                      OR query LIKE ?{idx} ESCAPE '\\' \
                      OR method LIKE ?{idx} ESCAPE '\\' \
                      OR tags LIKE ?{idx} ESCAPE '\\' \
                      OR note LIKE ?{idx} ESCAPE '\\'\
                      {status_clause})"
                ));
            }
        }
    }

    if filter.hide_static {
        clauses.push("is_static = 0".to_owned());
    }

    if let Some(method) = filter
        .method
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        let idx = push_param(Value::Text(method.to_ascii_uppercase()));
        clauses.push(format!("method = ?{idx} COLLATE NOCASE"));
    }

    if let Some(host) = filter
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if let Some((host_part, port_part)) = host.rsplit_once(':') {
            let pattern = escape_like_pattern(&host.to_lowercase());
            let like_idx = push_param(Value::Text(pattern));
            if host_part.chars().count() >= 3 && !host_part.contains('\0') {
                // Any row matching `host LIKE '%A:B%'` or `(host || ':' || port) LIKE '%A:B%'`
                // must have `host` containing `A`; narrow via FTS5 first.
                let hf_idx = push_param(Value::Text(build_host_fts5_trigram_query(host_part)));
                clauses.push(format!(
                    "id IN (SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx}) \
                     AND (host LIKE ?{like_idx} ESCAPE '\\' OR (host || ':' || port) LIKE ?{like_idx} ESCAPE '\\')"
                ));
            } else if host_part.is_empty()
                && !port_part.is_empty()
                && is_valid_port_prefix_or_empty(port_part)
            {
                let pp_idx = push_param(Value::Text(escape_like_prefix(port_part)));
                clauses.push(format!(
                    "id IN (\
                        SELECT id FROM history \
                        WHERE port IN ({DISTINCT_PORTS_LOOSE_SCAN_CTE} ?{pp_idx} ESCAPE '\\') \
                          AND (host || ':' || port) LIKE ?{like_idx} ESCAPE '\\'\
                    )"
                ));
            } else {
                clauses.push(format!(
                    "(host LIKE ?{like_idx} ESCAPE '\\' OR (host || ':' || port) LIKE ?{like_idx} ESCAPE '\\')"
                ));
            }
        } else {
            let all_digits = host.bytes().all(|b| b.is_ascii_digit());
            if host.chars().count() >= 3 && !host.contains('\0') {
                let hf_idx = push_param(Value::Text(build_host_fts5_trigram_query(host)));
                if all_digits && host.len() <= 5 {
                    if host.len() == 5 {
                        if !host.starts_with('0')
                            && let Ok(exact_port) = host.parse::<u16>()
                        {
                            let p_idx = push_param(Value::Integer(i64::from(exact_port)));
                            clauses.push(format!(
                                "id IN (\
                                    SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx} \
                                    UNION \
                                    SELECT id FROM history WHERE port = ?{p_idx}\
                                )"
                            ));
                        } else {
                            clauses.push(format!(
                                "id IN (SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx})"
                            ));
                        }
                    } else {
                        let p_idx = push_param(Value::Text(escape_like_pattern(host)));
                        clauses.push(format!(
                            "id IN (\
                                SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx} \
                                UNION \
                                SELECT id FROM history WHERE port IN ({DISTINCT_PORTS_LOOSE_SCAN_CTE} ?{p_idx} ESCAPE '\\')\
                            )"
                        ));
                    }
                } else {
                    // Non-numeric host without `:` can only match `host` (never `port` or `:`).
                    clauses.push(format!(
                        "id IN (SELECT rowid FROM history_meta_fts WHERE history_meta_fts MATCH ?{hf_idx})"
                    ));
                }
            } else {
                // Sub-3-char host filter: use covering index `idx_history_host_nocase` via `id IN`
                // and skip `(host || ':' || port)` when `host` is non-numeric.
                let pattern = escape_like_pattern(&host.to_lowercase());
                let idx = push_param(Value::Text(pattern));
                if all_digits {
                    clauses.push(format!(
                        "id IN (\
                            SELECT id FROM history WHERE host LIKE ?{idx} ESCAPE '\\' \
                            UNION \
                            SELECT id FROM history WHERE port IN ({DISTINCT_PORTS_LOOSE_SCAN_CTE} ?{idx} ESCAPE '\\')\
                        )"
                    ));
                } else {
                    clauses.push(format!(
                        "id IN (SELECT id FROM history WHERE host LIKE ?{idx} ESCAPE '\\')"
                    ));
                }
            }
        }
    }

    if let Some(class) = filter.status_class {
        let lo = i64::from(class) * 100;
        let hi = lo + 99;
        let lo_idx = push_param(Value::Integer(lo));
        let hi_idx = push_param(Value::Integer(hi));
        clauses.push(format!("status_code BETWEEN ?{lo_idx} AND ?{hi_idx}"));
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    (where_sql, values)
}

fn escape_fts5_phrase(input: &str) -> String {
    input.to_lowercase().replace('"', "\"\"")
}

fn build_meta_fts5_trigram_query(search: &str, include_status: bool) -> String {
    let escaped = escape_fts5_phrase(search);
    if include_status {
        format!("\"{escaped}\"")
    } else {
        format!("{{host path query method tags note}} : \"{escaped}\"")
    }
}

fn build_payload_fts5_trigram_query(search: &str) -> String {
    let escaped = escape_fts5_phrase(search);
    format!("{{request_search_text response_search_text}} : \"{escaped}\"")
}

fn build_host_fts5_trigram_query(host: &str) -> String {
    let escaped = escape_fts5_phrase(host);
    format!("{{host}} : \"{escaped}\"")
}

struct MetaFtsRowData {
    host: String,
    path: String,
    query: String,
    method: String,
    tags: String,
    note: String,
    status_code: i64,
}

/// Refreshes only the lightweight `history_meta_fts` row (~100 bytes) on tag/note updates,
/// avoiding reading or re-tokenizing up to 4 MiB of immutable payload trigrams in `history_fts`.
fn refresh_meta_fts_row(tx: &Connection, id: i64) -> Result<(), StorageError> {
    let row_data: Option<MetaFtsRowData> = {
        let mut sel = tx.prepare_cached(
            "SELECT host, path, query, method, tags, note, status_code \
             FROM history \
             WHERE id = ?1",
        )?;
        sel.query_row(params![id], |r| {
            Ok(MetaFtsRowData {
                host: r.get(0)?,
                path: r.get(1)?,
                query: r.get(2)?,
                method: r.get(3)?,
                tags: r.get(4)?,
                note: r.get(5)?,
                status_code: r.get(6)?,
            })
        })
        .optional()?
    };
    {
        let mut del = tx.prepare_cached("DELETE FROM history_meta_fts WHERE rowid = ?1")?;
        del.execute(params![id])?;
    }
    if let Some(d) = row_data {
        let status_text = d.status_code.to_string();
        let mut ins = tx.prepare_cached(INSERT_META_FTS_SQL)?;
        ins.execute(params![
            id,
            d.host,
            d.path,
            d.query,
            d.method,
            d.tags,
            d.note,
            status_text,
        ])?;
    }
    Ok(())
}

struct PreparedEntry {
    timestamp_ms: i64,
    scheme: String,
    host: String,
    port: u16,
    method: String,
    path: String,
    query: String,
    status_code: u16,
    response_len: usize,
    mime_type: String,
    duration_ms: u64,
    tls: bool,
    edited: bool,
    truncated: bool,
    tags: Vec<String>,
    tags_serialized: String,
    note: String,
    is_static: bool,
    request_raw: Vec<u8>,
    response_raw: Vec<u8>,
    response_content_encoding: Option<String>,
    request_search_text: String,
    response_search_text: String,
}

impl PreparedEntry {
    fn into_summary(self, id: i64) -> HistorySummary {
        HistorySummary {
            id,
            timestamp_ms: self.timestamp_ms,
            scheme: self.scheme,
            host: self.host,
            port: self.port,
            method: self.method,
            path: self.path,
            query: self.query,
            status_code: self.status_code,
            response_len: self.response_len,
            mime_type: self.mime_type,
            duration_ms: self.duration_ms,
            tls: self.tls,
            edited: self.edited,
            truncated: self.truncated,
            tags: self.tags,
            note: self.note,
        }
    }
}

fn prepare_entry(entry: NewHistoryEntry) -> PreparedEntry {
    let (request_raw, req_truncated) = truncate_raw(entry.request_raw);
    let (response_raw, resp_truncated) = truncate_raw(entry.response_raw);
    let truncated = entry.truncated || req_truncated || resp_truncated;
    let response_len = response_raw.len();

    let request_search_text = build_request_search_text(&request_raw);
    let response_search_text = build_response_search_text(
        &response_raw,
        &entry.mime_type,
        entry.response_content_encoding.as_deref(),
    );
    let tags = normalize_tags(entry.tags);
    let tags_serialized = encode_tags(&tags);
    let note = entry.note.trim().to_string();
    let is_static = is_static_asset_path(&entry.path);

    PreparedEntry {
        timestamp_ms: entry.timestamp_ms,
        scheme: entry.scheme,
        host: entry.host,
        port: entry.port,
        method: entry.method,
        path: entry.path,
        query: entry.query,
        status_code: entry.status_code,
        response_len,
        mime_type: entry.mime_type,
        duration_ms: entry.duration_ms,
        tls: entry.tls,
        edited: entry.edited,
        truncated,
        tags,
        tags_serialized,
        note,
        is_static,
        request_raw,
        response_raw,
        response_content_encoding: entry.response_content_encoding,
        request_search_text,
        response_search_text,
    }
}

#[inline]
fn format_u16_stack(mut v: u16, buf: &mut [u8; 5]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).expect("ASCII digits")
}

fn execute_prepared_insert(
    conn: &Connection,
    meta_stmt: &mut rusqlite::CachedStatement<'_>,
    payload_stmt: &mut rusqlite::CachedStatement<'_>,
    meta_fts_stmt: &mut rusqlite::CachedStatement<'_>,
    payload_fts_stmt: &mut rusqlite::CachedStatement<'_>,
    entry: &PreparedEntry,
) -> Result<i64, StorageError> {
    let response_len_i64 = i64::try_from(entry.response_len).unwrap_or(i64::MAX);
    let duration_ms_i64 = i64::try_from(entry.duration_ms).unwrap_or(i64::MAX);
    let mut status_buf = [0u8; 5];
    let status_text = format_u16_stack(entry.status_code, &mut status_buf);

    meta_stmt.execute(params![
        entry.timestamp_ms,
        &entry.scheme,
        &entry.host,
        i64::from(entry.port),
        &entry.method,
        &entry.path,
        &entry.query,
        i64::from(entry.status_code),
        response_len_i64,
        &entry.mime_type,
        duration_ms_i64,
        entry.tls,
        entry.edited,
        entry.truncated,
        &entry.tags_serialized,
        &entry.note,
        i64::from(entry.is_static),
    ])?;
    let id = conn.last_insert_rowid();

    payload_stmt.execute(params![
        id,
        &entry.request_raw,
        &entry.response_raw,
        &entry.response_content_encoding,
        &entry.request_search_text,
        &entry.response_search_text,
    ])?;

    meta_fts_stmt.execute(params![
        id,
        &entry.host,
        &entry.path,
        &entry.query,
        &entry.method,
        &entry.tags_serialized,
        &entry.note,
        &status_text,
    ])?;

    if !entry.request_search_text.is_empty() || !entry.response_search_text.is_empty() {
        payload_fts_stmt.execute(params![
            id,
            &entry.request_search_text,
            &entry.response_search_text,
        ])?;
    }

    Ok(id)
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), StorageError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(StorageError::Cancelled);
    }
    Ok(())
}

fn truncate_raw(mut raw: Vec<u8>) -> (Vec<u8>, bool) {
    if raw.len() > MAX_CAPTURE_BODY_BYTES {
        raw.truncate(MAX_CAPTURE_BODY_BYTES);
        (raw, true)
    } else {
        (raw, false)
    }
}

fn migrate_history_schema(conn: &mut Connection) -> Result<(), StorageError> {
    let cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(history)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let has_legacy_inline_payloads = cols.iter().any(|c| c == "request_raw");
    if has_legacy_inline_payloads {
        let has_tags = cols.iter().any(|c| c == "tags");
        let has_note = cols.iter().any(|c| c == "note");
        let tx = conn.transaction()?;
        if !has_tags {
            tx.execute("ALTER TABLE history ADD COLUMN tags TEXT NOT NULL DEFAULT ''", [])?;
        }
        if !has_note {
            tx.execute("ALTER TABLE history ADD COLUMN note TEXT NOT NULL DEFAULT ''", [])?;
        }
        tx.execute_batch(
            "CREATE TABLE history_v2 (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_ms INTEGER NOT NULL,
                scheme TEXT NOT NULL,
                host TEXT NOT NULL,
                port INTEGER NOT NULL,
                method TEXT NOT NULL,
                path TEXT NOT NULL,
                query TEXT NOT NULL,
                status_code INTEGER NOT NULL,
                response_len INTEGER NOT NULL,
                mime_type TEXT NOT NULL,
                duration_ms INTEGER NOT NULL,
                tls INTEGER NOT NULL,
                edited INTEGER NOT NULL,
                truncated INTEGER NOT NULL,
                tags TEXT NOT NULL DEFAULT '',
                note TEXT NOT NULL DEFAULT '',
                is_static INTEGER NOT NULL DEFAULT 0
            );",
        )?;

        {
            let mut sel = tx.prepare(
                "SELECT id, timestamp_ms, scheme, host, port, method, path, query, status_code,
                        response_len, mime_type, duration_ms, tls, edited, truncated,
                        tags, note,
                        request_raw, response_raw, response_content_encoding,
                        request_search_text, response_search_text
                 FROM history ORDER BY id ASC",
            )?;
            let mut ins_meta = tx.prepare(
                "INSERT INTO history_v2 (
                    id, timestamp_ms, scheme, host, port, method, path, query, status_code,
                    response_len, mime_type, duration_ms, tls, edited, truncated,
                    tags, note, is_static
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                    ?10, ?11, ?12, ?13, ?14, ?15,
                    ?16, ?17, ?18
                )",
            )?;
            let mut ins_payload = tx.prepare(
                "INSERT OR REPLACE INTO history_payloads (
                    history_id, request_raw, response_raw, response_content_encoding,
                    request_search_text, response_search_text
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut ins_meta_fts = tx.prepare(INSERT_META_FTS_SQL)?;
            let mut ins_payload_fts = tx.prepare(INSERT_PAYLOAD_FTS_SQL)?;

            let mut rows = sel.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let timestamp_ms: i64 = r.get(1)?;
                let scheme: String = r.get(2)?;
                let host: String = r.get(3)?;
                let port: i64 = r.get(4)?;
                let method: String = r.get(5)?;
                let path: String = r.get(6)?;
                let query: String = r.get(7)?;
                let status_code: i64 = r.get(8)?;
                let response_len: i64 = r.get(9)?;
                let mime_type: String = r.get(10)?;
                let duration_ms: i64 = r.get(11)?;
                let tls: i64 = r.get(12)?;
                let edited: i64 = r.get(13)?;
                let truncated: i64 = r.get(14)?;
                let tags: String = r.get(15)?;
                let note: String = r.get(16)?;
                let request_raw: Vec<u8> = r.get(17)?;
                let response_raw: Vec<u8> = r.get(18)?;
                let response_ce: Option<String> = r.get(19)?;
                let req_search: String = r.get(20)?;
                let resp_search: String = r.get(21)?;
                let is_static = i64::from(is_static_asset_path(&path));
                let status_text = status_code.to_string();

                ins_meta.execute(params![
                    id,
                    timestamp_ms,
                    scheme,
                    host,
                    port,
                    method,
                    path,
                    query,
                    status_code,
                    response_len,
                    mime_type,
                    duration_ms,
                    tls,
                    edited,
                    truncated,
                    tags,
                    note,
                    is_static,
                ])?;
                ins_payload.execute(params![
                    id,
                    request_raw,
                    response_raw,
                    response_ce,
                    req_search,
                    resp_search,
                ])?;
                ins_meta_fts.execute(params![
                    id,
                    host,
                    path,
                    query,
                    method,
                    tags,
                    note,
                    status_text,
                ])?;
                if !req_search.is_empty() || !resp_search.is_empty() {
                    ins_payload_fts.execute(params![id, req_search, resp_search])?;
                }
            }
        }

        tx.execute_batch(
            "DROP TABLE history; ALTER TABLE history_v2 RENAME TO history; PRAGMA user_version = 2;",
        )?;
        tx.commit()?;
        return Ok(());
    }

    if !cols.iter().any(|c| c == "tags") {
        conn.execute("ALTER TABLE history ADD COLUMN tags TEXT NOT NULL DEFAULT ''", [])?;
    }
    if !cols.iter().any(|c| c == "note") {
        conn.execute("ALTER TABLE history ADD COLUMN note TEXT NOT NULL DEFAULT ''", [])?;
    }
    if !cols.iter().any(|c| c == "is_static") {
        conn.execute(
            "ALTER TABLE history ADD COLUMN is_static INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        let tx = conn.transaction()?;
        let paths: Vec<(i64, String)> = {
            let mut sel = tx.prepare("SELECT id, path FROM history")?;
            let rows = sel.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        {
            let mut upd = tx.prepare("UPDATE history SET is_static = ?1 WHERE id = ?2")?;
            for (id, path) in paths {
                if is_static_asset_path(&path) {
                    upd.execute(params![1i64, id])?;
                }
            }
        }
        tx.commit()?;
    }

    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if user_version < 2 {
        let has_rows = conn.query_row("SELECT EXISTS(SELECT 1 FROM history)", [], |r| {
            r.get::<_, i64>(0)
        })? != 0;
        let tx = conn.transaction()?;
        if has_rows {
            tx.execute(
                "INSERT INTO history_meta_fts(history_meta_fts) VALUES('delete-all')",
                [],
            )?;
            let mut sel = tx.prepare(
                "SELECT id, host, path, query, method, tags, note, status_code \
                 FROM history ORDER BY id ASC",
            )?;
            let mut ins_meta_fts = tx.prepare(INSERT_META_FTS_SQL)?;
            let mut rows = sel.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let host: String = r.get(1)?;
                let path: String = r.get(2)?;
                let query: String = r.get(3)?;
                let method: String = r.get(4)?;
                let tags: String = r.get(5)?;
                let note: String = r.get(6)?;
                let status_code: i64 = r.get(7)?;
                let status_text = status_code.to_string();
                ins_meta_fts.execute(params![
                    id,
                    host,
                    path,
                    query,
                    method,
                    tags,
                    note,
                    status_text,
                ])?;
            }
        }
        tx.execute_batch("PRAGMA user_version = 2;")?;
        tx.commit()?;
    }

    // Schema v3: split inline `ws_messages.payload` blobs into `ws_message_payloads` so
    // `query_ws_messages` scans compact metadata pages instead of multi-KB/MB payloads.
    let ws_cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(ws_messages)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if ws_cols.iter().any(|c| c == "payload") {
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE ws_messages_v3 (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                connection_id INTEGER NOT NULL,
                timestamp_ms INTEGER NOT NULL,
                direction INTEGER NOT NULL,
                opcode INTEGER NOT NULL,
                payload_len INTEGER NOT NULL,
                preview TEXT NOT NULL DEFAULT '',
                edited INTEGER NOT NULL DEFAULT 0,
                dropped INTEGER NOT NULL DEFAULT 0,
                truncated INTEGER NOT NULL DEFAULT 0,
                note TEXT NOT NULL DEFAULT ''
            );
            INSERT OR REPLACE INTO ws_message_payloads (message_id, payload)
                SELECT id, payload FROM ws_messages;
            INSERT INTO ws_messages_v3 (
                id, connection_id, timestamp_ms, direction, opcode, payload_len,
                preview, edited, dropped, truncated, note
            )
                SELECT id, connection_id, timestamp_ms, direction, opcode, payload_len,
                       preview, edited, dropped, truncated, note
                FROM ws_messages;
            DROP TABLE ws_messages;
            ALTER TABLE ws_messages_v3 RENAME TO ws_messages;
            PRAGMA user_version = 3;",
        )?;
        tx.commit()?;
    } else {
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if ver < 3 {
            conn.execute_batch("PRAGMA user_version = 3;")?;
        }
    }
    Ok(())
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn encode_tags(tags: &[String]) -> String {
    if tags.is_empty() {
        String::new()
    } else {
        serde_json::to_string(tags).unwrap_or_default()
    }
}

fn decode_tags(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[')
        && let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return parsed;
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn row_to_summary(row: &Row<'_>) -> rusqlite::Result<HistorySummary> {
    let port_i64: i64 = row.get(4)?;
    let status_i64: i64 = row.get(8)?;
    let response_len_i64: i64 = row.get(9)?;
    let duration_ms_i64: i64 = row.get(11)?;
    let tags = decode_tags(row.get_ref(15)?.as_str().unwrap_or(""));
    let note: String = row.get(16)?;

    Ok(HistorySummary {
        id: row.get(0)?,
        timestamp_ms: row.get(1)?,
        scheme: row.get(2)?,
        host: row.get(3)?,
        port: u16::try_from(port_i64).unwrap_or(0),
        method: row.get(5)?,
        path: row.get(6)?,
        query: row.get(7)?,
        status_code: u16::try_from(status_i64).unwrap_or(0),
        response_len: usize::try_from(response_len_i64).unwrap_or(0),
        mime_type: row.get(10)?,
        duration_ms: u64::try_from(duration_ms_i64).unwrap_or(0),
        tls: row.get(12)?,
        edited: row.get(13)?,
        truncated: row.get(14)?,
        tags,
        note,
    })
}

fn escape_like_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('%');
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn is_text_like_mime(mime_type: &str) -> bool {
    let base = mime_type.split(';').next().unwrap_or("").trim();
    (base.len() >= 5 && base.as_bytes()[..5].eq_ignore_ascii_case(b"text/"))
        || base.eq_ignore_ascii_case("application/json")
        || base.eq_ignore_ascii_case("application/xml")
        || base.eq_ignore_ascii_case("application/javascript")
        || base.eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

fn has_non_identity_encoding(content_encoding: Option<&str>) -> bool {
    content_encoding.is_some_and(|raw| {
        raw.split(',')
            .map(str::trim)
            .any(|enc| !enc.is_empty() && !enc.eq_ignore_ascii_case("identity"))
    })
}

fn is_static_asset_path(path: &str) -> bool {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = clean.as_bytes();
    STATIC_ASSET_EXTENSIONS.iter().any(|ext| {
        bytes.len() >= ext.len()
            && bytes[bytes.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

fn extract_header_value<'a>(head: &'a [u8], header_name: &str) -> Option<Cow<'a, str>> {
    let target = header_name.as_bytes();
    for raw_line in head.split(|&b| b == b'\n').skip(1) {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = line[..colon].trim_ascii();
        if name.eq_ignore_ascii_case(target) {
            let value = line[colon + 1..].trim_ascii();
            return Some(String::from_utf8_lossy(value));
        }
    }
    None
}

fn push_utf8_lossy_into(out: &mut String, mut bytes: &[u8]) {
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => {
                out.push_str(valid);
                return;
            }
            Err(err) => {
                let (valid, after) = bytes.split_at(err.valid_up_to());
                if !valid.is_empty() {
                    out.push_str(std::str::from_utf8(valid).expect("valid_up_to prefix"));
                }
                out.push('\u{FFFD}');
                match err.error_len() {
                    Some(len) => bytes = &after[len..],
                    None => return,
                }
            }
        }
    }
}

fn append_capped_text(out: &mut String, bytes: &[u8]) {
    let capped = &bytes[..bytes.len().min(MAX_SEARCH_DECOMPRESS_BYTES)];
    if !out.is_empty() {
        out.push('\n');
    }
    push_utf8_lossy_into(out, capped);
}

fn build_request_search_text(request_raw: &[u8]) -> String {
    let (head, body) = split_head_and_body(request_raw).unwrap_or((&[], request_raw));
    let content_type = extract_header_value(head, "content-type");
    let include_body = !body.is_empty()
        && match content_type.as_deref() {
            Some(ct) => is_text_like_mime(ct),
            None => !crate::search::looks_binary(body),
        };
    let extra = if include_body {
        1 + body.len().min(MAX_SEARCH_DECOMPRESS_BYTES)
    } else {
        0
    };
    let mut out = String::with_capacity(head.len() + extra);
    push_utf8_lossy_into(&mut out, head);
    if include_body {
        append_capped_text(&mut out, body);
    }
    out
}

fn build_response_search_text(
    response_raw: &[u8],
    mime_type: &str,
    content_encoding: Option<&str>,
) -> String {
    let (head, body) = split_head_and_body(response_raw).unwrap_or((&[], response_raw));
    if !body.is_empty() && is_text_like_mime(mime_type) {
        if has_non_identity_encoding(content_encoding) {
            if let Some(decompressed) =
                decompress_body_prefix(body, content_encoding, MAX_SEARCH_DECOMPRESS_BYTES)
            {
                let mut out = String::with_capacity(head.len() + 1 + decompressed.len());
                push_utf8_lossy_into(&mut out, head);
                append_capped_text(&mut out, &decompressed);
                return out;
            }
        } else {
            let capped_len = body.len().min(MAX_SEARCH_DECOMPRESS_BYTES);
            let mut out = String::with_capacity(head.len() + 1 + capped_len);
            push_utf8_lossy_into(&mut out, head);
            append_capped_text(&mut out, body);
            return out;
        }
    }
    let mut out = String::with_capacity(head.len());
    push_utf8_lossy_into(&mut out, head);
    out
}

/// Input payload for recording a captured WebSocket upgrade connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWsConnection {
    pub history_id: Option<i64>,
    pub timestamp_ms: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: String,
    pub tls: bool,
    pub request_head: Vec<u8>,
    pub response_head: Vec<u8>,
}

/// Persisted metadata and handshake headers for a captured WebSocket connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsConnectionRecord {
    pub id: i64,
    pub history_id: Option<i64>,
    pub timestamp_ms: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: String,
    pub tls: bool,
    pub request_head: Vec<u8>,
    pub response_head: Vec<u8>,
    pub closed_at_ms: Option<i64>,
}

/// Input payload for recording a single captured WebSocket message/frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWsMessage {
    pub connection_id: i64,
    pub timestamp_ms: i64,
    pub direction: WsDirection,
    pub opcode: WsOpcode,
    pub payload: Vec<u8>,
    pub edited: bool,
    pub dropped: bool,
    pub truncated: bool,
    pub note: String,
}

/// Lightweight metadata row returned by [`HistoryStore::query_ws_messages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsMessageSummary {
    pub id: i64,
    pub connection_id: i64,
    pub timestamp_ms: i64,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub direction: WsDirection,
    pub opcode: WsOpcode,
    pub payload_len: usize,
    pub preview: String,
    pub edited: bool,
    pub dropped: bool,
    pub truncated: bool,
    pub note: String,
}

/// Full persisted WebSocket message payload plus parent connection handshake metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsMessageDetail {
    pub summary: WsMessageSummary,
    pub payload: Vec<u8>,
    pub connection: WsConnectionRecord,
}

/// Filter criteria for [`HistoryStore::query_ws_messages`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WsMessageFilter {
    pub search: String,
    pub direction: Option<WsDirection>,
    pub connection_id: Option<i64>,
    pub limit: Option<usize>,
}

fn build_ws_preview(opcode: WsOpcode, payload: &[u8]) -> String {
    if opcode == WsOpcode::Binary {
        let prefix = &payload[..payload.len().min(32)];
        let mut out = String::with_capacity(24 + prefix.len() * 3);
        let _ = write!(out, "[Binary {}B]", payload.len());
        if !prefix.is_empty() {
            out.push(' ');
            for (i, b) in prefix.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                let _ = write!(out, "{b:02x}");
            }
        }
        if payload.len() > 32 {
            out.push('…');
        }
        out
    } else if opcode == WsOpcode::Close {
        let (code, reason) = crate::ws_wire::parse_close_payload(payload);
        match (code, reason.is_empty()) {
            (Some(c), false) => format!("Close {c}: {reason}"),
            (Some(c), true) => format!("Close {c}"),
            (None, _) => "Close".to_owned(),
        }
    } else {
        let sample = &payload[..payload.len().min(512)];
        let text = String::from_utf8_lossy(sample);
        let mut out = String::with_capacity(sample.len().min(164));
        let mut prev_ws = false;
        let mut count = 0usize;
        for ch in text.chars() {
            let mapped = if ch == '\r' || ch == '\n' || ch == '\t' {
                ' '
            } else {
                ch
            };
            if mapped == ' ' {
                if prev_ws || out.is_empty() {
                    continue;
                }
                prev_ws = true;
            } else {
                prev_ws = false;
            }
            if count >= 160 {
                out.push('…');
                break;
            }
            out.push(mapped);
            count += 1;
        }
        out
    }
}

fn build_ws_search_text(opcode: WsOpcode, payload: &[u8]) -> String {
    if opcode == WsOpcode::Binary {
        let sample = &payload[..payload.len().min(1024)];
        if std::str::from_utf8(sample).is_ok() {
            String::from_utf8_lossy(&payload[..payload.len().min(MAX_SEARCH_DECOMPRESS_BYTES)])
                .into_owned()
        } else {
            String::new()
        }
    } else {
        String::from_utf8_lossy(&payload[..payload.len().min(MAX_SEARCH_DECOMPRESS_BYTES)])
            .into_owned()
    }
}

struct PreparedWsMessage {
    connection_id: i64,
    timestamp_ms: i64,
    direction: WsDirection,
    opcode: WsOpcode,
    payload: Vec<u8>,
    payload_len: usize,
    preview: String,
    search_text: String,
    edited: bool,
    dropped: bool,
    truncated: bool,
    note: String,
}

fn prepare_ws_message(mut entry: NewWsMessage) -> PreparedWsMessage {
    let payload_len = entry.payload.len();
    let truncated = entry.truncated || payload_len > MAX_CAPTURE_BODY_BYTES;
    if payload_len > MAX_CAPTURE_BODY_BYTES {
        entry.payload.truncate(MAX_CAPTURE_BODY_BYTES);
    }
    let preview = build_ws_preview(entry.opcode, &entry.payload);
    let search_text = build_ws_search_text(entry.opcode, &entry.payload);
    PreparedWsMessage {
        connection_id: entry.connection_id,
        timestamp_ms: entry.timestamp_ms,
        direction: entry.direction,
        opcode: entry.opcode,
        payload: entry.payload,
        payload_len,
        preview,
        search_text,
        edited: entry.edited,
        dropped: entry.dropped,
        truncated,
        note: entry.note,
    }
}

impl HistoryStore {
    /// Inserts a new WebSocket connection handshake record and returns its connection ID.
    pub fn insert_ws_connection(&self, entry: NewWsConnection) -> Result<i64, StorageError> {
        let conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO ws_connections (
                history_id, timestamp_ms, scheme, host, port, path, query, tls,
                request_head, response_head
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        stmt.execute(params![
            entry.history_id,
            entry.timestamp_ms,
            entry.scheme,
            entry.host,
            i64::from(entry.port),
            entry.path,
            entry.query,
            i64::from(entry.tls),
            entry.request_head,
            entry.response_head,
        ])?;
        Ok(conn.last_insert_rowid())
    }

    /// Marks an existing WebSocket connection record as closed.
    pub fn mark_ws_connection_closed(
        &self,
        connection_id: i64,
        closed_at_ms: i64,
    ) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt =
            conn.prepare_cached("UPDATE ws_connections SET closed_at_ms = ?1 WHERE id = ?2")?;
        stmt.execute(params![closed_at_ms, connection_id])?;
        Ok(())
    }

    /// Inserts a single captured WebSocket frame/message and updates the FTS5 index,
    /// running preview/UTF-8 preprocessing before acquiring the write lock.
    pub fn insert_ws_message(
        &self,
        entry: NewWsMessage,
    ) -> Result<WsMessageSummary, StorageError> {
        let mut summaries = self.insert_ws_message_batch(vec![entry])?;
        Ok(summaries.pop().expect("single insert produces one summary"))
    }

    /// Inserts a batch of captured WebSocket frames/messages inside a single SQLite transaction
    /// using cached prepared statements and per-batch connection metadata lookup caching.
    pub fn insert_ws_message_batch(
        &self,
        entries: Vec<NewWsMessage>,
    ) -> Result<Vec<WsMessageSummary>, StorageError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let prepared: Vec<PreparedWsMessage> =
            entries.into_iter().map(prepare_ws_message).collect();
        let mut summaries = Vec::with_capacity(prepared.len());

        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        {
            let mut conn_meta_stmt = tx.prepare_cached(
                "SELECT scheme, host, port, path FROM ws_connections WHERE id = ?1",
            )?;
            let mut msg_stmt = tx.prepare_cached(
                "INSERT INTO ws_messages (
                    connection_id, timestamp_ms, direction, opcode, payload_len,
                    preview, edited, dropped, truncated, note
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            let mut payload_stmt = tx.prepare_cached(
                "INSERT INTO ws_message_payloads (message_id, payload) VALUES (?1, ?2)",
            )?;
            let mut fts_stmt = tx.prepare_cached(
                "INSERT INTO ws_messages_fts (rowid, host, path, payload_text, note)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;

            let mut conn_cache: HashMap<i64, (String, String, u16, String)> = HashMap::new();
            for item in prepared {
                let (scheme, host, port, path) = match conn_cache.get(&item.connection_id) {
                    Some(cached) => cached.clone(),
                    None => {
                        let meta = conn_meta_stmt
                            .query_row(params![item.connection_id], |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, i64>(2)?.clamp(0, i64::from(u16::MAX)) as u16,
                                    row.get::<_, String>(3)?,
                                ))
                            })
                            .optional()?
                            .unwrap_or_else(|| {
                                ("ws".to_owned(), String::new(), 0, "/".to_owned())
                            });
                        conn_cache.insert(item.connection_id, meta.clone());
                        meta
                    }
                };

                msg_stmt.execute(params![
                    item.connection_id,
                    item.timestamp_ms,
                    item.direction.as_i64(),
                    i64::from(item.opcode.to_u8()),
                    item.payload_len as i64,
                    item.preview,
                    i64::from(item.edited),
                    i64::from(item.dropped),
                    i64::from(item.truncated),
                    item.note,
                ])?;
                let id = tx.last_insert_rowid();

                payload_stmt.execute(params![id, item.payload])?;
                fts_stmt.execute(params![id, host, path, item.search_text, item.note])?;

                summaries.push(WsMessageSummary {
                    id,
                    connection_id: item.connection_id,
                    timestamp_ms: item.timestamp_ms,
                    scheme,
                    host,
                    port,
                    path,
                    direction: item.direction,
                    opcode: item.opcode,
                    payload_len: item.payload_len,
                    preview: item.preview,
                    edited: item.edited,
                    dropped: item.dropped,
                    truncated: item.truncated,
                    note: item.note,
                });
            }
        }
        tx.commit()?;
        Ok(summaries)
    }

    /// Queries WebSocket message summaries newest-first matching `filter`.
    pub fn query_ws_messages(
        &self,
        filter: &WsMessageFilter,
    ) -> Result<Vec<WsMessageSummary>, StorageError> {
        self.query_ws_messages_cancellable(filter, None)
    }

    /// Queries WebSocket message summaries newest-first matching `filter`, aborting early with
    /// [`StorageError::Cancelled`] when `cancel` is set to `true` (including mid-scan inside
    /// SQLite via `progress_handler`).
    pub fn query_ws_messages_cancellable(
        &self,
        filter: &WsMessageFilter,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<WsMessageSummary>, StorageError> {
        check_cancelled(cancel)?;
        let limit = filter.limit.unwrap_or(5_000).min(50_000) as i64;
        let search = filter.search.trim();

        let mut sql = String::from(
            "SELECT m.id, m.connection_id, m.timestamp_ms, c.scheme, c.host, c.port, c.path,
                    m.direction, m.opcode, m.payload_len, m.preview, m.edited, m.dropped,
                    m.truncated, m.note
             FROM ws_messages m
             JOIN ws_connections c ON c.id = m.connection_id",
        );
        let mut conds: Vec<String> = Vec::new();
        let mut args: Vec<Value> = Vec::new();

        if let Some(dir) = filter.direction {
            conds.push("m.direction = ?".to_owned());
            args.push(Value::Integer(dir.as_i64()));
        }
        if let Some(cid) = filter.connection_id {
            conds.push("m.connection_id = ?".to_owned());
            args.push(Value::Integer(cid));
        }
        if !search.is_empty() {
            if search.chars().count() >= 3 && !search.contains('\0') {
                let escaped = escape_fts5_phrase(search);
                conds.push(
                    "m.id IN (SELECT rowid FROM ws_messages_fts WHERE ws_messages_fts MATCH ?)"
                        .to_owned(),
                );
                args.push(Value::Text(format!("\"{escaped}\"")));
            } else {
                let like_pat = escape_like_pattern(&search.to_lowercase());
                conds.push(
                    "(LOWER(c.host) LIKE ? ESCAPE '\\' OR LOWER(c.path) LIKE ? ESCAPE '\\' OR LOWER(m.preview) LIKE ? ESCAPE '\\' OR LOWER(m.note) LIKE ? ESCAPE '\\')".to_owned(),
                );
                args.push(Value::Text(like_pat.clone()));
                args.push(Value::Text(like_pat.clone()));
                args.push(Value::Text(like_pat.clone()));
                args.push(Value::Text(like_pat));
            }
        }
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY m.id DESC LIMIT ?");
        args.push(Value::Integer(limit));

        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(cancel)?;
        let _progress_guard = QueryProgressGuard::install(&conn, cancel);

        let mut stmt = conn.prepare_cached(&sql).map_err(map_query_sqlite_err)?;
        let mut rows = stmt
            .query(params_from_iter(args.iter()))
            .map_err(map_query_sqlite_err)?;
        let mut out = Vec::with_capacity((limit as usize).min(1024));
        while let Some(row) = rows.next().map_err(map_query_sqlite_err)? {
            check_cancelled(cancel)?;
            out.push(WsMessageSummary {
                id: row.get(0)?,
                connection_id: row.get(1)?,
                timestamp_ms: row.get(2)?,
                scheme: row.get(3)?,
                host: row.get(4)?,
                port: row.get::<_, i64>(5)?.clamp(0, i64::from(u16::MAX)) as u16,
                path: row.get(6)?,
                direction: WsDirection::from_i64(row.get(7)?),
                opcode: WsOpcode::from_u8(row.get::<_, i64>(8)? as u8),
                payload_len: row.get::<_, i64>(9)?.max(0) as usize,
                preview: row.get(10)?,
                edited: row.get::<_, i64>(11)? != 0,
                dropped: row.get::<_, i64>(12)? != 0,
                truncated: row.get::<_, i64>(13)? != 0,
                note: row.get(14)?,
            });
        }
        check_cancelled(cancel)?;
        Ok(out)
    }

    /// Loads full payload and parent connection handshake for a single WebSocket message.
    pub fn load_ws_message_detail(&self, id: i64) -> Result<Option<WsMessageDetail>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(
            "SELECT m.id, m.connection_id, m.timestamp_ms, m.direction, m.opcode, p.payload,
                    m.payload_len, m.preview, m.edited, m.dropped, m.truncated, m.note,
                    c.history_id, c.timestamp_ms, c.scheme, c.host, c.port, c.path, c.query,
                    c.tls, c.request_head, c.response_head, c.closed_at_ms
             FROM ws_messages m
             JOIN ws_message_payloads p ON p.message_id = m.id
             JOIN ws_connections c ON c.id = m.connection_id
             WHERE m.id = ?1",
        )?;
        stmt.query_row(params![id], |row| {
            let scheme: String = row.get(14)?;
            let host: String = row.get(15)?;
            let port = row.get::<_, i64>(16)?.clamp(0, i64::from(u16::MAX)) as u16;
            let path: String = row.get(17)?;
            let connection_id: i64 = row.get(1)?;
            let summary = WsMessageSummary {
                id: row.get(0)?,
                connection_id,
                timestamp_ms: row.get(2)?,
                scheme: scheme.clone(),
                host: host.clone(),
                port,
                path: path.clone(),
                direction: WsDirection::from_i64(row.get(3)?),
                opcode: WsOpcode::from_u8(row.get::<_, i64>(4)? as u8),
                payload_len: row.get::<_, i64>(6)?.max(0) as usize,
                preview: row.get(7)?,
                edited: row.get::<_, i64>(8)? != 0,
                dropped: row.get::<_, i64>(9)? != 0,
                truncated: row.get::<_, i64>(10)? != 0,
                note: row.get(11)?,
            };
            let payload: Vec<u8> = row.get(5)?;
            let connection = WsConnectionRecord {
                id: connection_id,
                history_id: row.get(12)?,
                timestamp_ms: row.get(13)?,
                scheme,
                host,
                port,
                path,
                query: row.get(18)?,
                tls: row.get::<_, i64>(19)? != 0,
                request_head: row.get(20)?,
                response_head: row.get(21)?,
                closed_at_ms: row.get(22)?,
            };
            Ok(WsMessageDetail {
                summary,
                payload,
                connection,
            })
        })
        .optional()
        .map_err(StorageError::from)
    }

    /// Deletes WebSocket messages by IDs and prunes orphaned closed `ws_connections` rows.
    pub fn delete_ws_messages(&self, ids: &[i64]) -> Result<usize, StorageError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut del_msg = tx.prepare_cached("DELETE FROM ws_messages WHERE id = ?1")?;
            let mut del_payload =
                tx.prepare_cached("DELETE FROM ws_message_payloads WHERE message_id = ?1")?;
            let mut del_fts = tx.prepare_cached("DELETE FROM ws_messages_fts WHERE rowid = ?1")?;
            for &id in ids {
                let n = del_msg.execute(params![id])?;
                if n > 0 {
                    let _ = del_payload.execute(params![id]);
                    let _ = del_fts.execute(params![id]);
                    deleted += n;
                }
            }
            if deleted > 0 {
                let mut prune_conns = tx.prepare_cached(
                    "DELETE FROM ws_connections \
                     WHERE closed_at_ms IS NOT NULL \
                       AND NOT EXISTS (SELECT 1 FROM ws_messages WHERE connection_id = ws_connections.id)",
                )?;
                let _ = prune_conns.execute([]);
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Clears all recorded WebSocket connections and messages.
    pub fn clear_ws_messages(&self) -> Result<(), StorageError> {
        let mut conn = self
            .write_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "DELETE FROM ws_messages;
             DELETE FROM ws_message_payloads;
             DELETE FROM ws_connections;
             INSERT INTO ws_messages_fts(ws_messages_fts) VALUES('delete-all');",
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns total persisted WebSocket message count.
    pub fn ws_message_count(&self) -> Result<usize, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .map_err(|_| StorageError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached("SELECT COUNT(*) FROM ws_messages")?;
        let count: i64 = stmt.query_row([], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;

    use crate::http_wire::MAX_CAPTURE_BODY_BYTES;

    use super::*;

    #[test]
    fn ws_connection_and_messages_insert_query_fts_and_clear() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.flow")).expect("open");
        let conn_id = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1_700_000_000_000,
                scheme: "wss".to_owned(),
                host: "chat.example.com".to_owned(),
                port: 443,
                path: "/ws/room".to_owned(),
                query: "room=42".to_owned(),
                tls: true,
                request_head: b"GET /ws/room HTTP/1.1\r\nHost: chat.example.com".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols".to_vec(),
            })
            .expect("insert conn");

        let m1 = store
            .insert_ws_message(NewWsMessage {
                connection_id: conn_id,
                timestamp_ms: 1_700_000_000_100,
                direction: WsDirection::ClientToServer,
                opcode: WsOpcode::Text,
                payload: br#"{"op":"subscribe","channel":"alpha"}"#.to_vec(),
                edited: false,
                dropped: false,
                truncated: false,
                note: String::new(),
            })
            .expect("insert m1");
        let m2 = store
            .insert_ws_message(NewWsMessage {
                connection_id: conn_id,
                timestamp_ms: 1_700_000_000_200,
                direction: WsDirection::ServerToClient,
                opcode: WsOpcode::Text,
                payload: br#"{"op":"ack","status":"ok"}"#.to_vec(),
                edited: true,
                dropped: false,
                truncated: false,
                note: "tampered".to_owned(),
            })
            .expect("insert m2");

        assert_eq!(store.ws_message_count().expect("count"), 2);

        let all = store
            .query_ws_messages(&WsMessageFilter::default())
            .expect("query all");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, m2.id);
        assert_eq!(all[1].id, m1.id);

        let fts_hits = store
            .query_ws_messages(&WsMessageFilter {
                search: "subscribe".to_owned(),
                ..Default::default()
            })
            .expect("fts");
        assert_eq!(fts_hits.len(), 1);
        assert_eq!(fts_hits[0].id, m1.id);

        let s2c = store
            .query_ws_messages(&WsMessageFilter {
                direction: Some(WsDirection::ServerToClient),
                ..Default::default()
            })
            .expect("s2c");
        assert_eq!(s2c.len(), 1);
        assert_eq!(s2c[0].id, m2.id);

        let detail = store
            .load_ws_message_detail(m1.id)
            .expect("detail")
            .expect("present");
        assert_eq!(detail.connection.host, "chat.example.com");
        assert_eq!(detail.payload, br#"{"op":"subscribe","channel":"alpha"}"#);

        assert_eq!(store.delete_ws_messages(&[m1.id]).expect("delete"), 1);
        assert_eq!(store.ws_message_count().expect("count after del"), 1);

        store.clear_ws_messages().expect("clear");
        assert_eq!(store.ws_message_count().expect("count after clear"), 0);
    }

    #[test]
    fn ws_batch_insert_nul_like_escape_cancel_and_orphan_prune() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.flow")).expect("open");
        let open_conn = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1000,
                scheme: "wss".to_owned(),
                host: "live.example.com".to_owned(),
                port: 443,
                path: "/ws/live".to_owned(),
                query: String::new(),
                tls: true,
                request_head: b"GET /ws/live HTTP/1.1".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols".to_vec(),
            })
            .expect("open_conn");
        let closed_conn = store
            .insert_ws_connection(NewWsConnection {
                history_id: None,
                timestamp_ms: 1001,
                scheme: "ws".to_owned(),
                host: "closed.example.com".to_owned(),
                port: 80,
                path: "/ws/old".to_owned(),
                query: String::new(),
                tls: false,
                request_head: b"GET /ws/old HTTP/1.1".to_vec(),
                response_head: b"HTTP/1.1 101 Switching Protocols".to_vec(),
            })
            .expect("closed_conn");
        store
            .mark_ws_connection_closed(closed_conn, 2000)
            .expect("close conn");

        let batch = store
            .insert_ws_message_batch(vec![
                NewWsMessage {
                    connection_id: open_conn,
                    timestamp_ms: 1100,
                    direction: WsDirection::ClientToServer,
                    opcode: WsOpcode::Text,
                    payload: b"hello_world 100% literal".to_vec(),
                    edited: false,
                    dropped: false,
                    truncated: false,
                    note: String::new(),
                },
                NewWsMessage {
                    connection_id: closed_conn,
                    timestamp_ms: 1200,
                    direction: WsDirection::ServerToClient,
                    opcode: WsOpcode::Binary,
                    payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
                    edited: false,
                    dropped: false,
                    truncated: false,
                    note: String::new(),
                },
            ])
            .expect("batch insert");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].host, "live.example.com");
        assert_eq!(batch[1].host, "closed.example.com");
        assert_eq!(batch[1].preview, "[Binary 4B] de ad be ef");

        // Detail loads payload from split ws_message_payloads table.
        let det = store
            .load_ws_message_detail(batch[1].id)
            .expect("detail")
            .expect("present");
        assert_eq!(det.payload, vec![0xDE, 0xAD, 0xBE, 0xEF]);

        // FTS5 NUL guard: must not crash with SQLite FTS5 unterminated string error.
        let nul_res = store
            .query_ws_messages(&WsMessageFilter {
                search: "abc\0def".to_owned(),
                ..Default::default()
            })
            .expect("NUL query must not error");
        assert!(nul_res.is_empty());

        // Sub-3-char LIKE must escape `%` and `_` wildcards so `%` matches only literal `%`.
        let pct_hits = store
            .query_ws_messages(&WsMessageFilter {
                search: "%".to_owned(),
                ..Default::default()
            })
            .expect("percent query");
        assert_eq!(pct_hits.len(), 1);
        assert_eq!(pct_hits[0].id, batch[0].id);

        let underscore_hits = store
            .query_ws_messages(&WsMessageFilter {
                search: "_".to_owned(),
                ..Default::default()
            })
            .expect("underscore query");
        assert_eq!(underscore_hits.len(), 1);
        assert_eq!(underscore_hits[0].id, batch[0].id);

        // Cancellation returns StorageError::Cancelled immediately.
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            store.query_ws_messages_cancellable(&WsMessageFilter::default(), Some(&cancel)),
            Err(StorageError::Cancelled)
        ));

        // Deleting all messages of a closed connection prunes its orphaned ws_connections row,
        // while keeping open connections (closed_at_ms IS NULL).
        assert_eq!(store.delete_ws_messages(&[batch[1].id]).expect("del"), 1);
        {
            let conn = store.read_conn.lock().unwrap();
            let closed_exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM ws_connections WHERE id = ?1",
                    params![closed_conn],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(closed_exists, 0, "orphaned closed ws_connection must be pruned");
            let open_exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM ws_connections WHERE id = ?1",
                    params![open_conn],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open_exists, 1, "active ws_connection must remain");
        }
    }

    #[test]
    fn migrates_legacy_v2_inline_ws_messages_payload_to_split_table() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("legacy_v2.flow");
        {
            let conn = Connection::open(&db_path).expect("open raw sqlite");
            conn.execute_batch(
                "CREATE TABLE history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp_ms INTEGER NOT NULL,
                    scheme TEXT NOT NULL,
                    host TEXT NOT NULL,
                    port INTEGER NOT NULL,
                    method TEXT NOT NULL,
                    path TEXT NOT NULL,
                    query TEXT NOT NULL,
                    status_code INTEGER NOT NULL,
                    response_len INTEGER NOT NULL,
                    mime_type TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    tls INTEGER NOT NULL,
                    edited INTEGER NOT NULL,
                    truncated INTEGER NOT NULL,
                    tags TEXT NOT NULL DEFAULT '',
                    note TEXT NOT NULL DEFAULT '',
                    is_static INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE ws_connections (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    history_id INTEGER,
                    timestamp_ms INTEGER NOT NULL,
                    scheme TEXT NOT NULL,
                    host TEXT NOT NULL,
                    port INTEGER NOT NULL,
                    path TEXT NOT NULL,
                    query TEXT NOT NULL,
                    tls INTEGER NOT NULL,
                    request_head BLOB NOT NULL,
                    response_head BLOB NOT NULL,
                    closed_at_ms INTEGER
                );
                CREATE TABLE ws_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    connection_id INTEGER NOT NULL,
                    timestamp_ms INTEGER NOT NULL,
                    direction INTEGER NOT NULL,
                    opcode INTEGER NOT NULL,
                    payload BLOB NOT NULL,
                    payload_len INTEGER NOT NULL,
                    preview TEXT NOT NULL DEFAULT '',
                    edited INTEGER NOT NULL DEFAULT 0,
                    dropped INTEGER NOT NULL DEFAULT 0,
                    truncated INTEGER NOT NULL DEFAULT 0,
                    note TEXT NOT NULL DEFAULT ''
                );
                INSERT INTO ws_connections (id, timestamp_ms, scheme, host, port, path, query, tls, request_head, response_head)
                VALUES (1, 1000, 'wss', 'legacy.test', 443, '/ws', '', 1, X'474554', X'313031');
                INSERT INTO ws_messages (id, connection_id, timestamp_ms, direction, opcode, payload, payload_len, preview)
                VALUES (10, 1, 1001, 0, 1, X'68656C6C6F', 5, 'hello');
                PRAGMA user_version = 2;",
            )
            .expect("seed legacy v2");
        }

        let store = HistoryStore::open(&db_path).expect("migrate v2->v3");
        let rows = store
            .query_ws_messages(&WsMessageFilter::default())
            .expect("query migrated");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 10);
        assert_eq!(rows[0].host, "legacy.test");

        let detail = store
            .load_ws_message_detail(10)
            .expect("detail")
            .expect("present");
        assert_eq!(detail.payload, b"hello");
    }

    fn assert_send_sync<T: Send + Sync>() {}

    fn sample_entry(method: &str, path: &str, status_code: u16) -> NewHistoryEntry {
        NewHistoryEntry {
            timestamp_ms: 1_700_000_000_000,
            scheme: "https".to_string(),
            host: "api.example.com".to_string(),
            port: 443,
            method: method.to_string(),
            path: path.to_string(),
            query: "page=1".to_string(),
            status_code,
            mime_type: "application/json".to_string(),
            duration_ms: 42,
            tls: true,
            edited: false,
            truncated: false,
            tags: Vec::new(),
            note: String::new(),
            request_raw: format!(
                "{method} {path}?page=1 HTTP/1.1\r\nHost: api.example.com\r\n\r\n"
            )
            .into_bytes(),
            response_raw: format!(
                "HTTP/1.1 {status_code} OK\r\nContent-Type: application/json\r\n\r\n{{\"ok\":true}}"
            )
            .into_bytes(),
            response_content_encoding: None,
        }
    }

    fn gzip_bytes(input: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(input).expect("gzip write");
        encoder.finish().expect("gzip finish")
    }

    fn brotli_bytes(input: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = brotli::CompressorWriter::new(&mut out, 4096, 4, 20);
            encoder.write_all(input).expect("brotli write");
            encoder.flush().expect("brotli flush");
        }
        out
    }

    #[test]
    fn history_store_is_send_and_sync() {
        assert_send_sync::<HistoryStore>();
    }

    #[test]
    fn insert_persists_across_reopen_and_loads_detail_lazily() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("nested").join("history.db");

        let first_req = b"POST /v1/login HTTP/1.1\r\nHost: auth.example.com\r\nX-Custom: 1\r\n\r\n{\"u\":\"a\"}".to_vec();
        let first_resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"token\":\"xyz\"}".to_vec();
        let second_req = b"GET /v1/profile HTTP/1.1\r\nHost: api.example.com\r\n\r\n".to_vec();
        let second_resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nhello world".to_vec();

        let (id1, id2) = {
            let store = HistoryStore::open(&db_path).expect("open store");
            let mut e1 = sample_entry("POST", "/v1/login", 200);
            e1.host = "auth.example.com".to_string();
            e1.request_raw = first_req.clone();
            e1.response_raw = first_resp.clone();
            let s1 = store.insert(e1).expect("insert e1");

            let mut e2 = sample_entry("GET", "/v1/profile", 200);
            e2.timestamp_ms = 1_700_000_001_000;
            e2.mime_type = "text/plain".to_string();
            e2.edited = true;
            e2.request_raw = second_req.clone();
            e2.response_raw = second_resp.clone();
            let s2 = store.insert(e2).expect("insert e2");
            assert_eq!(store.count().expect("count"), 2);
            (s1.id, s2.id)
        };

        let reopened = HistoryStore::open(&db_path).expect("reopen store");
        let summaries = reopened
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query summaries");
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].id, id2);
        assert!(summaries[0].edited);
        assert_eq!(summaries[0].response_len, second_resp.len());
        assert_eq!(summaries[1].id, id1);
        assert_eq!(summaries[1].host, "auth.example.com");
        assert_eq!(summaries[1].method, "POST");
        assert_eq!(summaries[1].response_len, first_resp.len());

        let detail1 = reopened
            .get_detail(id1)
            .expect("get_detail")
            .expect("row exists");
        assert_eq!(detail1.summary, summaries[1]);
        assert_eq!(detail1.request_raw, first_req);
        assert_eq!(detail1.response_raw, first_resp);
        assert_eq!(detail1.response_content_encoding, None);

        let missing = reopened.get_detail(999_999).expect("get_detail missing");
        assert!(missing.is_none());
    }

    #[test]
    fn payload_search_matches_inside_gzip_and_brotli_json_responses() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let gz_json = br#"{"secret_token":"needle_987"}"#;
        let gz_body = gzip_bytes(gz_json);
        let mut gz_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nX-Trace: trace_gz_42\r\n\r\n".to_vec();
        gz_raw.extend_from_slice(&gz_body);

        let mut gz_entry = sample_entry("GET", "/v1/gz", 200);
        gz_entry.response_raw = gz_raw;
        gz_entry.response_content_encoding = Some("gzip".to_string());
        let gz_summary = store.insert(gz_entry).expect("insert gzip");

        let br_json = br#"{"secret_token":"brotli_needle_654"}"#;
        let br_body = brotli_bytes(br_json);
        let mut br_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Encoding: br\r\n\r\n".to_vec();
        br_raw.extend_from_slice(&br_body);

        let mut br_entry = sample_entry("GET", "/v1/br", 200);
        br_entry.response_raw = br_raw;
        br_entry.response_content_encoding = Some("br".to_string());
        let br_summary = store.insert(br_entry).expect("insert brotli");

        // Binary MIME type with gzipped payload should not be decompressed into search text.
        let mut bin_raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        bin_raw.extend_from_slice(&gzip_bytes(b"binary_hidden_needle"));
        let mut bin_entry = sample_entry("GET", "/v1/bin", 200);
        bin_entry.mime_type = "application/octet-stream".to_string();
        bin_entry.response_raw = bin_raw;
        bin_entry.response_content_encoding = Some("gzip".to_string());
        store.insert(bin_entry).expect("insert binary");

        // Matches gzip JSON payload when search_payload is true.
        let gz_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "NEEDLE_987".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query gz payload");
        assert_eq!(gz_hits.len(), 1);
        assert_eq!(gz_hits[0].id, gz_summary.id);

        // Does not match when search_payload is false.
        let gz_no_payload = store
            .query_summaries(
                &HistoryFilter {
                    search: "needle_987".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("query gz no payload");
        assert!(gz_no_payload.is_empty());

        // Matches response header when search_payload is true.
        let hdr_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "trace_gz_42".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query header");
        assert_eq!(hdr_hits.len(), 1);
        assert_eq!(hdr_hits[0].id, gz_summary.id);

        // Matches brotli JSON payload when search_payload is true.
        let br_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "brotli_needle_654".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query br payload");
        assert_eq!(br_hits.len(), 1);
        assert_eq!(br_hits[0].id, br_summary.id);

        // Binary MIME payload is skipped from decompression search index.
        let bin_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "binary_hidden_needle".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query bin payload");
        assert!(bin_hits.is_empty());
    }

    #[test]
    fn request_payload_query_and_search_decompress_cap() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let mut req_entry = sample_entry("POST", "/v1/submit", 201);
        req_entry.query = "tenant=acme_corp".to_string();
        req_entry.request_raw =
            b"POST /v1/submit?tenant=acme_corp HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nsecret_form=req_needle_77"
                .to_vec();
        let req_summary = store.insert(req_entry).expect("insert req entry");

        // Binary request body should not be indexed.
        let mut bin_req = sample_entry("POST", "/v1/upload", 201);
        bin_req.request_raw =
            b"POST /v1/upload HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: image/png\r\n\r\nbinary_req_needle"
                .to_vec();
        store.insert(bin_req).expect("insert bin req");

        // Large gzipped JSON exceeding MAX_SEARCH_DECOMPRESS_BYTES once decompressed.
        let mut large_payload = Vec::with_capacity(MAX_SEARCH_DECOMPRESS_BYTES + 128);
        large_payload.extend_from_slice(br#"{"head":"prefix_needle_ok","pad":""#);
        let pad_len = MAX_SEARCH_DECOMPRESS_BYTES.saturating_sub(large_payload.len()) + 32;
        large_payload.resize(large_payload.len() + pad_len, b'a');
        large_payload.extend_from_slice(br#"","tail":"suffix_beyond_cap"}"#);

        let mut large_raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\n\r\n"
                .to_vec();
        large_raw.extend_from_slice(&gzip_bytes(&large_payload));
        let mut large_entry = sample_entry("GET", "/v1/large", 200);
        large_entry.response_raw = large_raw;
        large_entry.response_content_encoding = Some("gzip".to_string());
        let large_summary = store.insert(large_entry).expect("insert large");

        let query_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "tenant=acme_corp".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("query url param");
        assert_eq!(query_hits.len(), 1);
        assert_eq!(query_hits[0].id, req_summary.id);

        let req_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "req_needle_77".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query req body");
        assert_eq!(req_hits.len(), 1);
        assert_eq!(req_hits[0].id, req_summary.id);

        let bin_req_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "binary_req_needle".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query bin req");
        assert!(bin_req_hits.is_empty());

        let prefix_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "prefix_needle_ok".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query prefix");
        assert_eq!(prefix_hits.len(), 1);
        assert_eq!(prefix_hits[0].id, large_summary.id);

        let suffix_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "suffix_beyond_cap".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query suffix");
        assert!(suffix_hits.is_empty());

        // Gzip expanding past 32 MiB (decompress_body's full cap) still indexes its first 2 MiB.
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder
            .write_all(br#"{"head":"prefix_33mib_ok","pad":""#)
            .expect("gz head");
        let chunk = vec![b'z'; 64 * 1024];
        for _ in 0..((33 * 1024 * 1024) / chunk.len()) {
            encoder.write_all(&chunk).expect("gz chunk");
        }
        encoder
            .write_all(br#"","tail":"suffix_33mib_skipped"}"#)
            .expect("gz tail");
        let bomb_gz = encoder.finish().expect("gz finish");

        let mut bomb_raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\n\r\n"
                .to_vec();
        bomb_raw.extend_from_slice(&bomb_gz);
        let mut bomb_entry = sample_entry("GET", "/v1/huge-gz", 200);
        bomb_entry.response_raw = bomb_raw;
        bomb_entry.response_content_encoding = Some("gzip".to_string());
        let bomb_summary = store.insert(bomb_entry).expect("insert huge gz");

        let bomb_prefix_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "prefix_33mib_ok".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query huge gz prefix");
        assert_eq!(bomb_prefix_hits.len(), 1);
        assert_eq!(bomb_prefix_hits[0].id, bomb_summary.id);

        let bomb_suffix_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "suffix_33mib_skipped".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query huge gz suffix");
        assert!(bomb_suffix_hits.is_empty());
    }

    #[test]
    fn search_escapes_like_wildcards_literally() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let mut wildcard_entry = sample_entry("GET", "/v1/100%_real\\path", 200);
        wildcard_entry.response_raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\ntoken_a%b\\c".to_vec();
        let kept = store.insert(wildcard_entry).expect("insert wildcard");

        let mut decoy_entry = sample_entry("GET", "/v1/1000XrealYpath", 200);
        decoy_entry.response_raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\ntokenXaXbYc".to_vec();
        store.insert(decoy_entry).expect("insert decoy");

        let path_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "100%_real\\".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("query escaped path");
        assert_eq!(path_hits.len(), 1);
        assert_eq!(path_hits[0].id, kept.id);

        let body_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "token_a%b\\c".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query escaped body");
        assert_eq!(body_hits.len(), 1);
        assert_eq!(body_hits[0].id, kept.id);
    }

    #[test]
    fn filter_by_method_status_class_static_assets_and_cancellation() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let post_404 = store
            .insert(sample_entry("POST", "/api/missing", 404))
            .expect("insert post 404");
        store
            .insert(sample_entry("POST", "/api/ok", 200))
            .expect("insert post 200");
        store
            .insert(sample_entry("GET", "/api/err", 401))
            .expect("insert get 401");
        store
            .insert(sample_entry("GET", "/assets/site.css", 200))
            .expect("insert css");
        store
            .insert(sample_entry("GET", "/assets/bundle.js", 200))
            .expect("insert js");
        store
            .insert(sample_entry("GET", "/assets/logo.png", 200))
            .expect("insert png");
        store
            .insert(sample_entry("GET", "/assets/font.woff2", 200))
            .expect("insert woff2");

        let post_hits = store
            .query_summaries(
                &HistoryFilter {
                    method: Some("POST".to_string()),
                    ..Default::default()
                },
                None,
            )
            .expect("query POST");
        assert_eq!(post_hits.len(), 2);
        assert!(post_hits[0].id > post_hits[1].id, "expected newest-first ordering");

        let four_xx = store
            .query_summaries(
                &HistoryFilter {
                    status_class: Some(4),
                    ..Default::default()
                },
                None,
            )
            .expect("query 4xx");
        assert_eq!(four_xx.len(), 2);

        let post_4xx = store
            .query_summaries(
                &HistoryFilter {
                    method: Some("post".to_string()),
                    status_class: Some(4),
                    ..Default::default()
                },
                None,
            )
            .expect("query POST 4xx");
        assert_eq!(post_4xx.len(), 1);
        assert_eq!(post_4xx[0].id, post_404.id);

        let non_static = store
            .query_summaries(
                &HistoryFilter {
                    hide_static: true,
                    ..Default::default()
                },
                None,
            )
            .expect("query hide_static");
        assert_eq!(non_static.len(), 3);
        assert!(non_static.iter().all(|s| s.path.starts_with("/api/")));

        let cancel = AtomicBool::new(true);
        let cancelled = store.query_summaries(&HistoryFilter::default(), Some(&cancel));
        assert!(matches!(cancelled, Err(StorageError::Cancelled)));
    }

    #[test]
    fn enforces_10mib_truncation_cap_and_clear_delete() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let mut big = sample_entry("GET", "/v1/huge", 200);
        big.request_raw = vec![b'r'; MAX_CAPTURE_BODY_BYTES + 128];
        big.response_raw = vec![b'x'; MAX_CAPTURE_BODY_BYTES + 2048];
        let big_summary = store.insert(big).expect("insert big");
        assert!(big_summary.truncated);
        assert_eq!(big_summary.response_len, MAX_CAPTURE_BODY_BYTES);

        let big_detail = store
            .get_detail(big_summary.id)
            .expect("get big detail")
            .expect("big exists");
        assert!(big_detail.summary.truncated);
        assert_eq!(big_detail.request_raw.len(), MAX_CAPTURE_BODY_BYTES);
        assert_eq!(big_detail.response_raw.len(), MAX_CAPTURE_BODY_BYTES);

        let small_summary = store
            .insert(sample_entry("GET", "/v1/small", 200))
            .expect("insert small");
        assert_eq!(store.count().expect("count before delete"), 2);

        store.delete(big_summary.id).expect("delete big");
        assert_eq!(store.count().expect("count after delete"), 1);
        assert!(
            store
                .get_detail(big_summary.id)
                .expect("get deleted")
                .is_none()
        );
        assert!(
            store
                .get_detail(small_summary.id)
                .expect("get remaining")
                .is_some()
        );

        store.clear().expect("clear");
        assert_eq!(store.count().expect("count after clear"), 0);
    }

    #[test]
    fn text_search_matches_status_code_and_non_utf8_unrelated_header_preserves_content_type() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let s404 = store
            .insert(sample_entry("GET", "/api/missing", 404))
            .expect("insert 404");
        let s401 = store
            .insert(sample_entry("GET", "/api/auth", 401))
            .expect("insert 401");
        store
            .insert(sample_entry("GET", "/api/ok", 200))
            .expect("insert 200");

        // Exact status code match via search box (search_payload = false).
        let hits_404 = store
            .query_summaries(
                &HistoryFilter {
                    search: "404".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("search 404");
        assert_eq!(hits_404.len(), 1);
        assert_eq!(hits_404[0].id, s404.id);

        // Partial status prefix matches 401 and 404.
        let hits_40 = store
            .query_summaries(
                &HistoryFilter {
                    search: "40".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("search 40");
        assert_eq!(hits_40.len(), 2);
        let ids: Vec<i64> = hits_40.iter().map(|s| s.id).collect();
        assert!(ids.contains(&s404.id));
        assert!(ids.contains(&s401.id));

        // Request with an unrelated non-UTF-8 header AND `Content-Type: image/png` must still
        // detect `image/png` and skip indexing binary payload bytes.
        let mut raw_req = b"POST /upload HTTP/1.1\r\nHost: api.example.com\r\nX-Raw: \xff\xfe\r\nContent-Type: image/png\r\n\r\n".to_vec();
        raw_req.extend_from_slice(b"hidden_png_needle");
        let mut bin_entry = sample_entry("POST", "/upload", 201);
        bin_entry.request_raw = raw_req;
        store.insert(bin_entry).expect("insert binary with non-utf8 header");

        let binary_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "hidden_png_needle".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("search binary needle");
        assert!(
            binary_hits.is_empty(),
            "binary request body must not be indexed when unrelated header is non-UTF-8"
        );
    }

    #[test]
    fn perf_10k_rows_insert_and_filter_queries() {
        use std::time::Instant;

        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open");

        let methods = ["GET", "POST", "PUT", "DELETE", "PATCH"];
        let statuses = [200u16, 201, 204, 301, 304, 400, 401, 404, 500, 503];
        let paths = [
            "/api/v1/users",
            "/api/v1/orders",
            "/api/v1/login",
            "/assets/app.js",
            "/assets/style.css",
            "/assets/logo.png",
        ];

        let mut batch = Vec::with_capacity(10_000);
        for i in 0..10_000usize {
            let method = methods[i % methods.len()];
            let status = statuses[i % statuses.len()];
            let path = paths[i % paths.len()];
            let mut e = sample_entry(method, path, status);
            e.timestamp_ms = 1_700_000_000_000 + i as i64;
            e.host = format!("svc-{}.example.com", i % 20);
            batch.push(e);
        }

        let t0 = Instant::now();
        let inserted = store.insert_batch(batch).expect("insert_batch 10k");
        let insert_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(inserted.len(), 10_000);
        assert_eq!(store.count().expect("count 10k"), 10_000);

        // Verify query planner uses our COLLATE NOCASE index for method filtering.
        {
            let conn = store.read_conn.lock().expect("lock read_conn");
            let mut stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT id FROM history WHERE method = 'POST' COLLATE NOCASE ORDER BY id DESC")
                .expect("explain");
            let plan: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .expect("query plan")
                .map(|r| r.expect("plan row"))
                .collect();
            let joined = plan.join(" | ");
            assert!(
                joined.contains("idx_history_method_nocase"),
                "expected method filter to use idx_history_method_nocase, got: {joined}"
            );
            assert!(
                !joined.contains("TEMP B-TREE"),
                "expected no TEMP B-TREE sort for method + ORDER BY id DESC, got: {joined}"
            );
        }

        let t_method = Instant::now();
        let post_rows = store
            .query_summaries(
                &HistoryFilter {
                    method: Some("POST".to_string()),
                    ..Default::default()
                },
                None,
            )
            .expect("method filter");
        let method_ms = t_method.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(post_rows.len(), 2_000);

        let t_status = Instant::now();
        let status_rows = store
            .query_summaries(
                &HistoryFilter {
                    status_class: Some(4),
                    ..Default::default()
                },
                None,
            )
            .expect("status filter");
        let status_ms = t_status.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(status_rows.len(), 3_000);

        let t_combo = Instant::now();
        let combo_rows = store
            .query_summaries(
                &HistoryFilter {
                    method: Some("post".to_string()),
                    status_class: Some(4),
                    hide_static: true,
                    ..Default::default()
                },
                None,
            )
            .expect("combo filter");
        let combo_ms = t_combo.elapsed().as_secs_f64() * 1000.0;
        assert!(!combo_rows.is_empty());
        assert!(combo_rows.iter().all(|r| r.method == "POST" && (400..500).contains(&r.status_code)));

        let t_search = Instant::now();
        let search_rows = store
            .query_summaries(
                &HistoryFilter {
                    search: "svc-7.example".to_string(),
                    ..Default::default()
                },
                None,
            )
            .expect("search filter");
        let search_ms = t_search.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(search_rows.len(), 500);

        let t_status_search = Instant::now();
        let status_search_rows = store
            .query_summaries(
                &HistoryFilter {
                    search: "404".to_string(),
                    ..Default::default()
                },
                None,
            )
            .expect("status text search");
        let status_search_ms = t_status_search.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(status_search_rows.len(), 1_000);

        // Shared CI runners (especially Windows VMs with Defender scanning temp SQLite files)
        // have higher disk/CPU jitter than local dev machines.
        let is_ci_or_win = std::env::var_os("CI").is_some() || cfg!(windows);
        let insert_cap_ms = if is_ci_or_win { 8_000.0 } else { 2_000.0 };
        let query_cap_ms = if is_ci_or_win { 250.0 } else { 50.0 };

        assert!(
            insert_ms < insert_cap_ms,
            "10k batch insert took {insert_ms:.2}ms (>= {insert_cap_ms}ms)"
        );
        assert!(
            method_ms < query_cap_ms,
            "method query took {method_ms:.2}ms (>= {query_cap_ms}ms)"
        );
        assert!(
            status_ms < query_cap_ms,
            "status query took {status_ms:.2}ms (>= {query_cap_ms}ms)"
        );
        assert!(
            combo_ms < query_cap_ms,
            "combo query took {combo_ms:.2}ms (>= {query_cap_ms}ms)"
        );
        assert!(
            search_ms < query_cap_ms,
            "search query took {search_ms:.2}ms (>= {query_cap_ms}ms)"
        );
        assert!(
            status_search_ms < query_cap_ms,
            "status_code search took {status_search_ms:.2}ms (>= {query_cap_ms}ms)"
        );
    }

    #[test]
    fn migrates_legacy_history_table_and_stores_tags_note() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy.db");

        // Create legacy schema without tags/note columns and insert a row
        {
            let conn = Connection::open(&db_path).expect("open raw sqlite");
            conn.execute_batch(
                "CREATE TABLE history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp_ms INTEGER NOT NULL,
                    scheme TEXT NOT NULL,
                    host TEXT NOT NULL,
                    port INTEGER NOT NULL,
                    method TEXT NOT NULL,
                    path TEXT NOT NULL,
                    query TEXT NOT NULL,
                    status_code INTEGER NOT NULL,
                    response_len INTEGER NOT NULL,
                    mime_type TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    tls INTEGER NOT NULL,
                    edited INTEGER NOT NULL,
                    truncated INTEGER NOT NULL,
                    request_raw BLOB NOT NULL,
                    response_raw BLOB NOT NULL,
                    response_content_encoding TEXT,
                    request_search_text TEXT NOT NULL,
                    response_search_text TEXT NOT NULL
                );
                INSERT INTO history VALUES (
                    1, 1700000000000, 'https', 'legacy.example', 443, 'GET', '/old', '', 200,
                    2, 'text/plain', 5, 1, 0, 0, X'474554', X'4F4B', NULL, '', ''
                );",
            )
            .expect("seed legacy db");
        }

        let store = HistoryStore::open(&db_path).expect("open migrated store");
        let mut tagged = sample_entry("POST", "/v1/keys", 200);
        tagged.tags = vec!["aws-key".to_string(), "aws-key".to_string(), "leak".to_string()];
        tagged.note = "found AKIA secret".to_string();
        let inserted = store.insert(tagged).expect("insert tagged");
        assert_eq!(inserted.tags, vec!["aws-key", "leak"]);
        assert_eq!(inserted.note, "found AKIA secret");

        let all = store
            .query_summaries(&HistoryFilter::default(), None)
            .expect("query all");
        assert_eq!(all.len(), 2);
        let legacy_row = all.iter().find(|r| r.id == 1).expect("legacy row");
        assert!(legacy_row.tags.is_empty());
        assert!(legacy_row.note.is_empty());

        let by_tag = store
            .query_summaries(
                &HistoryFilter {
                    search: "aws-key".to_string(),
                    ..Default::default()
                },
                None,
            )
            .expect("search tag");
        assert_eq!(by_tag.len(), 1);
        assert_eq!(by_tag[0].id, inserted.id);

        let by_note = store
            .query_summaries(
                &HistoryFilter {
                    search: "AKIA".to_string(),
                    ..Default::default()
                },
                None,
            )
            .expect("search note");
        assert_eq!(by_note.len(), 1);
        assert_eq!(by_note[0].id, inserted.id);
    }

    #[test]
    fn update_tags_add_tag_and_update_note_persist_and_deduplicate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.db")).expect("open store");
        let row = store
            .insert(sample_entry("GET", "/shiro", 200))
            .expect("insert");

        assert!(store.add_tag(row.id, "shiro").expect("add_tag 1"));
        assert!(store.add_tag(row.id, "shiro").expect("add_tag dup"));
        assert!(store.add_tag(row.id, "vuln").expect("add_tag 2"));
        let detail = store
            .get_detail(row.id)
            .expect("detail")
            .expect("exists");
        assert_eq!(detail.summary.tags, vec!["shiro", "vuln"]);

        assert!(
            store
                .update_tags(
                    row.id,
                    &[
                        "active".to_string(),
                        "active".to_string(),
                        "confirmed".to_string()
                    ]
                )
                .expect("update_tags")
        );
        assert!(
            store
                .update_note(row.id, "key=kPH+bIxk5D2deZiIxcaaaA==")
                .expect("update_note")
        );
        let detail2 = store
            .get_detail(row.id)
            .expect("detail2")
            .expect("exists2");
        assert_eq!(detail2.summary.tags, vec!["active", "confirmed"]);
        assert_eq!(detail2.summary.note, "key=kPH+bIxk5D2deZiIxcaaaA==");

        assert!(!store.add_tag(999_999, "x").expect("missing add_tag"));
        assert!(
            !store
                .update_tags(999_999, &["x".to_string()])
                .expect("missing update_tags")
        );
        assert!(
            !store
                .update_note(999_999, "note")
                .expect("missing update_note")
        );
    }

    #[test]
    fn read_connection_does_not_block_concurrent_writes_and_cancel_interrupts_query() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("wal_rw.db")).expect("open store");
        let _ = store
            .insert(sample_entry("GET", "/initial", 200))
            .expect("initial insert");

        // Holding `read_conn` lock must NOT stall a concurrent `insert` on `write_conn`.
        let _read_guard = store.read_conn.lock().expect("lock read_conn");
        let inserted = store
            .insert(sample_entry("POST", "/while-reading", 201))
            .expect("insert while read_conn held");
        assert_eq!(inserted.method, "POST");
        drop(_read_guard);

        assert_eq!(store.count().expect("count"), 2);

        // Pre-set cancel flag aborts immediately via progress_handler / check_cancelled.
        let cancel = AtomicBool::new(true);
        let res = store.query_summaries(
            &HistoryFilter {
                search: "zz".to_string(),
                search_payload: true,
                ..Default::default()
            },
            Some(&cancel),
        );
        assert!(matches!(res, Err(StorageError::Cancelled)));
    }

    /// Release-testable microbenchmark measuring `HistoryStore` (50k rows) and `PluginStorageManager`
    /// (10k `append_record` calls) throughput and query latency.
    ///
    /// Run in release mode with:
    /// `cargo test --release -p floatsuite-core bench_core_history_and_plugin_data_perf -- --nocapture`
    #[test]
    fn bench_core_history_and_plugin_data_perf() {
        use std::time::Instant;
        use crate::plugin_storage::{PluginSqlParams, PluginSqlValue, PluginStorageManager};

        let dir = TempDir::new().expect("tempdir");
        let history_path = dir.path().join("bench_history.flow");
        let store = HistoryStore::open(&history_path).expect("open bench history");

        const TOTAL_HISTORY_ROWS: usize = 50_000;
        const BATCH_SIZE: usize = 500;
        let methods = ["GET", "POST", "PUT", "DELETE", "PATCH"];
        let statuses = [200u16, 200, 201, 204, 302, 400, 401, 404, 500, 502];
        let paths = [
            "/api/v1/users",
            "/api/v1/orders",
            "/api/v1/auth/login",
            "/api/v2/graphql",
            "/static/app.bundle.js",
            "/assets/logo.png",
        ];

        let t_ins = Instant::now();
        let mut needle_id = 0i64;
        for chunk_start in (0..TOTAL_HISTORY_ROWS).step_by(BATCH_SIZE) {
            let chunk_end = (chunk_start + BATCH_SIZE).min(TOTAL_HISTORY_ROWS);
            let mut batch = Vec::with_capacity(chunk_end - chunk_start);
            for i in chunk_start..chunk_end {
                let method = methods[i % methods.len()];
                let status = statuses[i % statuses.len()];
                let path = paths[i % paths.len()];
                let mut e = sample_entry(method, path, status);
                e.timestamp_ms = 1_700_000_000_000 + i as i64;
                e.host = format!("svc-{}.example.com", i % 40);
                if i == 12_345 || i == 37_890 {
                    e.response_raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{{\"secret\":\"AKIA_BENCH_NEEDLE_{i}\",\"ok\":true}}"
                    )
                    .into_bytes();
                }
                batch.push(e);
            }
            let summaries = store.insert_batch(batch).expect("insert_batch");
            if chunk_start <= 12_345 && 12_345 < chunk_end {
                needle_id = summaries[12_345 - chunk_start].id;
            }
        }
        let hist_insert_ms = t_ins.elapsed().as_secs_f64() * 1000.0;
        let hist_rows_per_sec = TOTAL_HISTORY_ROWS as f64 / (hist_insert_ms / 1000.0);
        assert_eq!(store.count().expect("count 50k"), TOTAL_HISTORY_ROWS);

        let t_payload = Instant::now();
        let payload_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "AKIA_BENCH_NEEDLE".to_string(),
                    search_payload: true,
                    ..Default::default()
                },
                None,
            )
            .expect("fts5 payload search");
        let payload_search_ms = t_payload.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(payload_hits.len(), 2);

        let t_meta = Instant::now();
        let meta_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: "svc-17.example".to_string(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("fts5 metadata search");
        let meta_search_ms = t_meta.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(meta_hits.len(), TOTAL_HISTORY_ROWS / 40);

        let t_filter = Instant::now();
        let filtered_hits = store
            .query_summaries(
                &HistoryFilter {
                    method: Some("POST".to_string()),
                    status_class: Some(2),
                    hide_static: true,
                    ..Default::default()
                },
                None,
            )
            .expect("filtered hide_static query");
        let filter_ms = t_filter.elapsed().as_secs_f64() * 1000.0;
        assert!(!filtered_hits.is_empty());

        let t_detail = Instant::now();
        let detail = store
            .get_detail(needle_id)
            .expect("get_detail")
            .expect("needle detail exists");
        let detail_ms = t_detail.elapsed().as_secs_f64() * 1000.0;
        assert!(
            String::from_utf8_lossy(&detail.response_raw).contains("AKIA_BENCH_NEEDLE_12345")
        );

        // Per-plugin SQLite storage benchmark (1,000 inserts inside data/bench-plugin/bench.db)
        let pstore = PluginStorageManager::for_root(dir.path().join("data"));
        pstore
            .sqlite_exec(
                "bench-plugin",
                "bench.db",
                "CREATE TABLE findings (id INTEGER PRIMARY KEY, host TEXT, title TEXT)",
                &PluginSqlParams::default(),
            )
            .expect("create bench table");
        const TOTAL_RECORDS: usize = 1_000;
        let t_prec = Instant::now();
        pstore
            .sqlite_exec("bench-plugin", "bench.db", "BEGIN", &PluginSqlParams::default())
            .expect("begin");
        for i in 0..TOTAL_RECORDS {
            pstore
                .sqlite_exec(
                    "bench-plugin",
                    "bench.db",
                    "INSERT INTO findings (host, title) VALUES (?, ?)",
                    &PluginSqlParams::Positional(vec![
                        PluginSqlValue::Text(format!("host-{}.test", i % 50)),
                        PluginSqlValue::Text(format!("Finding #{i}")),
                    ]),
                )
                .expect("insert");
        }
        pstore
            .sqlite_exec("bench-plugin", "bench.db", "COMMIT", &PluginSqlParams::default())
            .expect("commit");
        let prec_ms = t_prec.elapsed().as_secs_f64() * 1000.0;
        let prec_per_sec = TOTAL_RECORDS as f64 / (prec_ms / 1000.0);
        let cnt = pstore
            .sqlite_query(
                "bench-plugin",
                "bench.db",
                "SELECT COUNT(*) AS c FROM findings",
                &PluginSqlParams::default(),
            )
            .expect("count");
        assert_eq!(cnt[0][0].1, PluginSqlValue::Integer(TOTAL_RECORDS as i64));

        println!(
            "[BENCH core] HistoryStore 50k batch insert: {hist_insert_ms:.2} ms ({hist_rows_per_sec:.0} rows/s) | \
             payload FTS5 search: {payload_search_ms:.2} ms (hits={}) | \
             meta FTS5 search: {meta_search_ms:.2} ms (hits={}) | \
             filtered hide_static: {filter_ms:.2} ms (hits={}) | \
             get_detail: {detail_ms:.3} ms",
            payload_hits.len(),
            meta_hits.len(),
            filtered_hits.len(),
        );
        println!(
            "[BENCH core] PluginStorageManager 10k sqlite_exec: {prec_ms:.2} ms ({prec_per_sec:.0} rec/s)"
        );
    }

    #[test]
    fn preserves_case_for_global_search_and_supports_host_limit_offset_and_count_filtered() {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(&dir.path().join("history.flow")).expect("open");

        let mut e1 = sample_entry("GET", "/v1/alpha", 200);
        e1.host = "auth.example.com".to_owned();
        e1.request_raw =
            b"GET /v1/alpha HTTP/1.1\r\nHost: auth.example.com\r\nAuthorization: Bearer TokABC\r\n\r\n"
                .to_vec();
        e1.response_raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: Sid=XYZ\r\n\r\n{\"Role\":\"Admin\"}"
                .to_vec();
        let s1 = store.insert(e1).expect("insert e1");

        let mut e2 = sample_entry("POST", "/v1/beta", 201);
        e2.host = "api.other.test".to_owned();
        e2.request_raw = b"POST /v1/beta HTTP/1.1\r\nHost: api.other.test\r\n\r\nbody=ok".to_vec();
        e2.response_raw = b"HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\n\r\nok".to_vec();
        let s2 = store.insert(e2).expect("insert e2");

        let mut e3 = sample_entry("GET", "/v1/gamma", 200);
        e3.host = "sub.auth.example.com".to_owned();
        let s3 = store.insert(e3).expect("insert e3");

        let cancel = AtomicBool::new(false);

        // 1) Case-sensitive global search matches original-case request/response headers & body
        let q_cs = crate::search::SearchQuery {
            pattern: "Authorization".to_owned(),
            case_sensitive: true,
            ..Default::default()
        };
        let m_cs = crate::search::CompiledMatcher::compile(&q_cs).unwrap();
        let cs_hits = store.search_global(&q_cs, &m_cs, 20, &cancel).unwrap();
        assert_eq!(cs_hits.len(), 1);
        assert_eq!(cs_hits[0].id, s1.id);
        assert_eq!(cs_hits[0].section, HistorySearchSection::Request);

        // Lowercase case-sensitive query does NOT match "Authorization"
        let q_cs_miss = crate::search::SearchQuery {
            pattern: "authorization".to_owned(),
            case_sensitive: true,
            ..Default::default()
        };
        let m_cs_miss = crate::search::CompiledMatcher::compile(&q_cs_miss).unwrap();
        assert!(
            store
                .search_global(&q_cs_miss, &m_cs_miss, 20, &cancel)
                .unwrap()
                .is_empty()
        );

        // Response body case-sensitive match
        let q_resp_cs = crate::search::SearchQuery {
            pattern: "Set-Cookie".to_owned(),
            case_sensitive: true,
            ..Default::default()
        };
        let m_resp_cs = crate::search::CompiledMatcher::compile(&q_resp_cs).unwrap();
        let resp_hits = store
            .search_global(&q_resp_cs, &m_resp_cs, 20, &cancel)
            .unwrap();
        assert_eq!(resp_hits.len(), 1);
        assert_eq!(resp_hits[0].section, HistorySearchSection::Response);

        // Fallback regex search matches metadata first AND payload when metadata misses
        let q_re = crate::search::SearchQuery {
            pattern: r"Tok[A-Z]{3}".to_owned(),
            case_sensitive: true,
            is_regex: true,
            ..Default::default()
        };
        let m_re = crate::search::CompiledMatcher::compile(&q_re).unwrap();
        let re_hits = store.search_global(&q_re, &m_re, 20, &cancel).unwrap();
        assert_eq!(re_hits.len(), 1);
        assert_eq!(re_hits[0].id, s1.id);
        assert_eq!(re_hits[0].section, HistorySearchSection::Request);

        // 2) Host filter + LIMIT/OFFSET + count_filtered
        let host_filter = HistoryFilter {
            host: Some("AUTH.example.com".to_owned()),
            ..Default::default()
        };
        assert_eq!(store.count_filtered(&host_filter, None).unwrap(), 2);
        let page1 = store
            .query_summaries_page(&host_filter, 1, 0, None)
            .unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(page1[0].id, s3.id);
        let page2 = store
            .query_summaries_page(&host_filter, 1, 1, None)
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].id, s1.id);
        assert_ne!(s2.id, page1[0].id);
    }

    #[test]
    fn optimized_where_avoids_full_table_scans_preserves_host_port_and_updates_meta_fts_only() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("opt_history.flow");
        let store = HistoryStore::open(&db_path).expect("open");

        let mut e1 = sample_entry("GET", "/v1/app", 404);
        e1.host = "api.example.com".to_owned();
        e1.port = 8443;
        e1.request_raw =
            b"GET /v1/app HTTP/1.1\r\nHost: api.example.com:8443\r\nX-Unique-Header: alpha-99\r\n\r\n{\"key\":\"val\"}"
                .to_vec();
        e1.response_raw =
            b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\r\n{\"payload_marker\":\"KEEP_IMMUTABLE_PAYLOAD\"}"
                .to_vec();
        let s1 = store.insert(e1).expect("insert e1");

        let mut e2 = sample_entry("POST", "/v1/target", 200);
        e2.host = "10.66.66.2".to_owned();
        e2.port = 32772;
        e2.tags = vec!["old-tag-xyz".to_owned()];
        let s2 = store.insert(e2).expect("insert e2");

        let mut e3 = sample_entry("GET", "/v1/sub", 200);
        e3.host = "sub.api.example.com".to_owned();
        e3.port = 404;
        let s3 = store.insert(e3).expect("insert e3");

        // Helper to inspect SQLite's query plan for `build_history_where`.
        let explain_filter = |filter: &HistoryFilter| -> String {
            let (where_sql, values) = build_history_where(filter);
            let sql = format!("EXPLAIN QUERY PLAN SELECT {SUMMARY_COLUMNS} FROM history{where_sql} ORDER BY id DESC");
            let conn = store.read_conn.lock().expect("lock read_conn");
            let mut stmt = conn.prepare(&sql).expect("prepare explain");
            let plan: Vec<String> = stmt
                .query_map(params_from_iter(values), |row| row.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("plan row"))
                .collect();
            plan.join(" | ")
        };
        let has_full_table_scan = |plan: &str| -> bool {
            plan.split(" | ")
                .any(|step| step == "SCAN history" || step.starts_with("SCAN history "))
        };

        // 1) Colon searches that cannot be `host:port` (headers, URLs, JSON) avoid full table scan.
        let header_filter = HistoryFilter {
            search: "X-Unique-Header: alpha-99".to_owned(),
            search_payload: true,
            ..Default::default()
        };
        let header_plan = explain_filter(&header_filter);
        assert!(
            !has_full_table_scan(&header_plan),
            "header search with ':' must not full-scan history: {header_plan}"
        );
        let header_hits = store.query_summaries(&header_filter, None).expect("header hits");
        assert_eq!(header_hits.len(), 1);
        assert_eq!(header_hits[0].id, s1.id);

        let url_plan = explain_filter(&HistoryFilter {
            search: "https://api.example.com/v1".to_owned(),
            ..Default::default()
        });
        assert!(
            !has_full_table_scan(&url_plan),
            "URL search with ':' must not full-scan history: {url_plan}"
        );

        // 2) Numeric search "404" matches BOTH status_code=404 (s1) AND port=404 (s3) without full scan.
        let f404 = HistoryFilter {
            search: "404".to_owned(),
            ..Default::default()
        };
        let p404 = explain_filter(&f404);
        assert!(
            !has_full_table_scan(&p404),
            "numeric search '404' must not full-scan history: {p404}"
        );
        let hits_404 = store.query_summaries(&f404, None).expect("hits 404");
        let ids_404: Vec<i64> = hits_404.iter().map(|r| r.id).collect();
        assert_eq!(ids_404, vec![s3.id, s1.id]);

        // 3) 5-digit port search & `host:port` search match accurately without full scan.
        let hits_32772 = store
            .query_summaries(
                &HistoryFilter {
                    search: "32772".to_owned(),
                    ..Default::default()
                },
                None,
            )
            .expect("hits 32772");
        assert_eq!(hits_32772.len(), 1);
        assert_eq!(hits_32772[0].id, s2.id);

        let hp_filter = HistoryFilter {
            search: "api.example.com:8443".to_owned(),
            ..Default::default()
        };
        let hp_plan = explain_filter(&hp_filter);
        assert!(
            !has_full_table_scan(&hp_plan),
            "host:port search must not full-scan history: {hp_plan}"
        );
        let hp_hits = store.query_summaries(&hp_filter, None).expect("hp hits");
        assert_eq!(hp_hits.len(), 1);
        assert_eq!(hp_hits[0].id, s1.id);

        let colon_port_hits = store
            .query_summaries(
                &HistoryFilter {
                    search: ":8443".to_owned(),
                    ..Default::default()
                },
                None,
            )
            .expect("colon port hits");
        assert_eq!(colon_port_hits.len(), 1);
        assert_eq!(colon_port_hits[0].id, s1.id);

        // 4) `filter.host` uses FTS index without full-table scan and preserves substring matching.
        let host_f = HistoryFilter {
            host: Some("api.example.com".to_owned()),
            ..Default::default()
        };
        let host_plan = explain_filter(&host_f);
        assert!(
            !has_full_table_scan(&host_plan),
            "filter.host must not full-scan history: {host_plan}"
        );
        let host_hits = store.query_summaries(&host_f, None).expect("host hits");
        assert_eq!(host_hits.len(), 2);

        // 5) `query_summaries_for_exact_host` hits `idx_history_host_nocase` with zero TEMP B-TREE.
        {
            let conn = store.read_conn.lock().expect("lock read_conn");
            let mut stmt = conn
                .prepare("EXPLAIN QUERY PLAN SELECT id FROM history WHERE host = 'api.example.com' COLLATE NOCASE ORDER BY id DESC")
                .expect("prepare exact host explain");
            let plan: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .expect("exact host explain")
                .map(|r| r.expect("row"))
                .collect();
            let joined = plan.join(" | ");
            assert!(joined.contains("idx_history_host_nocase"), "got: {joined}");
            assert!(!joined.contains("TEMP B-TREE"), "got: {joined}");
        }
        let exact_hits = store
            .query_summaries_for_exact_host("API.EXAMPLE.COM", Some(8443), Some(10), None)
            .expect("exact host query");
        assert_eq!(exact_hits.len(), 1);
        assert_eq!(exact_hits[0].id, s1.id);

        // 6) Batch summary/detail fetch returns exact rows in id order.
        let batch_summaries = store
            .get_summaries_by_ids(&[s3.id, s1.id])
            .expect("get_summaries_by_ids");
        assert_eq!(
            batch_summaries.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![s1.id, s3.id]
        );
        let batch_details = store
            .get_details_by_ids(&[s2.id, s1.id])
            .expect("get_details_by_ids");
        assert_eq!(batch_details.len(), 2);
        assert_eq!(batch_details[0].summary.id, s1.id);
        assert_eq!(batch_details[1].summary.id, s2.id);

        // 7) Updating tags/note refreshes `history_meta_fts` while preserving immutable payload FTS.
        assert!(store.update_tags(s2.id, &["new-tag-abc".to_owned()]).expect("update tags"));
        assert!(store.update_note(s1.id, "reviewed_note_99").expect("update note"));
        assert!(
            store
                .query_summaries(
                    &HistoryFilter {
                        search: "old-tag-xyz".to_owned(),
                        search_payload: true,
                        ..Default::default()
                    },
                    None,
                )
                .expect("old tag removed")
                .is_empty()
        );
        assert_eq!(
            store
                .query_summaries(
                    &HistoryFilter {
                        search: "new-tag-abc".to_owned(),
                        search_payload: false,
                        ..Default::default()
                    },
                    None,
                )
                .expect("new tag indexed")
                .len(),
            1
        );
        assert_eq!(
            store
                .query_summaries(
                    &HistoryFilter {
                        search: "KEEP_IMMUTABLE_PAYLOAD".to_owned(),
                        search_payload: true,
                        ..Default::default()
                    },
                    None,
                )
                .expect("payload still indexed after update_note")
                .len(),
            1
        );
        assert_eq!(
            store
                .query_summaries(
                    &HistoryFilter {
                        search: "reviewed_note_99".to_owned(),
                        search_payload: false,
                        ..Default::default()
                    },
                    None,
                )
                .expect("note indexed")
                .len(),
            1
        );

        // 8) Opening a pre-v2 DB (user_version = 0, empty history_meta_fts) backfills cleanly.
        drop(store);
        {
            let conn = Connection::open(&db_path).expect("raw open");
            conn.execute_batch(
                "INSERT INTO history_meta_fts(history_meta_fts) VALUES('delete-all');
                 PRAGMA user_version = 0;",
            )
            .expect("simulate pre-v2 db");
        }
        let reopened = HistoryStore::open(&db_path).expect("reopen upgraded");
        let after_upgrade = reopened
            .query_summaries(
                &HistoryFilter {
                    search: "reviewed_note_99".to_owned(),
                    search_payload: false,
                    ..Default::default()
                },
                None,
            )
            .expect("query after v2 backfill");
        assert_eq!(after_upgrade.len(), 1);
        assert_eq!(after_upgrade[0].id, s1.id);
    }
}
