//! SQLite WAL history store with lazy raw-payload loading and decompressed text search.

use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use thiserror::Error;

use crate::http_wire::{MAX_CAPTURE_BODY_BYTES, decompress_body_prefix, split_head_and_body};

/// Maximum decompressed payload size indexed for full-text substring search (2 MiB).
pub const MAX_SEARCH_DECOMPRESS_BYTES: usize = 2 * 1024 * 1024;

const BUSY_TIMEOUT_SECS: u64 = 5;

const SUMMARY_COLUMNS: &str = "id, timestamp_ms, scheme, host, port, method, path, query, status_code, \
     response_len, mime_type, duration_ms, tls, edited, truncated";

const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    ".css", ".js", ".mjs", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp", ".woff",
    ".woff2", ".ttf", ".eot", ".map",
];

const INIT_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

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
    request_raw BLOB NOT NULL,
    response_raw BLOB NOT NULL,
    response_content_encoding TEXT,
    request_search_text TEXT NOT NULL,
    response_search_text TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_history_timestamp_ms ON history (timestamp_ms);
CREATE INDEX IF NOT EXISTS idx_history_method ON history (method);
CREATE INDEX IF NOT EXISTS idx_history_status_code ON history (status_code);
CREATE INDEX IF NOT EXISTS idx_history_host ON history (host);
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
}

/// Full persisted HTTP exchange loaded lazily by [`HistoryStore::get_detail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryDetail {
    pub summary: HistorySummary,
    pub request_raw: Vec<u8>,
    pub response_raw: Vec<u8>,
    pub response_content_encoding: Option<String>,
}

/// Filter criteria for [`HistoryStore::query_summaries`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub search: String,
    pub search_payload: bool,
    pub method: Option<String>,
    pub status_class: Option<u16>,
    pub hide_static: bool,
}

/// Thread-safe SQLite-backed history store operating in WAL mode.
pub struct HistoryStore {
    conn: Mutex<Connection>,
}

impl HistoryStore {
    /// Opens (or initializes) a SQLite WAL history database at `db_path`.
    pub fn open(db_path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(db_path)?;
        conn.busy_timeout(Duration::from_secs(BUSY_TIMEOUT_SECS))?;
        conn.execute_batch(INIT_SQL)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Inserts a captured exchange, enforcing [`MAX_CAPTURE_BODY_BYTES`] truncation and indexing
    /// searchable header/body text (decompressing text-like responses up to
    /// [`MAX_SEARCH_DECOMPRESS_BYTES`]).
    pub fn insert(&self, entry: NewHistoryEntry) -> Result<HistorySummary, StorageError> {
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

        let response_len_i64 = i64::try_from(response_len).unwrap_or(i64::MAX);
        let duration_ms_i64 = i64::try_from(entry.duration_ms).unwrap_or(i64::MAX);

        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO history (
                timestamp_ms, scheme, host, port, method, path, query, status_code,
                response_len, mime_type, duration_ms, tls, edited, truncated,
                request_raw, response_raw, response_content_encoding,
                request_search_text, response_search_text
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17,
                ?18, ?19
            )",
            params![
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
                truncated,
                &request_raw,
                &response_raw,
                &entry.response_content_encoding,
                &request_search_text,
                &response_search_text,
            ],
        )?;
        let id = conn.last_insert_rowid();

        Ok(HistorySummary {
            id,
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
        })
    }

    /// Queries lightweight summary rows matching `filter`, aborting early with
    /// [`StorageError::Cancelled`] when `cancel` is set to `true`.
    pub fn query_summaries(
        &self,
        filter: &HistoryFilter,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<HistorySummary>, StorageError> {
        check_cancelled(cancel)?;

        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut push_param = |value: Value| -> usize {
            values.push(value);
            values.len()
        };

        let search = filter.search.trim();
        if !search.is_empty() {
            let pattern = escape_like_pattern(&search.to_lowercase());
            let idx = push_param(Value::Text(pattern));
            if filter.search_payload {
                clauses.push(format!(
                    "(LOWER(host) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(path) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(query) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(method) LIKE ?{idx} ESCAPE '\\' \
                      OR request_search_text LIKE ?{idx} ESCAPE '\\' \
                      OR response_search_text LIKE ?{idx} ESCAPE '\\')"
                ));
            } else {
                clauses.push(format!(
                    "(LOWER(host) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(path) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(query) LIKE ?{idx} ESCAPE '\\' \
                      OR LOWER(method) LIKE ?{idx} ESCAPE '\\')"
                ));
            }
        }

        if let Some(method) = filter
            .method
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            let idx = push_param(Value::Text(method.to_ascii_uppercase()));
            clauses.push(format!("UPPER(method) = ?{idx}"));
        }

        if let Some(class) = filter.status_class {
            let lo = i64::from(class) * 100;
            let hi = lo + 99;
            let lo_idx = push_param(Value::Integer(lo));
            let hi_idx = push_param(Value::Integer(hi));
            clauses.push(format!("status_code BETWEEN ?{lo_idx} AND ?{hi_idx}"));
        }

        let mut sql = format!("SELECT {SUMMARY_COLUMNS} FROM history");
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY id DESC");

        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        check_cancelled(cancel)?;

        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(values))?;
        let mut summaries = Vec::new();

        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            let summary = row_to_summary(row)?;
            if filter.hide_static && is_static_asset_path(&summary.path) {
                continue;
            }
            summaries.push(summary);
        }

        check_cancelled(cancel)?;
        Ok(summaries)
    }

    /// Lazily fetches the full raw request and response payloads for `id`.
    pub fn get_detail(&self, id: i64) -> Result<Option<HistoryDetail>, StorageError> {
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS}, request_raw, response_raw, response_content_encoding \
             FROM history WHERE id = ?1"
        );
        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        conn.query_row(&sql, params![id], |row| {
            let summary = row_to_summary(row)?;
            let request_raw: Vec<u8> = row.get(15)?;
            let response_raw: Vec<u8> = row.get(16)?;
            let response_content_encoding: Option<String> = row.get(17)?;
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

    /// Deletes a single history row by `id`.
    pub fn delete(&self, id: i64) -> Result<(), StorageError> {
        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        conn.execute("DELETE FROM history WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Removes all rows from the history table.
    pub fn clear(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        conn.execute("DELETE FROM history", [])?;
        Ok(())
    }

    /// Returns the total number of stored history rows.
    pub fn count(&self) -> Result<usize, StorageError> {
        let conn = self.conn.lock().map_err(|_| StorageError::LockPoisoned)?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))?;
        Ok(usize::try_from(n).unwrap_or(0))
    }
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

fn row_to_summary(row: &Row<'_>) -> rusqlite::Result<HistorySummary> {
    let port_i64: i64 = row.get(4)?;
    let status_i64: i64 = row.get(8)?;
    let response_len_i64: i64 = row.get(9)?;
    let duration_ms_i64: i64 = row.get(11)?;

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
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-www-form-urlencoded"
        )
}

fn has_non_identity_encoding(content_encoding: Option<&str>) -> bool {
    content_encoding.is_some_and(|raw| {
        raw.split(',')
            .map(|part| part.trim().to_ascii_lowercase())
            .any(|enc| !enc.is_empty() && enc != "identity")
    })
}

fn is_static_asset_path(path: &str) -> bool {
    let clean = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    STATIC_ASSET_EXTENSIONS
        .iter()
        .any(|ext| clean.ends_with(ext))
}

fn extract_header_value(head: &[u8], header_name: &str) -> Option<String> {
    let head_str = std::str::from_utf8(head).ok()?;
    for line in head_str.lines() {
        let trimmed_line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((name, value)) = trimmed_line.split_once(':')
            && name.trim().eq_ignore_ascii_case(header_name)
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn append_capped_text(out: &mut String, bytes: &[u8]) {
    let capped = &bytes[..bytes.len().min(MAX_SEARCH_DECOMPRESS_BYTES)];
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&String::from_utf8_lossy(capped));
}

fn build_request_search_text(request_raw: &[u8]) -> String {
    let (head, body) = split_head_and_body(request_raw).unwrap_or((&[], request_raw));
    let mut out = String::from_utf8_lossy(head).into_owned();
    let content_type = extract_header_value(head, "content-type");
    if !body.is_empty() && content_type.as_deref().is_none_or(is_text_like_mime) {
        append_capped_text(&mut out, body);
    }
    out.to_lowercase()
}

fn build_response_search_text(
    response_raw: &[u8],
    mime_type: &str,
    content_encoding: Option<&str>,
) -> String {
    let (head, body) = split_head_and_body(response_raw).unwrap_or((&[], response_raw));
    let mut out = String::from_utf8_lossy(head).into_owned();
    if !body.is_empty() && is_text_like_mime(mime_type) {
        if has_non_identity_encoding(content_encoding) {
            if let Some(decompressed) =
                decompress_body_prefix(body, content_encoding, MAX_SEARCH_DECOMPRESS_BYTES)
            {
                append_capped_text(&mut out, &decompressed);
            }
        } else {
            append_capped_text(&mut out, body);
        }
    }
    out.to_lowercase()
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
}
