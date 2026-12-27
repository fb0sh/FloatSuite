//! Safe read-only SQLite database inspector powering FloatSuite's built-in `.db`/`.sqlite`
//! preview tab (including `<workspace>/.floatsuite/data.db`).

use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, params_from_iter};

use crate::search::{CompiledMatcher, SearchQuery, extract_first_snippet};

/// Maximum UTF-8 bytes returned for a single text cell in a preview page (256 KiB — covers all
/// `plugin_records.data_json` entries losslessly for JSON pretty-printing & copy).
pub const MAX_SQLITE_CELL_TEXT_BYTES: usize = 256 * 1024;
/// Default page size for the SQLite viewer.
pub const DEFAULT_SQLITE_PAGE_LIMIT: usize = 100;
/// Maximum page size allowed for a single viewer query.
pub const MAX_SQLITE_PAGE_LIMIT: usize = 200;

const VIEWER_BUSY_TIMEOUT_SECS: u64 = 3;
const VIEWER_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether a listed SQLite object is a table or a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteObjectKind {
    Table,
    View,
}

/// Column definition reported by `PRAGMA table_info(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteColumnInfo {
    pub name: String,
    pub decl_type: String,
    pub not_null: bool,
    pub primary_key: bool,
}

/// Schema summary for one user table or view inside a SQLite file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteTableInfo {
    pub name: String,
    pub kind: SqliteObjectKind,
    pub sql: String,
    pub row_count: Option<u64>,
    pub columns: Vec<SqliteColumnInfo>,
}

/// Top-level schema summary returned by [`load_sqlite_schema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteSchemaSummary {
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub tables: Vec<SqliteTableInfo>,
}

/// Single cell value rendered by the SQLite viewer.
#[derive(Debug, Clone, PartialEq)]
pub enum SqliteCellValue {
    Null,
    Integer(i64),
    Real(f64),
    Text {
        value: String,
        truncated_from: Option<usize>,
    },
    Blob(usize),
}

impl SqliteCellValue {
    /// Short single-line representation for table cells.
    pub fn display_compact(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => format!("{f}"),
            Self::Text { value, .. } => {
                let single = value.replace(['\r', '\n', '\t'], " ");
                if single.chars().count() > 120 {
                    let mut s: String = single.chars().take(120).collect();
                    s.push('…');
                    s
                } else {
                    single
                }
            }
            Self::Blob(len) => format!("<BLOB {len} B>"),
        }
    }

    /// Full text representation for row detail inspection and clipboard copy.
    pub fn display_full(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => format!("{f}"),
            Self::Text { value, .. } => value.clone(),
            Self::Blob(len) => format!("<BLOB {len} B>"),
        }
    }

    /// Converts the cell into a JSON value for "Copy Row as JSON".
    pub fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Integer(i) => serde_json::json!(i),
            Self::Real(f) => serde_json::json!(f),
            Self::Text {
                value,
                truncated_from: None,
            } => serde_json::from_str::<serde_json::Value>(value)
                .unwrap_or_else(|_| serde_json::Value::String(value.clone())),
            Self::Text { value, .. } => serde_json::Value::String(value.clone()),
            Self::Blob(len) => serde_json::Value::String(format!("<BLOB {len} B>")),
        }
    }
}

/// Paginated query request for [`query_sqlite_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlitePageQuery {
    pub table: String,
    pub search: String,
    pub limit: usize,
    pub offset: usize,
}

/// Paginated result returned by [`query_sqlite_page`].
#[derive(Debug, Clone, PartialEq)]
pub struct SqlitePageResult {
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqliteCellValue>>,
    pub total_rows: u64,
    pub offset: usize,
    pub limit: usize,
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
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

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, Option<usize>) {
    if s.len() <= max_bytes {
        return (s, None);
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], Some(s.len()))
}

fn open_readonly(path: &Path) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("数据库文件不存在: {}", path.display()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("无法以只读方式打开 SQLite 文件: {e}"))?;
    conn.busy_timeout(Duration::from_secs(VIEWER_BUSY_TIMEOUT_SECS))
        .map_err(|e| format!("设置 SQLite 超时失败: {e}"))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| format!("启用只读模式失败（文件可能已损坏或非 SQLite 数据库）: {e}"))?;
    let deadline = Instant::now() + VIEWER_QUERY_TIMEOUT;
    conn.progress_handler(1000, Some(move || Instant::now() >= deadline));
    Ok(conn)
}

fn is_sqlite_interrupted(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

fn load_table_columns(conn: &Connection, table: &str) -> Vec<SqliteColumnInfo> {
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok(SqliteColumnInfo {
            name: row.get::<_, String>(1)?,
            decl_type: row.get::<_, String>(2).unwrap_or_default(),
            not_null: row.get::<_, i64>(3).unwrap_or(0) != 0,
            primary_key: row.get::<_, i64>(5).unwrap_or(0) != 0,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

/// Inspects a SQLite database file in strict read-only mode, returning its user tables, views,
/// DDL statements, columns, and row counts.
pub fn load_sqlite_schema(path: &Path) -> Result<SqliteSchemaSummary, String> {
    let file_size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let conn = open_readonly(path)?;

    let mut stmt = conn
        .prepare(
            "SELECT name, type, COALESCE(sql, '')
             FROM sqlite_master
             WHERE type IN ('table', 'view')
               AND name NOT LIKE 'sqlite_%'
             ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, name COLLATE NOCASE",
        )
        .map_err(|e| format!("读取数据库表目录失败（文件可能损坏或非 SQLite 格式）: {e}"))?;

    let entries: Vec<(String, SqliteObjectKind, String)> = stmt
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let kind_str: String = row.get(1)?;
            let sql: String = row.get(2)?;
            let kind = if kind_str.eq_ignore_ascii_case("view") {
                SqliteObjectKind::View
            } else {
                SqliteObjectKind::Table
            };
            Ok((name, kind, sql))
        })
        .map_err(|e| format!("读取数据库表目录失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("读取数据库表目录失败: {e}"))?;

    let mut tables = Vec::with_capacity(entries.len());
    for (name, kind, sql) in entries {
        // Never eagerly run `SELECT COUNT(*)` on views: a malicious or recursive CTE view
        // would hang schema loading or exhaust CPU.
        let row_count = if kind == SqliteObjectKind::Table {
            let count_sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&name));
            conn.query_row(&count_sql, [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|c| c.max(0) as u64)
        } else {
            None
        };
        let columns = load_table_columns(&conn, &name);
        tables.push(SqliteTableInfo {
            name,
            kind,
            sql,
            row_count,
            columns,
        });
    }

    Ok(SqliteSchemaSummary {
        path: path.to_path_buf(),
        file_size_bytes,
        tables,
    })
}

/// Queries one paginated slice of rows from `query.table` in strict read-only mode, supporting
/// cross-column substring search (`CAST(col AS TEXT) LIKE ... ESCAPE '\'`).
pub fn query_sqlite_page(path: &Path, query: &SqlitePageQuery) -> Result<SqlitePageResult, String> {
    let conn = open_readonly(path)?;

    // Verify `query.table` exists in `sqlite_master` before interpolating the quoted identifier.
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type IN ('table', 'view') AND name = ?1
            )",
            [&query.table],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| format!("校验表名失败: {e}"))?
        != 0;
    if !exists {
        return Err(format!("表或视图不存在: {}", query.table));
    }

    let quoted_table = quote_ident(&query.table);
    let col_infos = load_table_columns(&conn, &query.table);
    let col_names: Vec<String> = col_infos.into_iter().map(|c| c.name).collect();

    let search = query.search.trim();
    let (where_sql, bind_search): (String, Vec<rusqlite::types::Value>) =
        if !search.is_empty() && !col_names.is_empty() {
            let pat = format!("%{}%", escape_like(search));
            let exprs: Vec<String> = col_names
                .iter()
                .map(|c| format!("CAST({} AS TEXT) LIKE ? ESCAPE '\\'", quote_ident(c)))
                .collect();
            let binds = vec![rusqlite::types::Value::Text(pat); col_names.len()];
            (format!(" WHERE {}", exprs.join(" OR ")), binds)
        } else {
            (String::new(), Vec::new())
        };

    let count_sql = format!("SELECT COUNT(*) FROM {quoted_table}{where_sql}");
    let total_rows: u64 = conn
        .query_row(&count_sql, params_from_iter(bind_search.clone()), |r| {
            r.get::<_, i64>(0)
        })
        .map_err(|e| {
            if is_sqlite_interrupted(&e) {
                format!(
                    "统计行数超时（超过 {} 秒），视图或表可能存在递归查询或数据量过大",
                    VIEWER_QUERY_TIMEOUT.as_secs()
                )
            } else {
                format!("统计行数失败: {e}")
            }
        })?
        .max(0) as u64;

    let limit = query.limit.clamp(1, MAX_SQLITE_PAGE_LIMIT);
    let offset = query.offset;

    let mut page_binds = bind_search;
    page_binds.push(rusqlite::types::Value::Integer(limit as i64));
    page_binds.push(rusqlite::types::Value::Integer(offset as i64));

    let select_sql = format!("SELECT * FROM {quoted_table}{where_sql} LIMIT ? OFFSET ?");
    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| format!("查询表数据失败: {e}"))?;
    let columns: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let col_count = columns.len();

    let mut rows_iter = stmt
        .query(params_from_iter(page_binds))
        .map_err(|e| format!("执行查询失败: {e}"))?;
    let mut rows = Vec::new();
    while let Some(row) = rows_iter.next().map_err(|e| {
        if is_sqlite_interrupted(&e) {
            format!(
                "查询超时（超过 {} 秒），视图或表可能存在递归查询或数据量过大",
                VIEWER_QUERY_TIMEOUT.as_secs()
            )
        } else {
            format!("读取行数据失败: {e}")
        }
    })? {
        let mut cells = Vec::with_capacity(col_count);
        for i in 0..col_count {
            let cell = match row.get_ref(i) {
                Ok(ValueRef::Null) => SqliteCellValue::Null,
                Ok(ValueRef::Integer(v)) => SqliteCellValue::Integer(v),
                Ok(ValueRef::Real(v)) => SqliteCellValue::Real(v),
                Ok(ValueRef::Text(bytes)) => {
                    let s = String::from_utf8_lossy(bytes);
                    let (kept, truncated_from) = truncate_utf8_bytes(&s, MAX_SQLITE_CELL_TEXT_BYTES);
                    SqliteCellValue::Text {
                        value: kept.to_owned(),
                        truncated_from,
                    }
                }
                Ok(ValueRef::Blob(bytes)) => SqliteCellValue::Blob(bytes.len()),
                Err(_) => SqliteCellValue::Null,
            };
            cells.push(cell);
        }
        rows.push(cells);
    }

    Ok(SqlitePageResult {
        table: query.table.clone(),
        columns,
        rows,
        total_rows,
        offset,
        limit,
    })
}

/// Single matched cell from [`search_sqlite_database`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteSearchHit {
    pub db_path: PathBuf,
    pub table: String,
    pub column: String,
    pub row_rowid: Option<i64>,
    pub preview: String,
    pub highlight: Range<usize>,
}

/// Searches all real user tables inside a SQLite database (`data.db`, etc.) in strict read-only
/// mode with cooperative cancellation and a 2-second deadline.
///
/// Views and `sqlite_*` internal tables are intentionally skipped so recursive CTE views cannot
/// stall global search. Literal queries push down `CAST(col AS TEXT) LIKE ...` into SQLite C code
/// before running exact [`CompiledMatcher`] verification & snippet extraction.
pub fn search_sqlite_database(
    path: &Path,
    query: &SearchQuery,
    matcher: &CompiledMatcher,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<SqliteSearchHit>, String> {
    if limit == 0 || query.pattern.is_empty() || !path.is_file() || cancel.load(Ordering::Relaxed) {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("无法以只读方式打开 SQLite 文件: {e}"))?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| format!("启用只读模式失败: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(2);
    let cancel_ptr = cancel as *const AtomicBool as usize;
    // SAFETY: `progress_handler` is cleared before `search_sqlite_database` returns, so `cancel`
    // outlives every callback invocation.
    conn.progress_handler(
        512,
        Some(move || {
            let flag = unsafe { &*(cancel_ptr as *const AtomicBool) };
            flag.load(Ordering::Relaxed) || Instant::now() >= deadline
        }),
    );

    struct ClearHandler<'a>(&'a Connection);
    impl Drop for ClearHandler<'_> {
        fn drop(&mut self) {
            self.0.progress_handler(0, None::<fn() -> bool>);
        }
    }
    let _clear_guard = ClearHandler(&conn);

    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name COLLATE NOCASE",
            )
            .map_err(|e| format!("读取表目录失败: {e}"))?;
        let mapped = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("读取表目录失败: {e}"))?;
        mapped.filter_map(Result::ok).collect()
    };

    let mut hits = Vec::with_capacity(limit.min(32));
    let literal_like = (!query.is_regex && !query.pattern.contains('\0'))
        .then(|| format!("%{}%", escape_like(&query.pattern)));

    for table in tables {
        if cancel.load(Ordering::Relaxed) || hits.len() >= limit {
            break;
        }
        let col_infos = load_table_columns(&conn, &table);
        let col_names: Vec<String> = col_infos.into_iter().map(|c| c.name).collect();
        if col_names.is_empty() {
            continue;
        }
        let quoted_table = quote_ident(&table);
        let col_list = col_names
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let remaining = limit.saturating_sub(hits.len());
        let row_cap = (remaining.saturating_mul(3)).clamp(remaining, 300);

        let (sql, binds): (String, Vec<rusqlite::types::Value>) = if let Some(ref pat) = literal_like
        {
            let exprs: Vec<String> = col_names
                .iter()
                .map(|c| format!("CAST({} AS TEXT) LIKE ? ESCAPE '\\'", quote_ident(c)))
                .collect();
            let binds = vec![rusqlite::types::Value::Text(pat.clone()); col_names.len()];
            (
                format!(
                    "SELECT {col_list} FROM {quoted_table} WHERE {} LIMIT {row_cap}",
                    exprs.join(" OR ")
                ),
                binds,
            )
        } else {
            (
                format!("SELECT {col_list} FROM {quoted_table} LIMIT 2000"),
                Vec::new(),
            )
        };

        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let Ok(mut rows) = stmt.query(params_from_iter(binds)) else {
            continue;
        };
        let mut row_idx = 0i64;
        while let Ok(Some(row)) = rows.next() {
            row_idx += 1;
            if cancel.load(Ordering::Relaxed) || hits.len() >= limit {
                break;
            }
            for (ci, col_name) in col_names.iter().enumerate() {
                let text_cow = match row.get_ref(ci) {
                    Ok(ValueRef::Text(b)) => String::from_utf8_lossy(b),
                    Ok(ValueRef::Integer(v)) => std::borrow::Cow::Owned(v.to_string()),
                    Ok(ValueRef::Real(v)) => std::borrow::Cow::Owned(v.to_string()),
                    _ => continue,
                };
                if let Some((_, preview, highlight)) = extract_first_snippet(&text_cow, matcher) {
                    hits.push(SqliteSearchHit {
                        db_path: path.to_path_buf(),
                        table: table.clone(),
                        column: col_name.clone(),
                        row_rowid: Some(row_idx),
                        preview,
                        highlight,
                    });
                    break;
                }
            }
        }
    }

    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_data::{NewPluginRecord, PluginDataStore};

    #[test]
    fn inspects_plugin_data_db_handles_pagination_search_blobs_and_rejects_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("data.db");

        let store = PluginDataStore::open(&db_path).expect("open plugin data");
        store
            .set_kv("shiro", "enabled", "true", 4)
            .expect("set_kv");
        store
            .append_record(
                "shiro",
                NewPluginRecord {
                    kind: "fingerprint".to_owned(),
                    host: "target.internal".to_owned(),
                    path: "/login".to_owned(),
                    title: "Shiro Detected".to_owned(),
                    summary: "rememberMe=deleteMe".to_owned(),
                    tags: vec!["shiro".to_owned()],
                    data: serde_json::json!({"header": "Set-Cookie"}),
                },
            )
            .expect("append");

        let schema = load_sqlite_schema(&db_path).expect("load schema");
        assert!(schema.tables.iter().any(|t| t.name == "plugin_kv" && t.row_count == Some(1)));
        assert!(
            schema
                .tables
                .iter()
                .any(|t| t.name == "plugin_records" && t.row_count == Some(1))
        );

        let page = query_sqlite_page(
            &db_path,
            &SqlitePageQuery {
                table: "plugin_records".to_owned(),
                search: "rememberMe".to_owned(),
                limit: 50,
                offset: 0,
            },
        )
        .expect("query page");
        assert_eq!(page.total_rows, 1);
        assert_eq!(page.rows.len(), 1);

        // Corrupt non-SQLite file returns a clean error instead of panicking
        let corrupt_path = dir.path().join("broken.db");
        fs::write(&corrupt_path, b"definitely not a sqlite database").expect("write corrupt");
        assert!(load_sqlite_schema(&corrupt_path).is_err());

        // Missing table name is rejected cleanly
        assert!(
            query_sqlite_page(
                &db_path,
                &SqlitePageQuery {
                    table: "nonexistent; DROP TABLE plugin_kv;--".to_owned(),
                    search: String::new(),
                    limit: 10,
                    offset: 0,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn skips_eager_count_for_views_and_aborts_recursive_view_via_progress_handler() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("recursive_view.db");

        {
            let conn = Connection::open(&db_path).expect("open db");
            conn.execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO items (name) VALUES ('ok');
                 CREATE VIEW inf_view AS
                   WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt)
                   SELECT x FROM cnt;",
            )
            .expect("seed db");
        }

        // Schema load must finish immediately without evaluating `SELECT COUNT(*) FROM inf_view`.
        let t0 = Instant::now();
        let schema = load_sqlite_schema(&db_path).expect("load schema");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "load_sqlite_schema hung on recursive view: {:?}",
            t0.elapsed()
        );
        let items = schema
            .tables
            .iter()
            .find(|t| t.name == "items")
            .expect("items table");
        assert_eq!(items.kind, SqliteObjectKind::Table);
        assert_eq!(items.row_count, Some(1));

        let view = schema
            .tables
            .iter()
            .find(|t| t.name == "inf_view")
            .expect("inf_view");
        assert_eq!(view.kind, SqliteObjectKind::View);
        assert_eq!(view.row_count, None);

        // Querying the infinite recursive view must terminate cleanly on deadline instead of hanging.
        let err = query_sqlite_page(
            &db_path,
            &SqlitePageQuery {
                table: "inf_view".to_owned(),
                search: String::new(),
                limit: 10,
                offset: 0,
            },
        )
        .expect_err("infinite view must time out");
        assert!(
            err.contains("超时"),
            "expected timeout error message, got: {err}"
        );
    }
}
