# Plugin SQLite Storage (`data.db`) & Built-in SQLite Viewer Implementation Plan

> **For agentic workers:** Executing inline per user approval ("可以 先这样吧").

**Goal:** Persist plugin KV state and structured history records in workspace-isolated `<workspace>/.floatsuite/data.db` and global `<config_dir>/global-data.db` (SQLite WAL), and provide a native read-only Winc SQLite viewer tab for `.floatsuite/data.db` and any `.db`/`.sqlite`/`.sqlite3` file.

**Architecture:** Implement `PluginDataStore` and read-only `sqlite_viewer` engine inside `floatsuite-core` (reusing `rusqlite` WAL with zero new crates); upgrade `floatsuite-plugin`'s `PluginStateStore` to write-through SQLite and inject `fs.global`, `fs.records`, and `fs.globalRecords` alongside persisted `fs.state`; add `TabKind::Database(u64)` + async `BackendBridge` queries + Winc `views/sqlite_viewer.rs` tab; upgrade templates, AI system prompt, docs, and `cpui-test::Harness` tests.

**Tech Stack:** Rust 2024 (MSRV 1.89), `rusqlite` (SQLite WAL), `rquickjs`, `cpui 0.4.3`, `cpui-test::Harness`.

**Spec:** `docs/superpowers/specs/2026-12-25-plugin-sqlite-storage-and-viewer.md`

## Global Constraints

- Rust `edition = "2024"`, MSRV `1.89`, preserve `[profile.dev.package."*"] opt-level = 2`.
- Never execute SQLite queries, disk IO, or QuickJS inside `App::ui` / `App::paint`.
- Never place `.overflow_hidden()` on auto-height containers without explicit height; every `.icon_only()` button requires `.tooltip(...)`.
- Mandatory verification before completion: `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` + `cpui-test::Harness` behavioral tests.

## Review Focus

- Strict workspace isolation: switching or closing a workspace must swap `workspace_store` cleanly so neither `fs.state` nor `fs.records` leaks across projects, and `fs.records` without an open workspace throws `"fs.records requires an open workspace"`.
- Write-through ordering: `fs.state.*` and `fs.global.*` persist to SQLite before mutating memory cache and propagate IO/SQLite errors to JS instead of silently diverging.
- Graceful degradation: a corrupt/unwritable `data.db` or `global-data.db` never blocks opening a workspace or starting the app.
- Sidecar hygiene: `data.db-wal`, `data.db-shm`, `data.db-journal` are hidden in sidebar scanning and ignored by the workspace file watcher; `data.db` is protected against delete/rename.
- Read-only SQLite viewer safety: `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`, quoted identifiers, corrupt/non-SQLite files render a clean error alert, and 256 KiB text cell cap preserves full `plugin_records.data_json` for lossless JSON pretty-print & copy.

---

### Task 1: `floatsuite-core` PluginDataStore, Read-Only SqliteViewer & Workspace `data.db` Protection

**Files:**
- Create: `crates/floatsuite-core/src/plugin_data.rs`
- Create: `crates/floatsuite-core/src/sqlite_viewer.rs`
- Modify: `crates/floatsuite-core/src/workspace.rs`
- Modify: `crates/floatsuite-core/src/lib.rs`

**Interfaces:**
- Produces:
  - `PluginDataStore::open(path: &Path) -> Result<Self, PluginDataError>`
  - `PluginDataStore::{load_all_kv, set_kv, delete_kv, clear_kv, append_record, query_records, count_records, get_record, delete_record, clear_records}`
  - `PluginRecord`, `NewPluginRecord`, `PluginRecordFilter`, `PluginRecordOrder`, `MAX_PLUGIN_RECORD_BYTES` (256 KiB), `MAX_PLUGIN_RECORDS_PER_PLUGIN` (50,000)
  - `SqliteSchemaSummary`, `SqliteTableInfo`, `SqliteColumnInfo`, `SqlitePageQuery`, `SqlitePageResult`, `SqliteCellValue`, `load_sqlite_schema(path: &Path)`, `query_sqlite_page(path: &Path, query: &SqlitePageQuery)`
  - `Workspace::data_db_path(&self) -> PathBuf` (protected; hides `*-wal`/`*-shm`/`*-journal`)

- [ ] **Step 1:** Implement `plugin_data.rs` with SQLite WAL schema, 2 MiB KV cap, 256 KiB / 50,000-row record limits, exact JSON-array tag matching, LIKE-escaped search, and unit tests.
- [ ] **Step 2:** Implement `sqlite_viewer.rs` with read-only schema/table/DDL inspection, paginated & searchable row queries, 256 KiB cell cap with `truncated_from`, and unit tests (including corrupt file & read-only enforcement).
- [ ] **Step 3:** Update `workspace.rs` (`data_db_path()`, protection, sidecar hiding) and re-export in `lib.rs`. Run `cargo test -p floatsuite-core`.

---

### Task 2: `floatsuite-plugin` Persistent `fs.state`, `fs.global`, `fs.records`, `fs.globalRecords`

**Files:**
- Modify: `crates/floatsuite-plugin/src/host_api.rs`
- Modify: `crates/floatsuite-plugin/src/manager.rs`
- Modify: `crates/floatsuite-plugin/src/pool.rs`
- Modify: `crates/floatsuite-plugin/src/quickjs.rs`

**Interfaces:**
- Produces:
  - `PluginStateStore::{attach_workspace_store, attach_global_store, workspace_data_store, global_data_store}`
  - `PluginManager::{set_workspace_data_store, set_global_data_store}`
  - QuickJS globals: persisted `fs.state`, global `fs.global`, workspace `fs.records`, global `fs.globalRecords`

- [ ] **Step 1:** Upgrade `PluginStateStore` with write-through `workspace_store` and `global_store` (persist-before-cache-update, fallible `delete`/`clear`, reload from SQLite on `attach_*`, `StateChangeSink` notification on record mutations too).
- [ ] **Step 2:** Inject `fs.global`, `fs.records`, and `fs.globalRecords` in `install_host_api` with exact camelCase `Record` DTOs and workspace-required guard on `fs.records`.
- [ ] **Step 3:** Wire `set_workspace_data_store` / `set_global_data_store` on `PluginManager` and add unit tests verifying persistence across reopen, workspace isolation, global sharing, and `StateChangeSink` firing. Run `cargo test -p floatsuite-plugin`.

---

### Task 3: `floatsuite-app` Backend Bridge, App State & SQLite Viewer Tab

**Files:**
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/src/state.rs`
- Create: `crates/floatsuite-app/src/views/sqlite_viewer.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`
- Modify: `crates/floatsuite-app/src/views/sidebar.rs`

**Interfaces:**
- Produces:
  - `TabKind::Database(u64)` & `DatabaseTabState`
  - `BackendEvent::{SqliteSchemaLoaded, SqlitePageLoaded}`
  - `BackendBridge::{load_sqlite_schema, query_sqlite_page, global_data_db_path}` + opening `global-data.db` on init and `data.db` in `open_workspace_store` (graceful degradation on corruption) + ignoring `data.db*` in `start_workspace_watch`
  - `FloatSuiteApp::open_database_tab(path)` wired from `open_path` for `.db` / `.sqlite` / `.sqlite3`
  - `views/sqlite_viewer::show_sqlite_viewer(app, tab_id, db_id, title, ui)`

- [ ] **Step 1:** Wire `global-data.db`, workspace `data.db`, watcher exclusion, and async SQLite viewer queries in `backend.rs`.
- [ ] **Step 2:** Add `TabKind::Database(u64)`, `DatabaseTabState`, `open_database_tab`, and event handlers in `state.rs`.
- [ ] **Step 3:** Build Winc read-only SQLite previewer in `views/sqlite_viewer.rs` and wire routing/icons in `views/mod.rs` and `views/sidebar.rs`.

---

### Task 4: Upgrade Templates, AI System Prompt, Docs, Harness Tests & Push

**Files:**
- Modify: `crates/floatsuite-plugin/src/templates.rs`
- Modify: `crates/floatsuite-app/src/state.rs` (`AI_SYSTEM_PROMPT`)
- Modify: `.agents/specs/plugins.md`
- Modify: `.agents/specs/workbench-and-files.md`
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`

- [ ] **Step 1:** Upgrade `secret-scanner-decoder.plugin` to store findings via `fs.records` and `api-signer.plugin` to support `fs.global` default secret + workspace `fs.state` project secret.
- [ ] **Step 2:** Update `AI_SYSTEM_PROMPT` and `.agents/specs/{plugins,workbench-and-files}.md`.
- [ ] **Step 3:** Add end-to-end `cpui-test::Harness` tests verifying `fs.state` / `fs.records` persistence across workspace reopen, workspace isolation, and opening `.floatsuite/data.db` in the built-in SQLite viewer (tables, search, DDL view, row detail & JSON copy).
- [ ] **Step 4:** Run `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, commit, and push to `origin/main`.
