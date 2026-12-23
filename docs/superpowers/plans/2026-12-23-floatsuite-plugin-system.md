# FloatSuite Embedded QuickJS Plugin System Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a zero-runtime, single-file `.js` plugin system backed by an embedded multi-core QuickJS-NG engine (`crates/floatsuite-plugin`) supporting high-throughput Proxy `onRequest`/`onResponse` hooks, History/Repeater/Sidebar right-click context actions, `.floatsuite/plugins/` hot-reload, and a Winc-style Plugins management tab.

**Architecture:** Introduce a new `floatsuite-plugin` workspace crate implementing a `PluginRuntime` seam (`QuickJsRuntime` via `rquickjs 0.15`), an atomic `CompiledRegistry` snapshot with Rust pre-compiled `ScopeMatcher` fast-path filtering, lazy JS body getters, a multi-core `crossbeam-channel` VM worker pool with memory/timeout circuit breakers, and Rust-native `fs.crypto` / `fs.encoding` / `fs.compress` / `fs.log` host APIs. `floatsuite-proxy` integrates via a lightweight `ProxyPluginHook` trait with zero JS dependency, while `floatsuite-core` adds backward-compatible `tags`/`note` History columns and sandboxed `saveFile` validation, and `floatsuite-app` wires background execution, hot-reload, dynamic right-click menus, and the Plugins tab.

**Tech Stack:** Rust 2024 (MSRV 1.89), `rquickjs 0.15` (pre-generated bindings), pure-Rust crypto crates (`md-5`, `sha1`, `sha2`, `hmac`, `aes`, `cbc`, `ecb`, `aes-gcm`, `hex`, `rand`), existing workspace crates (`flate2`, `base64`, `crossbeam-channel`, `tokio`, `rusqlite`, `cpui 0.4.3`, `cpui-test 0.4.3`).

**Spec:** `docs/superpowers/specs/2026-12-23-floatsuite-plugin-system-design.md`

## Global Constraints

- Rust `edition = "2024"`, MSRV `1.89`; keep `[profile.dev.package."*"] opt-level = 2` in root `Cargo.toml`.
- Zero external runtime required by end users; `rquickjs` uses default pre-generated bindings (no LLVM/clang/bindgen required on Linux x86_64 or macOS aarch64/x86_64).
- Core/plugin/proxy logic stays strictly decoupled from `cpui`; never run QuickJS, IO, or network calls inside `App::ui` or `App::paint`.
- All workspace plugin assets stay inside `<workspace>/.floatsuite/plugins/`; global plugins live in `~/.floatsuite/plugins/`.
- `ActionResult.saveFile` MUST forbid writing anywhere inside `.floatsuite/` and MUST canonicalize ancestors to prevent symlink traversal.
- Every task must leave `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` green; UI changes include `cpui-test::Harness` tests.

## Review Focus

1. **Infinite-loop / hostile plugin resilience:** A plugin entering `while(true){}` in `onRequest` or `onAction` must be interrupted by the QuickJS interrupt handler (`200ms` / `5000ms`), logged, and fail-open without hanging the proxy connection or poisoning the worker pool for subsequent requests.
2. **Oversized (>10 MiB) streaming response bypass:** When `onResponse` plugins are enabled with a `scope` that does NOT match (or `contentTypes`/`maxBodyBytes` excludes it), a >10 MiB streaming response must still bypass buffering and stream intact with zero extra memory growth.
3. **Header dual-mode write-back & multi-value headers:** Returning the mutated input `req` (`delete req.headers["X-Old"]; req.headers["X-Sign"] = "1"; return req`) must remove `X-Old` and add `X-Sign`, while returning a fresh patch (`{ headers: { "X-Sign": "1", "X-Old": null } }`) must preserve untouched headers in original wire order, delete `X-Old` case-insensitively, and emit multi-line `Set-Cookie` arrays properly.
4. **Symlink & `.floatsuite/` escape via `saveFile`:** A plugin returning `saveFile: { relativePath: ".floatsuite/plugins/evil.js" }` or traversing through a workspace symlink pointing outside the workspace root must be rejected with an error, and colliding normal filenames default to auto-deduplication (`report.txt` -> `report-2.txt`) unless `overwrite: true`.
5. **Backward-compatible `history.db` migration & plugin syntax errors:** Opening a legacy `history.db` created before `tags`/`note` columns existed must auto-migrate cleanly via `ALTER TABLE` without losing rows; a plugin with a JS syntax error must appear in the Plugins tab with its error message without preventing valid plugins from loading and running.

---

### Task 1: `floatsuite-core` Workspace & History Storage Extensions

**Files:**
- Modify: `crates/floatsuite-core/src/workspace.rs`
- Modify: `crates/floatsuite-core/src/storage.rs`

**Interfaces:**
- Produces in `floatsuite_core::workspace`:
  - `WorkspaceConfig { ..., pub disabled_plugins: Vec<String> }` (`#[serde(default)]`)
  - `Workspace::plugins_dir(&self) -> PathBuf` (auto-created on `Workspace::open`)
  - `Workspace::save_plugin_file(&self, relative_path: &str, bytes: &[u8], overwrite: bool) -> Result<PathBuf, WorkspaceError>` (blocks absolute paths, `..`, any `.floatsuite` component, and symlink escapes via ancestor `canonicalize()`; auto-deduplicates filename when `overwrite == false`).
- Produces in `floatsuite_core::storage`:
  - `NewHistoryEntry { ..., pub tags: Vec<String>, pub note: String }`
  - `HistorySummary { ..., pub tags: Vec<String>, pub note: String }`
  - `HistoryStore::open` auto-migrates legacy `history` tables lacking `tags`/`note` via `PRAGMA table_info(history)` + `ALTER TABLE`, and indexes `tags`/`note` in summary text search.

- [ ] **Step 1: Write failing unit tests in `workspace.rs` and `storage.rs`**
  - `workspace::tests::save_plugin_file_blocks_dot_floatsuite_symlink_escape_and_deduplicates`: asserts `.floatsuite/plugins/x.js`, `.floatsuite/config.toml`, `../outside.txt`, and a symlink-to-tempdir target all return `Err`, while normal `reports/out.txt` writes, second call with `overwrite=false` creates `reports/out-2.txt`, and `overwrite=true` replaces in place.
  - `workspace::tests::workspace_open_creates_plugins_dir_and_persists_disabled_plugins`: asserts `ws.plugins_dir().is_dir()` and `disabled_plugins` roundtrips through `config.toml` while legacy TOML without `disabled_plugins` deserializes to empty `Vec`.
  - `storage::tests::migrates_legacy_history_table_and_stores_tags_note`: creates a SQLite table with the old column set (without `tags`/`note`), inserts a legacy row, re-opens via `HistoryStore::open`, verifies legacy row loads with empty `tags`/`note`, inserts a new row with `tags: vec!["aws-key".into()]` and `note: "found secret"`, and verifies `query_summaries` searches by tag and note.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `mise exec rust@1.97.1 -- cargo test -p floatsuite-core`

- [ ] **Step 3: Implement workspace and storage extensions**
  - Add `PLUGINS_DIR = "plugins"`, `disabled_plugins`, `plugins_dir()`, and `save_plugin_file()` in `crates/floatsuite-core/src/workspace.rs`.
  - Add `tags` and `note` columns, `migrate_schema(&Connection)`, `encode_tags` / `decode_tags`, and search filter support in `crates/floatsuite-core/src/storage.rs`. Update any existing `NewHistoryEntry` literals across the workspace (`floatsuite-proxy`, `floatsuite-app` tests).

- [ ] **Step 4: Run verification**
  - Run: `mise exec rust@1.97.1 -- cargo check --all-targets && mise exec rust@1.97.1 -- cargo clippy --all-targets -- -D warnings && mise exec rust@1.97.1 -- cargo test -p floatsuite-core`

- [ ] **Step 5: Commit**
  - `git commit -m "feat(core): add plugin workspace sandbox and history tags/note migration"`

---

### Task 2: `crates/floatsuite-plugin` — High-Performance QuickJS Engine, Native Crypto API & Worker Pool

**Files:**
- Modify: `Cargo.toml` (add `crates/floatsuite-plugin` member and workspace deps: `rquickjs = "0.15"`, `md-5 = "0.10"`, `sha1 = "0.10"`, `sha2 = "0.10"`, `hmac = "0.12"`, `aes = "0.8"`, `cbc = "0.1"`, `ecb = "0.1"`, `aes-gcm = "0.10"`, `hex = "0.4"`, `rand = "0.9"`)
- Create: `crates/floatsuite-plugin/Cargo.toml`
- Create: `crates/floatsuite-plugin/src/lib.rs`
- Create: `crates/floatsuite-plugin/src/types.rs`
- Create: `crates/floatsuite-plugin/src/scope.rs`
- Create: `crates/floatsuite-plugin/src/host_api.rs`
- Create: `crates/floatsuite-plugin/src/runtime.rs`
- Create: `crates/floatsuite-plugin/src/quickjs.rs`
- Create: `crates/floatsuite-plugin/src/pool.rs`
- Create: `crates/floatsuite-plugin/src/manager.rs`
- Create: `crates/floatsuite-plugin/src/templates.rs`

**Interfaces:**
- Produces in `floatsuite_plugin`:
  - `PluginOrigin` (`Global`, `Workspace`), `ActionTarget` (`History`, `Repeater`, `File`), `PluginActionSpec { id, title, targets }`
  - `PluginManifest`, `PluginStatus` (`Loaded`, `Error(String)`), `PluginLogEntry { timestamp_ms, level, message }`, `PluginInfo` (snapshot for UI: manifest, origin, path, enabled, status, has_request_hook, has_response_hook, has_action_hook, hits, total_us, last_error)
  - `RequestHookMeta`, `RequestHookInput` (with `Arc<[u8]>` lazy body), `RequestPatch` (`Drop` | `Pass` | `Modify(RequestMutation)`), `HeaderEdit` (`FullReplace(Vec<(String, String)>)` | `Patch(Vec<(String, Option<Vec<String>>)>)`)
  - `ResponseHookMeta`, `ResponseHookInput` (with `Arc<[u8]>` lazy body + optional `content_encoding`), `ResponsePatch { status, reason, headers, body, auto_content_length, tags, note }`
  - `ActionContext` (`target`, `request`, `response`, `file`), `ActionEffects` (`notify`, `copy`, `replace_repeater`, `open_repeater`, `save_file`)
  - `PluginRuntime` trait (clean abstraction for future WASM runtime)
  - `PluginManager`:
    - `new(global_dir: PathBuf) -> Self`
    - `reload(&self, workspace_dir: Option<&Path>, disabled_ids: &[String]) -> ReloadReport`
    - `set_disabled(&self, disabled_ids: &[String])`
    - `check_mtime_changed(&self, workspace_dir: Option<&Path>) -> bool`
    - `has_request_hooks(&self) -> bool` / `has_response_hooks(&self) -> bool`
    - `matches_request(&self, meta: &RequestHookMeta) -> bool` / `matches_response(&self, meta: &ResponseHookMeta) -> bool`
    - `run_request_hooks(&self, input: RequestHookInput) -> RequestPatch`
    - `run_response_hooks(&self, input: ResponseHookInput) -> ResponsePatch`
    - `run_action(&self, plugin_id: &str, action_id: &str, ctx: ActionContext) -> Result<ActionEffects, String>`
    - `list_plugins(&self) -> Vec<PluginInfo>`
    - `actions_for_target(&self, target: ActionTarget) -> Vec<(String, String, PluginActionSpec)>`
    - `logs_for_plugin(&self, plugin_id: &str) -> Vec<PluginLogEntry>` / `clear_logs(&self, plugin_id: &str)`
  - `templates::BUILTIN_TEMPLATES` (2 ready-to-use `.js` templates: `api-signer.js` & `secret-scanner-and-decoder.js`)

- [ ] **Step 1: Scaffold `crates/floatsuite-plugin` and implement types, `ScopeMatcher`, `host_api`, `QuickJsRuntime`, `WorkerPool`, `PluginManager`, and templates**
  - Enforce 32 MiB memory limit, 512 KiB stack limit, 200ms proxy hook / 5000ms action interrupt deadline.
  - Implement lazy `body`/`bodyBytes` JS getters (decompressing `gzip`/`deflate`/`br` on demand for `resp.body`/`resp.bodyBytes` when `content_encoding` is set).
  - Support both full-object mutation (`return req` with internal tag symbol) and partial patch (`return { headers: { ... } }` with `null` deletion), plus `path` / `query` semantics from spec §4.1.
  - Enforce workspace plugin overrides global plugin when `manifest.id` collides.

- [ ] **Step 2: Write comprehensive unit & stress tests in `crates/floatsuite-plugin`**
  - `scope::tests::matches_wildcard_host_port_path_method_content_type_and_max_body`
  - `host_api::tests::crypto_encoding_compress_roundtrips` (MD5/SHA1/SHA256/SHA512/HMAC/AES-CBC/AES-GCM/AES-ECB/Base64/Base64Url/Hex/URL/Gzip)
  - `quickjs::tests::lazy_body_getter_skips_decoding_when_unused`
  - `quickjs::tests::header_patch_and_full_req_mutation_both_preserve_and_delete`
  - `quickjs::tests::infinite_loop_trips_timeout_and_recovers_worker`
  - `manager::tests::workspace_plugin_overrides_global_and_syntax_error_does_not_block_valid_plugins`
  - `manager::tests::concurrent_worker_pool_executes_hooks_in_parallel_without_errors`
  - `templates::tests::builtin_templates_compile_and_execute_cleanly`

- [ ] **Step 3: Run verification**
  - Run: `mise exec rust@1.97.1 -- cargo test -p floatsuite-plugin && mise exec rust@1.97.1 -- cargo clippy -p floatsuite-plugin --all-targets -- -D warnings`

- [ ] **Step 4: Commit**
  - `git commit -m "feat(plugin): add floatsuite-plugin crate with multi-core QuickJS engine"`

---

### Task 3: `floatsuite-proxy` Zero-Overhead Plugin Hook Pipeline

**Files:**
- Modify: `crates/floatsuite-proxy/src/lib.rs`
- Modify: `crates/floatsuite-proxy/src/server.rs`
- Create: `crates/floatsuite-proxy/src/plugin_hook.rs`
- Modify: `crates/floatsuite-proxy/tests/proxy_mitm.rs`

**Interfaces:**
- Produces in `floatsuite_proxy`:
  - `ProxyPluginHook` trait (`Send + Sync + 'static`):
    - `has_request_hooks(&self) -> bool`
    - `has_response_hooks(&self) -> bool`
    - `matches_request(&self, meta: &ProxyRequestMeta) -> bool`
    - `matches_response(&self, meta: &ProxyResponseMeta) -> bool`
    - `on_request(&self, req: ProxyRequestHookInput) -> ProxyRequestDecision`
    - `on_response(&self, resp: ProxyResponseHookInput) -> ProxyResponseDecision`
  - `ProxyConfig { pub listen_addr: String, pub strict_upstream_tls: bool, pub plugin_hook: Option<Arc<dyn ProxyPluginHook>> }` (backward-compatible default `None`)
  - Raw head header-patch / request-line / status-line applicator preserving original header casing & order and updating `Content-Length` cleanly (removing conflicting `Content-Encoding` when response body is modified).

- [ ] **Step 1: Implement `ProxyPluginHook` trait & raw wire patcher in `plugin_hook.rs`, wire into `server.rs`**
  - Fast-path L0+L1 check for `on_request` (runs on buffered requests AFTER manual Intercept, BEFORE sending upstream; executes on `tokio::task::spawn_blocking` only when `matches_request` is true).
  - Fast-path L0+L1 check for `on_response`: when `matches_response` is false (or `Content-Length > MAX_CAPTURE_BODY_BYTES`), keep existing zero-copy streaming `forward_and_capture_response` untouched; when `matches_response` is true, buffer up to `MAX_CAPTURE_BODY_BYTES` (falling back to streaming if body exceeds cap), run `on_response` on `spawn_blocking`, forward modified (or original) response to client, and record returned `tags`/`note` on `NewHistoryEntry`.

- [ ] **Step 2: Add end-to-end MITM tests in `crates/floatsuite-proxy/tests/proxy_mitm.rs`**
  - `plugin_on_request_rewrites_headers_path_query_body_and_can_drop`
  - `plugin_on_response_modifies_body_and_attaches_history_tags_and_note`
  - `plugin_unmatched_oversized_response_streams_without_buffering`

- [ ] **Step 3: Run verification**
  - Run: `mise exec rust@1.97.1 -- cargo test -p floatsuite-proxy && mise exec rust@1.97.1 -- cargo clippy -p floatsuite-proxy --all-targets -- -D warnings`

- [ ] **Step 4: Commit**
  - `git commit -m "feat(proxy): wire zero-overhead ProxyPluginHook into request/response pipeline"`

---

### Task 4: `floatsuite-app` Backend Bridge, State & ActionEffects Integration

**Files:**
- Modify: `crates/floatsuite-app/Cargo.toml` (add `floatsuite-plugin` dep)
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/src/state.rs`

**Interfaces:**
- Consumes: `floatsuite_plugin::PluginManager`, `floatsuite_proxy::ProxyPluginHook`, `floatsuite_core::workspace::Workspace::save_plugin_file`.
- Produces in `floatsuite_app`:
  - `TabKind::Plugins`
  - `BackendEvent::PluginsReloaded(Vec<PluginInfo>)` & `BackendEvent::PluginActionFinished { plugin_name, action_title, repeater_tab_id, result }`
  - `BackendBridge` owns `Arc<PluginManager>`, passes `ProxyPluginAdapter` into `start_proxy`, exposes `reload_plugins`, `set_disabled_plugins`, `check_plugin_mtime_and_reload`, `run_plugin_action`, `plugin_logs`, `clear_plugin_logs`.
  - `FloatSuiteApp`:
    - `open_plugins_tab()`, `toggle_plugin_enabled(id)`, `reload_plugins()`, `create_plugin_from_template(idx)`, `import_plugin_file(path)`, `trigger_history_plugin_action(history_id, plugin_id, action_id)`, `trigger_repeater_plugin_action(tab_id, rep_id, plugin_id, action_id)`, `trigger_file_plugin_action(path, plugin_id, action_id)`, and `apply_plugin_action_effects(...)`.
    - Auto-reloads plugins when saving a `.js` file inside `.floatsuite/plugins/` or `~/.floatsuite/plugins/`, when dropping a `.js` onto `.floatsuite/plugins/`, and on window focus gain when plugin mtimes changed.

- [ ] **Step 1: Wire `PluginManager` & `ProxyPluginAdapter` into `backend.rs` and `state.rs`**
- [ ] **Step 2: Add unit tests in `crates/floatsuite-app/src/state.rs`**
  - Tests `apply_plugin_action_effects` for `replaceRepeater`, `openRepeater`, `saveFile` (including `.floatsuite/` rejection), `copy`, and `notify`, plus plugin reload on save.
- [ ] **Step 3: Run verification**
  - Run: `mise exec rust@1.97.1 -- cargo check --all-targets && mise exec rust@1.97.1 -- cargo clippy --all-targets -- -D warnings && mise exec rust@1.97.1 -- cargo test -p floatsuite-app --lib`
- [ ] **Step 4: Commit**
  - `git commit -m "feat(app): integrate PluginManager, async actions, and hot-reload into backend/state"`

---

### Task 5: `floatsuite-app` Plugins Tab, Dynamic Right-Click Menus & `cpui-test::Harness` Verification

**Files:**
- Create: `crates/floatsuite-app/src/views/plugins.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs` (tab bar, `+` menu, `TabKind::Plugins`, window-focus mtime check, `import_plugin` file dialog)
- Modify: `crates/floatsuite-app/src/views/sidebar.rs` (`Modules` -> `Plugins (N)`, file right-click `file` plugin actions, dropping `.js` onto `.floatsuite/plugins/` triggers reload)
- Modify: `crates/floatsuite-app/src/views/history.rs` (render `tags` badges + `note` in inspector + dynamic `history` right-click plugin actions)
- Modify: `crates/floatsuite-app/src/views/repeater.rs` (toolbar `插件` dropdown + right-click `repeater` plugin actions)
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`

**Interfaces:**
- Produces:
  - `views::plugins::show_plugins_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>)`
  - Behavioral `cpui-test::Harness` tests covering:
    1. `plugins_tab_creates_template_toggles_and_reloads`
    2. `history_and_repeater_right_click_plugin_actions_execute_and_apply_effects`

- [ ] **Step 1: Implement `views/plugins.rs` and wire menus in `mod.rs`, `sidebar.rs`, `history.rs`, `repeater.rs`**
- [ ] **Step 2: Add `cpui-test::Harness` behavioral tests in `workbench_harness.rs`**
- [ ] **Step 3: Run full verification gate + refresh visual screenshots**
  - Run: `mise exec rust@1.97.1 -- cargo check --all-targets && mise exec rust@1.97.1 -- cargo clippy --all-targets -- -D warnings && timeout 120 mise exec rust@1.97.1 -- cargo test`
  - Run: `FLOATSUITE_CAPTURE_DIR=/home/fb0sh/Projects/FloatSuite/tmp timeout 60 mise exec rust@1.97.1 -- cargo test -p floatsuite-app --test workbench_harness capture_visual_screenshots -- --ignored --nocapture`
- [ ] **Step 4: Commit**
  - `git commit -m "feat(app): add Plugins tab, right-click plugin actions, and UI harness tests"`

---

### Final Gate: Whole-Branch Code Review & Push
- Dispatch a fresh `research` subagent to review the entire diff against the spec and repo standards (`AGENTS.md`, `cpui-agent-handbook.md`), fix any findings, re-verify `cargo check`, `cargo clippy -- -D warnings`, and `cargo test`, and push to `origin/main`.
