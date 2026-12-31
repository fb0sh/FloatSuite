//! Safe read-only SQLite database inspector powering FloatSuite's built-in `.db`/`.sqlite`
//! preview tab (including `<workspace>/.floatsuite/data.db`).

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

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
/// Maximum characters retained in a compact single-line cell preview.
pub const COMPACT_PREVIEW_MAX_CHARS: usize = 120;
/// Upper bound for bounded schema row counting (`> 10,000` returns `None` instead of full scan).
const SCHEMA_BOUNDED_COUNT_CAP: usize = 10_000;

const VIEWER_BUSY_TIMEOUT_SECS: u64 = 3;
const VIEWER_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const VIEWER_STMT_CACHE_CAPACITY: usize = 32;

/// Metadata fingerprint for a SQLite file and its optional `-wal` sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqliteFileFingerprint {
    pub main_len: u64,
    pub main_modified_ns: Option<u128>,
    pub wal_len: Option<u64>,
    pub wal_modified_ns: Option<u128>,
}

fn stat_len_mtime(path: &Path) -> Option<(u64, Option<u128>)> {
    let meta = fs::metadata(path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Some((meta.len(), modified_ns))
}

/// Computes a lightweight metadata fingerprint covering both `path` and `<path>-wal`.
pub fn sqlite_file_fingerprint(path: &Path) -> Option<SqliteFileFingerprint> {
    let (main_len, main_modified_ns) = stat_len_mtime(path)?;
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_stat = stat_len_mtime(Path::new(&wal_os));
    Some(SqliteFileFingerprint {
        main_len,
        main_modified_ns,
        wal_len: wal_stat.map(|(l, _)| l),
        wal_modified_ns: wal_stat.and_then(|(_, m)| m),
    })
}

struct ViewerDeadlineGuard<'a>(&'a Connection);

impl<'a> ViewerDeadlineGuard<'a> {
    fn install(conn: &'a Connection, timeout: Duration) -> Self {
        let deadline = Instant::now() + timeout;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline));
        Self(conn)
    }
}

impl Drop for ViewerDeadlineGuard<'_> {
    fn drop(&mut self) {
        self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

/// Reusable read-only SQLite viewer session caching the open connection, `PRAGMA query_only`,
/// prepared statements, and validated table column metadata across paging/search requests.
pub struct SqliteReadOnlySession {
    path: PathBuf,
    fingerprint: Option<SqliteFileFingerprint>,
    conn: Connection,
    table_columns: HashMap<String, Vec<String>>,
}

impl SqliteReadOnlySession {
    /// Opens a read-only SQLite viewer session for `path`.
    pub fn open(path: &Path) -> Result<Self, String> {
        let fingerprint = sqlite_file_fingerprint(path);
        let conn = open_readonly_raw(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            fingerprint,
            conn,
            table_columns: HashMap::new(),
        })
    }

    /// Returns the database path backing this session.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns `true` when the underlying file (and `-wal` sidecar) still match the open
    /// session's fingerprint.
    pub fn is_fresh(&self) -> bool {
        self.fingerprint.is_some() && sqlite_file_fingerprint(&self.path) == self.fingerprint
    }

    /// Invalidates cached table column metadata (e.g. after external schema changes).
    pub fn clear_schema_cache(&mut self) {
        self.table_columns.clear();
    }

    fn resolve_table_columns(&mut self, table: &str) -> Result<Vec<String>, String> {
        if let Some(cached) = self.table_columns.get(table) {
            return Ok(cached.clone());
        }
        let cols = validate_and_load_table_column_names(&self.conn, table)?;
        self.table_columns.insert(table.to_owned(), cols.clone());
        Ok(cols)
    }

    /// Executes a fast paginated query (`LIMIT limit + 1`, no `COUNT(*)`) reusing the cached
    /// connection, validated table columns, and prepared statement cache.
    pub fn query_page_fast(
        &mut self,
        query: &SqlitePageQuery,
    ) -> Result<SqlitePageFastResult, String> {
        let col_names = self.resolve_table_columns(&query.table)?;
        let _guard = ViewerDeadlineGuard::install(&self.conn, VIEWER_QUERY_TIMEOUT);
        let (columns, rows, has_next, _where_sql, _bind_search, limit, offset) =
            fetch_page_rows_plus_one_with_cols(&self.conn, query, &col_names)?;
        let compact_rows: Vec<Vec<String>> = rows
            .iter()
            .map(|row| row.iter().map(SqliteCellValue::display_compact).collect())
            .collect();
        let total_rows = if !has_next && (offset == 0 || !rows.is_empty()) {
            Some((offset.saturating_add(rows.len())) as u64)
        } else {
            None
        };
        Ok(SqlitePageFastResult {
            table: query.table.clone(),
            columns,
            rows,
            compact_rows,
            has_next,
            total_rows,
            offset,
            limit,
        })
    }

    /// Executes a paginated query with `total_rows`, reusing the cached connection, validated
    /// table columns, and prepared statement cache.
    pub fn query_page(&mut self, query: &SqlitePageQuery) -> Result<SqlitePageResult, String> {
        let col_names = self.resolve_table_columns(&query.table)?;
        let _guard = ViewerDeadlineGuard::install(&self.conn, VIEWER_QUERY_TIMEOUT);
        let (columns, rows, has_next, where_sql, bind_search, limit, offset) =
            fetch_page_rows_plus_one_with_cols(&self.conn, query, &col_names)?;
        let total_rows: u64 = if !has_next && (offset == 0 || !rows.is_empty()) {
            (offset.saturating_add(rows.len())) as u64
        } else {
            let quoted_table = quote_ident(&query.table);
            let count_sql = format!("SELECT COUNT(*) FROM {quoted_table}{where_sql}");
            let mut count_stmt = self
                .conn
                .prepare_cached(&count_sql)
                .map_err(|e| format!("统计行数失败: {e}"))?;
            count_stmt
                .query_row(params_from_iter(bind_search), |r| r.get::<_, i64>(0))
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
                .max(0) as u64
        };
        Ok(SqlitePageResult {
            table: query.table.clone(),
            columns,
            rows,
            total_rows,
            offset,
            limit,
        })
    }
}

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

/// Formats at most [`COMPACT_PREVIEW_MAX_CHARS`] characters of `value` into a single-line
/// preview, scanning at most 121 chars so 256 KiB cells never allocate full copies.
pub fn make_compact_preview(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(COMPACT_PREVIEW_MAX_CHARS + 8));
    for (idx, ch) in value.chars().enumerate() {
        if idx == COMPACT_PREVIEW_MAX_CHARS {
            out.push('…');
            break;
        }
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

impl SqliteCellValue {
    /// Short single-line representation for table cells (scans at most 121 chars).
    pub fn display_compact(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => format!("{f}"),
            Self::Text { value, .. } => make_compact_preview(value),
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

impl SqlitePageResult {
    /// Returns whether another page exists after this slice.
    pub fn has_next(&self) -> bool {
        (self.offset.saturating_add(self.rows.len()) as u64) < self.total_rows
    }
}

/// Fast paginated result returned by [`query_sqlite_page_fast`] with precomputed compact
/// single-line previews and `LIMIT limit + 1` `has_next` detection (never runs `COUNT(*)`).
#[derive(Debug, Clone, PartialEq)]
pub struct SqlitePageFastResult {
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqliteCellValue>>,
    pub compact_rows: Vec<Vec<String>>,
    pub has_next: bool,
    pub total_rows: Option<u64>,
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

fn open_readonly_raw(path: &Path) -> Result<Connection, String> {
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
    conn.set_prepared_statement_cache_capacity(VIEWER_STMT_CACHE_CAPACITY);
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")
        .map_err(|e| format!("启用只读模式失败（文件可能已损坏或非 SQLite 数据库）: {e}"))?;
    Ok(conn)
}

fn open_readonly(path: &Path) -> Result<Connection, String> {
    let conn = open_readonly_raw(path)?;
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
/// DDL statements, columns, and bounded row counts (tables with `> 10,000` rows report `None`
/// instead of triggering an eager full-table `COUNT(*)` scan).
pub fn load_sqlite_schema(path: &Path) -> Result<SqliteSchemaSummary, String> {
    load_sqlite_schema_inner(path, true)
}

/// Fast schema loader that skips row counting entirely (`row_count = None` for every object).
pub fn load_sqlite_schema_fast(path: &Path) -> Result<SqliteSchemaSummary, String> {
    load_sqlite_schema_inner(path, false)
}

fn load_sqlite_schema_inner(
    path: &Path,
    bounded_counts: bool,
) -> Result<SqliteSchemaSummary, String> {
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
        // Never eagerly run full-table `SELECT COUNT(*)` on views or massive tables: bound table
        // counting to `SCHEMA_BOUNDED_COUNT_CAP + 1` rows so schema load stays sub-millisecond.
        let row_count = if bounded_counts && kind == SqliteObjectKind::Table {
            let cap_plus_one = SCHEMA_BOUNDED_COUNT_CAP + 1;
            let count_sql = format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM {} LIMIT {cap_plus_one})",
                quote_ident(&name)
            );
            conn.query_row(&count_sql, [], |r| r.get::<_, i64>(0))
                .ok()
                .and_then(|c| {
                    let count = c.max(0) as usize;
                    (count <= SCHEMA_BOUNDED_COUNT_CAP).then_some(count as u64)
                })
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

/// Queries one paginated slice of rows from `query.table` in strict read-only mode using
/// `LIMIT limit + 1` for `has_next` and precomputing 120-char compact cell previews once on load
/// (never executes `SELECT COUNT(*)`).
pub fn query_sqlite_page_fast(
    path: &Path,
    query: &SqlitePageQuery,
) -> Result<SqlitePageFastResult, String> {
    let conn = open_readonly(path)?;
    let (columns, rows, has_next, _where_sql, _bind_search, limit, offset) =
        fetch_page_rows_plus_one(&conn, query)?;
    let compact_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(SqliteCellValue::display_compact).collect())
        .collect();
    let total_rows = if !has_next && (offset == 0 || !rows.is_empty()) {
        Some((offset.saturating_add(rows.len())) as u64)
    } else {
        None
    };
    Ok(SqlitePageFastResult {
        table: query.table.clone(),
        columns,
        rows,
        compact_rows,
        has_next,
        total_rows,
        offset,
        limit,
    })
}

fn validate_and_load_table_column_names(
    conn: &Connection,
    table: &str,
) -> Result<Vec<String>, String> {
    // Verify `table` exists in `sqlite_master` before interpolating the quoted identifier.
    let exists: bool = conn
        .prepare_cached(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type IN ('table', 'view') AND name = ?1
            )",
        )
        .map_err(|e| format!("校验表名失败: {e}"))?
        .query_row([table], |r| r.get::<_, i64>(0))
        .map_err(|e| format!("校验表名失败: {e}"))?
        != 0;
    if !exists {
        return Err(format!("表或视图不存在: {table}"));
    }
    Ok(load_table_columns(conn, table)
        .into_iter()
        .map(|c| c.name)
        .collect())
}

#[allow(clippy::type_complexity)]
fn fetch_page_rows_plus_one(
    conn: &Connection,
    query: &SqlitePageQuery,
) -> Result<
    (
        Vec<String>,
        Vec<Vec<SqliteCellValue>>,
        bool,
        String,
        Vec<rusqlite::types::Value>,
        usize,
        usize,
    ),
    String,
> {
    let col_names = validate_and_load_table_column_names(conn, &query.table)?;
    fetch_page_rows_plus_one_with_cols(conn, query, &col_names)
}

#[allow(clippy::type_complexity)]
fn fetch_page_rows_plus_one_with_cols(
    conn: &Connection,
    query: &SqlitePageQuery,
    col_names: &[String],
) -> Result<
    (
        Vec<String>,
        Vec<Vec<SqliteCellValue>>,
        bool,
        String,
        Vec<rusqlite::types::Value>,
        usize,
        usize,
    ),
    String,
> {
    let quoted_table = quote_ident(&query.table);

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

    let limit = query.limit.clamp(1, MAX_SQLITE_PAGE_LIMIT);
    let offset = query.offset;

    let mut page_binds = bind_search.clone();
    page_binds.push(rusqlite::types::Value::Integer((limit + 1) as i64));
    page_binds.push(rusqlite::types::Value::Integer(offset as i64));

    let select_sql = format!("SELECT * FROM {quoted_table}{where_sql} LIMIT ? OFFSET ?");
    let mut stmt = conn
        .prepare_cached(&select_sql)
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
    let mut rows = Vec::with_capacity(limit + 1);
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

    let has_next = rows.len() > limit;
    if has_next {
        rows.truncate(limit);
    }
    Ok((columns, rows, has_next, where_sql, bind_search, limit, offset))
}

/// Queries one paginated slice of rows from `query.table` in strict read-only mode, supporting
/// cross-column substring search (`CAST(col AS TEXT) LIKE ... ESCAPE '\'`).
///
/// Uses `LIMIT limit + 1` first so single-page / last-page queries skip `SELECT COUNT(*)`
/// completely, avoiding redundant full-table double scans.
pub fn query_sqlite_page(path: &Path, query: &SqlitePageQuery) -> Result<SqlitePageResult, String> {
    let conn = open_readonly(path)?;
    let (columns, rows, has_next, where_sql, bind_search, limit, offset) =
        fetch_page_rows_plus_one(&conn, query)?;

    let total_rows: u64 = if !has_next && (offset == 0 || !rows.is_empty()) {
        (offset.saturating_add(rows.len())) as u64
    } else {
        let quoted_table = quote_ident(&query.table);
        let count_sql = format!("SELECT COUNT(*) FROM {quoted_table}{where_sql}");
        conn.query_row(&count_sql, params_from_iter(bind_search), |r| {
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
        .max(0) as u64
    };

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

/// Detailed result from [`search_sqlite_database_detailed`] including truncation/timeout flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqliteSearchResult {
    pub hits: Vec<SqliteSearchHit>,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Searches all real user tables inside a SQLite database (`data.db`, etc.) in strict read-only
/// mode with cooperative cancellation and a 2-second deadline.
///
/// Streams past SQL `LIMIT` until `hits.len() >= limit` (or deadline/cancel) so case-sensitive
/// and whole-word hits after early case-insensitive `LIKE` candidates are never silently dropped.
pub fn search_sqlite_database(
    path: &Path,
    query: &SearchQuery,
    matcher: &CompiledMatcher,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<SqliteSearchHit>, String> {
    Ok(search_sqlite_database_detailed(path, query, matcher, limit, cancel)?.hits)
}

/// Detailed version of [`search_sqlite_database`] that also reports whether results were
/// truncated due to `limit` or the 2-second scan deadline.
pub fn search_sqlite_database_detailed(
    path: &Path,
    query: &SearchQuery,
    matcher: &CompiledMatcher,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<SqliteSearchResult, String> {
    if limit == 0 || query.pattern.is_empty() || !path.is_file() {
        return Ok(SqliteSearchResult::default());
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(SqliteSearchResult {
            cancelled: true,
            ..SqliteSearchResult::default()
        });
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
    // SAFETY: `progress_handler` is cleared before `search_sqlite_database_detailed` returns, so
    // `cancel` outlives every callback invocation.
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
    let mut truncated = false;
    let mut timed_out = false;
    let mut cancelled = false;
    let literal_like = (!query.is_regex && !query.pattern.contains('\0'))
        .then(|| format!("%{}%", escape_like(&query.pattern)));

    for table in tables {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            truncated = true;
            break;
        }
        if truncated {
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

        // Stream without an artificial SQL `LIMIT` so exact `CompiledMatcher` filtering
        // (`case_sensitive`, `whole_word`, regex) never misses hits beyond row 300/2000;
        // bounded instead by `limit + 1` verified hits and the 2-second progress_handler deadline.
        let (sql, binds): (String, Vec<rusqlite::types::Value>) = if let Some(ref pat) = literal_like
        {
            let exprs: Vec<String> = col_names
                .iter()
                .map(|c| format!("CAST({} AS TEXT) LIKE ? ESCAPE '\\'", quote_ident(c)))
                .collect();
            let binds = vec![rusqlite::types::Value::Text(pat.clone()); col_names.len()];
            (
                format!(
                    "SELECT {col_list} FROM {quoted_table} WHERE {}",
                    exprs.join(" OR ")
                ),
                binds,
            )
        } else {
            (format!("SELECT {col_list} FROM {quoted_table}"), Vec::new())
        };

        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let Ok(mut rows) = stmt.query(params_from_iter(binds)) else {
            continue;
        };
        let mut row_idx = 0i64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                truncated = true;
                break;
            }
            let row = match rows.next() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) if is_sqlite_interrupted(&e) => {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                    } else {
                        timed_out = true;
                        truncated = true;
                    }
                    break;
                }
                Err(_) => break,
            };
            row_idx += 1;
            for (ci, col_name) in col_names.iter().enumerate() {
                let text_cow = match row.get_ref(ci) {
                    Ok(ValueRef::Text(b)) => String::from_utf8_lossy(b),
                    Ok(ValueRef::Integer(v)) => std::borrow::Cow::Owned(v.to_string()),
                    Ok(ValueRef::Real(v)) => std::borrow::Cow::Owned(v.to_string()),
                    _ => continue,
                };
                if let Some((_, preview, highlight)) = extract_first_snippet(&text_cow, matcher) {
                    if hits.len() >= limit {
                        truncated = true;
                        break;
                    }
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
            if truncated {
                break;
            }
        }
    }

    Ok(SqliteSearchResult {
        hits,
        truncated,
        timed_out,
        cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_storage::{PluginSqlParams, PluginSqlValue, PluginStorageManager};

    #[test]
    fn inspects_plugin_sqlite_db_handles_pagination_search_blobs_and_rejects_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PluginStorageManager::for_root(dir.path().join("data"));
        mgr.sqlite_exec(
            "shiro",
            "findings.db",
            "CREATE TABLE findings (id INTEGER PRIMARY KEY, host TEXT, summary TEXT)",
            &PluginSqlParams::default(),
        )
        .expect("create table");
        mgr.sqlite_exec(
            "shiro",
            "findings.db",
            "INSERT INTO findings (host, summary) VALUES (?, ?)",
            &PluginSqlParams::Positional(vec![
                PluginSqlValue::Text("target.internal".to_owned()),
                PluginSqlValue::Text("rememberMe=deleteMe".to_owned()),
            ]),
        )
        .expect("insert");
        let db_path = dir.path().join("data/shiro/findings.db");

        let schema = load_sqlite_schema(&db_path).expect("load schema");
        assert!(
            schema
                .tables
                .iter()
                .any(|t| t.name == "findings" && t.row_count == Some(1))
        );

        let page = query_sqlite_page(
            &db_path,
            &SqlitePageQuery {
                table: "findings".to_owned(),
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
                    table: "nonexistent; DROP TABLE findings;--".to_owned(),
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

    #[test]
    fn compact_preview_fast_paging_and_case_sensitive_streaming_search() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("streaming.db");
        {
            let conn = Connection::open(&db_path).expect("open db");
            conn.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, msg TEXT);")
                .expect("create table");
            let tx = conn.unchecked_transaction().expect("tx");
            {
                let mut stmt = tx
                    .prepare("INSERT INTO logs (msg) VALUES (?1)")
                    .expect("prep");
                // Insert 350 lowercase/partial rows (> old LIMIT 300) before the exact match!
                for i in 0..350 {
                    stmt.execute([format!("alpha_token_lower_{i}")])
                        .expect("insert lower");
                }
                stmt.execute(["exact match Token here"]).expect("insert exact 1");
                stmt.execute(["another exact Token here"]).expect("insert exact 2");
            }
            tx.commit().expect("commit");
        }

        // 1) Compact preview handles huge 256 KiB strings by scanning <= 121 chars
        let huge = format!("line1\nline2\t{}", "x".repeat(256 * 1024));
        let compact = make_compact_preview(&huge);
        assert_eq!(compact.chars().count(), COMPACT_PREVIEW_MAX_CHARS + 1);
        assert!(compact.starts_with("line1 line2 "));
        assert!(compact.ends_with('…'));

        // 2) Fast paging uses LIMIT limit+1 for has_next without COUNT(*) and precomputes compact
        let fast = query_sqlite_page_fast(
            &db_path,
            &SqlitePageQuery {
                table: "logs".to_owned(),
                search: String::new(),
                limit: 10,
                offset: 0,
            },
        )
        .expect("fast page");
        assert!(fast.has_next);
        assert_eq!(fast.total_rows, None);
        assert_eq!(fast.rows.len(), 10);
        assert_eq!(fast.compact_rows.len(), 10);

        let fast_schema = load_sqlite_schema_fast(&db_path).expect("fast schema");
        assert_eq!(fast_schema.tables[0].row_count, None);

        // 3) Case-sensitive + whole-word search streams past row 350 and reports truncation
        let q = SearchQuery {
            pattern: "Token".to_owned(),
            case_sensitive: true,
            whole_word: true,
            ..Default::default()
        };
        let matcher = CompiledMatcher::compile(&q).expect("compile");
        let cancel = AtomicBool::new(false);
        let res = search_sqlite_database_detailed(&db_path, &q, &matcher, 1, &cancel)
            .expect("search detailed");
        assert_eq!(res.hits.len(), 1, "must find exact match past row 350");
        assert!(res.hits[0].preview.contains("exact match Token here"));
        assert!(
            res.truncated,
            "second matching row exists so truncated must be true"
        );
        assert!(!res.timed_out);
        assert!(!res.cancelled);

        // 4) Reusable SqliteReadOnlySession matches standalone paging and tracks freshness.
        let mut session = SqliteReadOnlySession::open(&db_path).expect("open session");
        assert!(session.is_fresh());
        let sess_fast = session
            .query_page_fast(&SqlitePageQuery {
                table: "logs".to_owned(),
                search: "exact match Token".to_owned(),
                limit: 10,
                offset: 0,
            })
            .expect("session fast page");
        assert_eq!(sess_fast.rows.len(), 1);
        assert!(!sess_fast.has_next);
        assert_eq!(sess_fast.total_rows, Some(1));

        let sess_full = session
            .query_page(&SqlitePageQuery {
                table: "logs".to_owned(),
                search: String::new(),
                limit: 10,
                offset: 0,
            })
            .expect("session full page");
        assert_eq!(sess_full.rows.len(), 10);
        assert_eq!(sess_full.total_rows, 352);
    }
}
