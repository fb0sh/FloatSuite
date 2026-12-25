//! SQLite WAL persistence store for FloatSuite plugin KV state (`plugin_kv`) and structured
//! per-plugin history records (`plugin_records`).
//!
//! Backed by `<workspace>/.floatsuite/data.db` (workspace-isolated project data) and
//! `<config_dir>/global-data.db` (cross-project user configuration/data).

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

const BUSY_TIMEOUT_SECS: u64 = 5;

const INIT_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;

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

CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_id
    ON plugin_records (plugin_id, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_kind
    ON plugin_records (plugin_id, kind, id DESC);
CREATE INDEX IF NOT EXISTS idx_plugin_records_plugin_host
    ON plugin_records (plugin_id, host COLLATE NOCASE, id DESC);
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
    #[error("plugin data store lock poisoned")]
    LockPoisoned,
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

/// Thread-safe SQLite WAL store holding `plugin_kv` and `plugin_records`.
pub struct PluginDataStore {
    conn: Mutex<Connection>,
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
    /// Opens or creates the SQLite WAL database at `path` and initializes the plugin tables.
    pub fn open(path: &Path) -> Result<Self, PluginDataError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.execute_batch(INIT_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Loads every persisted KV entry grouped by `plugin_id` (`plugin_id -> key -> (value, size)`).
    #[allow(clippy::type_complexity)]
    pub fn load_all_kv(
        &self,
    ) -> Result<HashMap<String, HashMap<String, (serde_json::Value, usize)>>, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt =
            conn.prepare("SELECT plugin_id, key, value_json, size_bytes FROM plugin_kv")?;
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
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO plugin_kv (plugin_id, key, value_json, size_bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plugin_id, key) DO UPDATE SET
               value_json = excluded.value_json,
               size_bytes = excluded.size_bytes,
               updated_at = excluded.updated_at",
            params![plugin_id, key, value_json, size_bytes as i64, now_epoch_ms()],
        )?;
        Ok(())
    }

    /// Deletes one KV key for `plugin_id`, returning whether a row was removed.
    pub fn delete_kv(&self, plugin_id: &str, key: &str) -> Result<bool, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = conn.execute(
            "DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
            params![plugin_id, key],
        )?;
        Ok(changed > 0)
    }

    /// Deletes all KV keys belonging to `plugin_id`, returning the removed count.
    pub fn clear_kv(&self, plugin_id: &str) -> Result<usize, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = conn.execute(
            "DELETE FROM plugin_kv WHERE plugin_id = ?1",
            params![plugin_id],
        )?;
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

        let mut conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO plugin_records
             (plugin_id, created_at, kind, host, path, title, summary, tags, data_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                plugin_id,
                now_epoch_ms(),
                record.kind,
                record.host,
                record.path,
                record.title,
                record.summary,
                tags_json,
                data_json,
            ],
        )?;
        let row_id = tx.last_insert_rowid();

        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM plugin_records WHERE plugin_id = ?1",
            params![plugin_id],
            |r| r.get(0),
        )?;
        if count as usize > MAX_PLUGIN_RECORDS_PER_PLUGIN {
            let excess = (count as usize - MAX_PLUGIN_RECORDS_PER_PLUGIN) as i64;
            tx.execute(
                "DELETE FROM plugin_records WHERE id IN (
                    SELECT id FROM plugin_records WHERE plugin_id = ?1 ORDER BY id ASC LIMIT ?2
                )",
                params![plugin_id, excess],
            )?;
        }
        tx.commit()?;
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
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let mut stmt = conn.prepare(&sql)?;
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
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let count: i64 = conn.query_row(&sql, params_from_iter(bind), |r| r.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Loads one record by `id` if it belongs to `plugin_id`.
    pub fn get_record(
        &self,
        plugin_id: &str,
        id: i64,
    ) -> Result<Option<PluginRecord>, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let row = conn
            .query_row(
                "SELECT id, created_at, kind, host, path, title, summary, tags, data_json
                 FROM plugin_records WHERE plugin_id = ?1 AND id = ?2",
                params![plugin_id, id],
                parse_record_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Deletes one record by `id` if it belongs to `plugin_id`.
    pub fn delete_record(&self, plugin_id: &str, id: i64) -> Result<bool, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = conn.execute(
            "DELETE FROM plugin_records WHERE plugin_id = ?1 AND id = ?2",
            params![plugin_id, id],
        )?;
        Ok(changed > 0)
    }

    /// Deletes all records owned by `plugin_id`, returning the number of deleted rows.
    pub fn clear_records(&self, plugin_id: &str) -> Result<u64, PluginDataError> {
        let conn = self.conn.lock().map_err(|_| PluginDataError::LockPoisoned)?;
        let changed = conn.execute(
            "DELETE FROM plugin_records WHERE plugin_id = ?1",
            params![plugin_id],
        )?;
        Ok(changed as u64)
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
}
