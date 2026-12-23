# FloatSuite IDE MVP Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the FloatSuite Phase 1 MVP — a native Winc-style Rust desktop HTTP/HTTPS debugging IDE with folder-based workspaces, HTTP/HTTPS MITM Proxy + Intercept, persistent SQLite History, `.http`-backed Repeater, and an interactive PTY Terminal.

**Architecture:** Four-crate Cargo workspace separating headless protocol/storage/PTY engines (`floatsuite-core`, `floatsuite-proxy`, `floatsuite-terminal`) from the `cpui 0.4.3` desktop UI (`floatsuite-app`). Proxy and Repeater share a single raw HTTP/1.1 wire framing codec (`httparse` + `TcpStream`/`tokio-rustls`) to preserve exact header casing/order and body bytes; all blocking IO runs off the UI thread and wakes `cpui` via `Waker::wake()`.

**Tech Stack:** Rust `edition = "2024"` (MSRV `1.89`, local `rust@1.97.1` via `mise`), `cpui = "0.4.3"`, `cpui-test = "0.4.3"`, `tokio`, `tokio-rustls`, `rustls`, `rcgen`, `httparse`, `rusqlite` (bundled), `flate2`, `brotli`, `base64`, `portable-pty`, `vt100`, `crossbeam-channel`, `lru`, `serde`, `toml`, `dirs`, `arboard` (Linux Wayland clipboard).

**Spec:** `docs/superpowers/specs/2026-12-22-floatsuite-ide-mvp-design.md`

## Global Constraints

- Rust `edition = "2024"`, `rust-version = "1.89"`; root `Cargo.toml` MUST keep `[profile.dev.package."*"] opt-level = 2`.
- GUI uses `cpui = "0.4.3"` and `cpui-test = "0.4.3"`; strictly follow all 8 invariants in `docs/guides/cpui-agent-handbook.md` (state mutations only inside event branches, `ui.key` on dynamic lists, explicit scroll-axis sizing, zero idle `request_repaint()`, `Waker::wake()` from background threads, `.aria_label` or `ui.field` on icon-only/unlabeled controls).
- Core business logic (proxy, HTTP codec, storage, terminal) MUST remain completely independent of `cpui`.
- Raw HTTP wire fidelity: never normalize header casing, reorder headers, or alter raw body bytes unless `Auto Content-Length` is explicitly enabled and the user modified the request.
- History body cap is `10 MiB` (`truncated = true` when exceeded); UI inline editable text threshold is `512 KiB` (binary or `> 512 KiB` requests split into editable headers + immutable raw body preview); searchable decompressed response cap is `2 MiB`.
- Every task finishes green on `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.

## Review Focus

- **Keep-alive framing with `HEAD` / `204` / `304` + chunked responses**: A response with no body (`HEAD` request, `204`, `304`) followed by a chunked response on the same keep-alive socket must never mis-frame or bleed bytes into the next message (pinned in Task 1 & Task 5).
- **Non-UTF-8 binary request body round-trip (`0xFF 0x00 0xFE`)**: Saving to `.http`, reloading, or editing only headers in Repeater/Intercept must preserve exact raw body bytes with zero `U+FFFD` corruption (pinned in Task 2 & Task 8).
- **Oversized (`> 10 MiB`) request while Intercept is ON**: Proxy must automatically bypass Intercept and stream-forward the request without OOM/deadlock while logging `truncated = true` in History (pinned in Task 5).
- **Non-TLS `CONNECT` traffic and HTTP `101 Switching Protocols` upgrades**: Proxy must transparently tunnel bidirectional bytes when `CONNECT` first byte is not `0x16` or when upstream replies `101` (pinned in Task 5).
- **History substring search over `gzip`/`br` responses & turning Intercept OFF with queued items**: History content search must match substrings inside compressed JSON/text responses, and turning Intercept OFF must immediately release all pending queued connections without hang (pinned in Task 3 & Task 5).

---

## File Structure

- **Root**:
  - `.mise.toml` — pins `rust = "1.97.1"` for seamless `cargo` commands.
  - `Cargo.toml` — workspace definition, shared dependency versions, `[profile.dev.package."*"] opt-level = 2`.
  - `AGENTS.md` — update project summary line to reflect the FloatSuite HTTP debugging IDE positioning.
- **`crates/floatsuite-core/`**:
  - `Cargo.toml`, `src/lib.rs`
  - `src/http_wire.rs` — raw HTTP/1.1 request/response framing, header extraction, `Auto Content-Length`, dechunking, gzip/deflate/br decompression, JSON/text pretty formatting, `curl` export.
  - `src/http_file.rs` — `.http` file parser & serializer (`# @target`, `# @auto-content-length`, `# @body-encoding base64`).
  - `src/ca.rs` — global Root CA generation/load/export (`PEM`/`DER`) + LRU-cached dynamic per-host leaf certificate signer.
  - `src/storage.rs` — SQLite WAL `HistoryStore` (indexed metadata, lazy BLOB details, `≤ 2 MiB` decompressed search columns, `10 MiB` cap, async-friendly cancellation flag).
  - `src/workspace.rs` — folder workspace open/config/recent list, directory tree scanner, `.http` file creator.
  - `src/repeater.rs` — raw wire HTTP/1.1 + TLS replay client with timeout, cancellation token, and configurable upstream TLS verification.
- **`crates/floatsuite-proxy/`**:
  - `Cargo.toml`, `src/lib.rs`
  - `src/intercept.rs` — FIFO `InterceptController` with per-request `oneshot` decision channels and auto-flush on disable.
  - `src/server.rs` — Tokio HTTP/1.1 + HTTPS `CONNECT` MITM server using `floatsuite-core::http_wire` & `CaAuthority`, streaming `ProxyEvent`s + `Waker` callback.
- **`crates/floatsuite-terminal/`**:
  - `Cargo.toml`, `src/lib.rs` — `portable-pty` session + `vt100::Parser` grid snapshotter, ANSI color mapping, scrollback, resize, input encoding, wake hook.
- **`crates/floatsuite-app/`**:
  - `Cargo.toml`, `src/main.rs`, `src/lib.rs`
  - `src/actions.rs` — `cpui::actions!` command enum & `Keymap`.
  - `src/clipboard.rs` — Linux Wayland (`arboard`) + fallback clipboard helper.
  - `src/backend.rs` — background Tokio runtime + command/event channels + `cpui::Waker`.
  - `src/state.rs` — pure UI state structs for workspace, tabs, sidebar, proxy, history, repeater, file, terminal.
  - `src/views/mod.rs` — Winc-style workbench shell, unified tab bar, resizable bottom terminal drawer, status bar, welcome screen.
  - `src/views/sidebar.rs` — collapsible Winc sidebar (Files/Modules switcher, project dropdown, `ui.tree`, bottom collapsible Proxy card).
  - `src/views/proxy.rs` — Proxy tab view (listener controls, Intercept toggle, queue actions, split-safe editor).
  - `src/views/history.rs` — History tab view (filters, virtualized `ui.table`, context actions, split Request/Response inspector).
  - `src/views/repeater.rs` — Repeater tab view (target bar, Send/Cancel, Save, history stepper, split Request/Response panes).
  - `src/views/terminal.rs` — shared `ui.canvas` terminal grid widget.
  - `src/views/file_editor.rs` — plain text file tab view.
  - `tests/workbench_harness.rs` — `cpui-test::Harness` headless behavioral test suite.

---

### Task 1: Workspace Scaffold & Raw HTTP/1.1 Wire Codec

**Files:**
- Create: `.mise.toml`
- Create: `Cargo.toml`
- Modify: `AGENTS.md`
- Create: `crates/floatsuite-core/Cargo.toml`
- Create: `crates/floatsuite-core/src/lib.rs`
- Create: `crates/floatsuite-core/src/http_wire.rs`
- Create: `crates/floatsuite-proxy/Cargo.toml`, `crates/floatsuite-proxy/src/lib.rs` (empty stubs for workspace build)
- Create: `crates/floatsuite-terminal/Cargo.toml`, `crates/floatsuite-terminal/src/lib.rs` (empty stubs)
- Create: `crates/floatsuite-app/Cargo.toml`, `crates/floatsuite-app/src/lib.rs`, `crates/floatsuite-app/src/main.rs` (minimal stubs)

**Interfaces:**
- Produces (`floatsuite_core::http_wire`):
  - `pub const MAX_CAPTURE_BODY_BYTES: usize = 10 * 1024 * 1024;`
  - `pub const MAX_INLINE_EDIT_BYTES: usize = 512 * 1024;`
  - `pub enum RequestBody { Utf8(String), RawBytes(Vec<u8>) }`
  - `pub struct TargetEndpoint { pub scheme: String, pub host: String, pub port: u16 }`
  - `pub struct RawHttpRequest { pub raw_head: Vec<u8>, pub body: Vec<u8>, pub method: String, pub target: String, pub version: String, pub host_header: Option<String>, pub content_length: Option<usize>, pub is_chunked: bool, pub keep_alive: bool }`
  - `pub struct RawHttpResponse { pub raw_head: Vec<u8>, pub body: Vec<u8>, pub status_code: u16, pub reason: String, pub content_type: Option<String>, pub content_encoding: Option<String>, pub is_chunked: bool, pub keep_alive: bool, pub is_upgrade_101: bool, pub truncated: bool }`
  - `pub async fn read_raw_request<R: AsyncBufRead + Unpin>(reader: &mut R, max_body: usize) -> Result<Option<(RawHttpRequest, bool)>, WireError>` (returns `None` on clean EOF; tuple bool is `body_truncated`)
  - `pub async fn read_raw_response<R: AsyncBufRead + Unpin>(reader: &mut R, request_method: &str, max_body: usize) -> Result<RawHttpResponse, WireError>`
  - `pub fn parse_raw_head_bytes(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>), WireError>` (splits raw request into exact head bytes and body bytes)
  - `pub fn apply_auto_content_length(head: &str, body: &[u8], strip_chunked: bool) -> String`
  - `pub fn dechunk_bytes(chunked: &[u8]) -> Result<Vec<u8>, WireError>`
  - `pub fn decompress_body(body: &[u8], content_encoding: Option<&str>) -> Option<Vec<u8>>`
  - `pub fn format_pretty_message(raw_head: &[u8], body: &[u8], content_type: Option<&str>, content_encoding: Option<&str>) -> String`
  - `pub fn to_curl_command(target: &TargetEndpoint, req: &RawHttpRequest) -> String`

- [ ] **Step 1: Scaffold Cargo workspace, `.mise.toml`, and update `AGENTS.md` project summary**

Create `.mise.toml` with `[tools]\nrust = "1.97.1"\n`. Create root `Cargo.toml` declaring workspace members `crates/floatsuite-{core,proxy,terminal,app}`, shared workspace metadata (`edition = "2024"`, `rust-version = "1.89"`), `[profile.dev.package."*"] opt-level = 2`, and stub `Cargo.toml`/`src/lib.rs` for the four crates. Update line 3 of `AGENTS.md` to describe FloatSuite as a Winc-style HTTP/HTTPS debugging IDE built with `cpui 0.4.3`.

- [ ] **Step 2: Write failing tests in `crates/floatsuite-core/src/http_wire.rs`**

Add unit tests covering:
```rust
#[tokio::test]
async fn preserves_header_casing_order_and_handles_head_204_followed_by_chunked() {
    // 1) Request with custom header casing/order ("X-Custom-AbC" before "Host")
    //    parsed via read_raw_request retains exact raw_head byte sequence.
    // 2) Two back-to-back responses on one stream:
    //    First: "HTTP/1.1 204 No Content\r\nX-A: 1\r\n\r\n" (and HEAD with Content-Length: 999)
    //    Second: "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
    //    Assert first body is empty and second body dechunks cleanly to b"hello".
}

#[test]
fn auto_content_length_updates_without_reordering_or_lowercasing_headers() {
    // Input head has "X-Foo: bar\nContent-Length: 1\nHost: a.test"
    // Assert output preserves "X-Foo" casing/position, normalizes CRLF, sets Content-Length: 5,
    // and when strip_chunked=true removes Transfer-Encoding: chunked.
}

#[test]
fn decompress_and_pretty_prints_gzip_json_and_builds_curl() {
    // Gzip-compressed {"a":1} pretty-prints with indentation; to_curl_command emits valid curl.
}
```

- [ ] **Step 3: Run test to verify it fails**

Run: `cargo test -p floatsuite-core http_wire`
Expected: FAIL (unimplemented functions/types).

- [ ] **Step 4: Implement `crates/floatsuite-core/src/http_wire.rs`**

Implement the exact signatures in `Interfaces` using `httparse` for inspecting request/response framing headers while copying verbatim raw head bytes (`\r\n\r\n` boundary). Support `Content-Length`, `Transfer-Encoding: chunked`, `100-continue` interim skipping, `HEAD`/`204`/`304`/`1xx` zero-body rules, `101` upgrade detection, `flate2` (gzip/deflate) + `brotli` decompression, and `serde_json` pretty-printing.

- [ ] **Step 5: Run verification**

Run: `cargo check --all-targets && cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-core`
Expected: PASS, 0 warnings.

- [ ] **Step 6: Commit**

```bash
git add .mise.toml Cargo.toml AGENTS.md crates/
git commit -m "feat(core): scaffold workspace and implement raw HTTP/1.1 wire codec"
```

---

### Task 2: `.http` File Format, Folder Workspace & Root CA Manager

**Files:**
- Create: `crates/floatsuite-core/src/http_file.rs`
- Create: `crates/floatsuite-core/src/workspace.rs`
- Create: `crates/floatsuite-core/src/ca.rs`
- Modify: `crates/floatsuite-core/src/lib.rs`

**Interfaces:**
- Consumes: `http_wire::{TargetEndpoint, RequestBody, parse_raw_head_bytes}`
- Produces:
  - `floatsuite_core::http_file`:
    - `pub struct HttpFileDoc { pub target: TargetEndpoint, pub auto_content_length: bool, pub head_text: String, pub body: RequestBody }`
    - `pub fn parse_http_file(content: &str) -> Result<HttpFileDoc, HttpFileError>`
    - `pub fn serialize_http_file(doc: &HttpFileDoc) -> String`
    - `impl HttpFileDoc { pub fn is_inline_editable(&self) -> bool; pub fn to_wire_bytes(&self) -> Vec<u8>; }`
  - `floatsuite_core::workspace`:
    - `pub struct WorkspaceConfig { pub listen_addr: String, pub intercept_on_start: bool, pub strict_upstream_tls: bool, pub open_tabs: Vec<String> }`
    - `pub struct FileTreeNode { pub name: String, pub path: PathBuf, pub is_dir: bool, pub is_http_file: bool, pub children: Vec<FileTreeNode> }`
    - `pub struct Workspace { pub root: PathBuf, pub name: String, pub config: WorkspaceConfig }`
    - `impl Workspace { pub fn open(root: PathBuf) -> Result<Self, WorkspaceError>; pub fn history_db_path(&self) -> PathBuf; pub fn save_config(&self) -> Result<(), WorkspaceError>; pub fn scan_tree(&self) -> Result<Vec<FileTreeNode>, WorkspaceError>; pub fn create_repeater_file(&self, suggested_slug: &str, doc: &HttpFileDoc) -> Result<PathBuf, WorkspaceError>; }`
    - `pub struct RecentWorkspaces { pub paths: Vec<PathBuf> }` with `load(config_dir: &Path)` and `record_and_save(config_dir: &Path, path: PathBuf)`
  - `floatsuite_core::ca`:
    - `pub struct CaAuthority { ... }`
    - `impl CaAuthority { pub fn load_or_generate(ca_dir: &Path) -> Result<Self, CaError>; pub fn ca_cert_pem(&self) -> &str; pub fn ca_cert_der(&self) -> &[u8]; pub fn export_pem(&self, dest: &Path) -> Result<(), CaError>; pub fn export_der(&self, dest: &Path) -> Result<(), CaError>; pub fn server_config_for_host(&self, host: &str) -> Result<Arc<rustls::ServerConfig>, CaError>; }`

- [ ] **Step 1: Write failing tests for `http_file`, `workspace`, and `ca`**

Write unit tests asserting:
1. `http_file_roundtrip_utf8_and_binary_base64`: UTF-8 doc preserves exact header casing/order and plain body; binary body `vec![0xFF, 0x00, 0xFE, 0x01]` serializes as valid UTF-8 with `# @body-encoding base64` and parses back byte-for-byte equal with zero `U+FFFD`.
2. `workspace_open_creates_dot_floatsuite_scans_tree_and_generates_unique_http_files`: Opening a temp dir creates `.floatsuite/config.toml`, excludes `.floatsuite/` and `.git/` from `scan_tree`, marks `.http` files, and calling `create_repeater_file("POST-v1-login", &doc)` twice produces unique sequential files under `repeater/`.
3. `ca_generates_persists_exports_and_signs_cached_leaf_cert`: `CaAuthority::load_or_generate` creates `floatsuite-ca.crt` + `floatsuite-ca.key`, reloads identically on second call, exports PEM/DER, and `server_config_for_host("api.example.com")` succeeds and returns cached `Arc` on repeat call (also works for IP literal `"127.0.0.1"`).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-core`
Expected: FAIL.

- [ ] **Step 3: Implement `http_file.rs`, `workspace.rs`, and `ca.rs`**

- `http_file.rs`: Parse leading `# @target`, `# @auto-content-length`, `# @body-encoding base64` lines; fall back to `Host:` header if `# @target` omitted; encode non-UTF-8 bodies with `base64::engine::general_purpose::STANDARD`. `is_inline_editable()` returns `true` iff `matches!(self.body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)`.
- `workspace.rs`: Manage `<root>/.floatsuite/config.toml`, `<root>/.floatsuite/history.db`, `<root>/repeater/`, deterministic directory tree sorting (dirs first, then alphabetical), skipping `.git`, `.floatsuite`, `target`, `node_modules`.
- `ca.rs`: Use `rcgen` to generate an ECDSA P-256 Root CA (`FloatSuite Local Root CA`, `IsCa::Ca`), persist PEM files in `ca_dir`, sign leaf certs with `SubjectAltName` (DNS or IP) cached in `Mutex<LruCache<String, Arc<rustls::ServerConfig>>>` (capacity 256) advertising ALPN `b"http/1.1"`.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-core`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-core/
git commit -m "feat(core): add .http file format, folder workspace manager, and Root CA signer"
```

---

### Task 3: SQLite History Store & Decompressed Payload Search

**Files:**
- Create: `crates/floatsuite-core/src/storage.rs`
- Modify: `crates/floatsuite-core/src/lib.rs`

**Interfaces:**
- Consumes: `http_wire::decompress_body`
- Produces (`floatsuite_core::storage`):
  - `pub const MAX_SEARCH_DECOMPRESS_BYTES: usize = 2 * 1024 * 1024;`
  - `pub struct NewHistoryEntry { pub timestamp_ms: i64, pub scheme: String, pub host: String, pub port: u16, pub method: String, pub path: String, pub query: String, pub status_code: u16, pub mime_type: String, pub duration_ms: u64, pub tls: bool, pub edited: bool, pub truncated: bool, pub request_raw: Vec<u8>, pub response_raw: Vec<u8>, pub response_content_encoding: Option<String> }`
  - `pub struct HistorySummary { pub id: i64, pub timestamp_ms: i64, pub scheme: String, pub host: String, pub port: u16, pub method: String, pub path: String, pub status_code: u16, pub response_len: usize, pub mime_type: String, pub duration_ms: u64, pub tls: bool, pub edited: bool, pub truncated: bool }`
  - `pub struct HistoryDetail { pub summary: HistorySummary, pub request_raw: Vec<u8>, pub response_raw: Vec<u8>, pub response_content_encoding: Option<String> }`
  - `pub struct HistoryFilter { pub search: String, pub search_payload: bool, pub method: Option<String>, pub status_class: Option<u16>, pub hide_static: bool }`
  - `pub struct HistoryStore { ... }` (`Send + Sync` via internal `Mutex<rusqlite::Connection>` or dedicated connection)
  - `impl HistoryStore { pub fn open(db_path: &Path) -> Result<Self, StorageError>; pub fn insert(&self, entry: NewHistoryEntry) -> Result<HistorySummary, StorageError>; pub fn query_summaries(&self, filter: &HistoryFilter, cancel: Option<&AtomicBool>) -> Result<Vec<HistorySummary>, StorageError>; pub fn get_detail(&self, id: i64) -> Result<Option<HistoryDetail>, StorageError>; pub fn delete(&self, id: i64) -> Result<(), StorageError>; pub fn clear(&self) -> Result<(), StorageError>; pub fn count(&self) -> Result<usize, StorageError>; }`

- [ ] **Step 1: Write failing tests in `crates/floatsuite-core/src/storage.rs`**

Add unit tests asserting:
1. `insert_persists_across_reopen_and_loads_detail_lazily`: Insert entries, close & reopen `HistoryStore`, verify `query_summaries` returns metadata and `get_detail` returns exact raw bytes.
2. `payload_search_matches_inside_gzip_and_brotli_json_responses`: Insert an entry whose `response_raw` contains a gzip-compressed JSON body `{"secret_token":"needle_987"}` with `response_content_encoding: Some("gzip")`; query with `HistoryFilter { search: "needle_987", search_payload: true, .. }` and assert it matches; query with `search_payload: false` and assert it does not match.
3. `filter_by_method_status_class_static_assets_and_cancellation`: Verify `method: Some("POST")`, `status_class: Some(4)` (4xx), `hide_static: true` (hides `.css`/`.js`/`.png`/`.woff2`), and `cancel` flag returning `Err(StorageError::Cancelled)` when set.
4. `enforces_10mib_truncation_cap_and_clear_delete`: Insert >10 MiB blob -> stored truncated with `truncated = true`; `delete` removes one; `clear` empties table.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-core storage`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/floatsuite-core/src/storage.rs`**

Initialize SQLite with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;`. Create `history` table with indexed metadata columns (`timestamp_ms`, `method`, `status_code`, `host`) plus `request_raw BLOB`, `response_raw BLOB`, `request_search_text TEXT`, `response_search_text TEXT`. On `insert`, truncate raw payloads exceeding `MAX_CAPTURE_BODY_BYTES`, and for text-like MIME types (`text/*`, `application/json`, `application/xml`, `application/javascript`, `application/x-www-form-urlencoded`) up to `MAX_SEARCH_DECOMPRESS_BYTES`, decompress response body and populate `response_search_text`. Support case-insensitive substring `LIKE` filtering and check `cancel` via SQLite progress handler or row loop.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-core`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-core/
git commit -m "feat(core): implement SQLite WAL HistoryStore with decompressed payload search"
```

---

### Task 4: Repeater Raw Wire HTTP/HTTPS Client

**Files:**
- Create: `crates/floatsuite-core/src/repeater.rs`
- Modify: `crates/floatsuite-core/src/lib.rs`

**Interfaces:**
- Consumes: `http_wire::{TargetEndpoint, RawHttpResponse, read_raw_response, apply_auto_content_length, MAX_CAPTURE_BODY_BYTES}`, `http_file::HttpFileDoc`
- Produces (`floatsuite_core::repeater`):
  - `pub struct SendOptions { pub timeout: Duration, pub strict_tls: bool }` (default: `30s`, `strict_tls: false`)
  - `pub struct RepeaterOutcome { pub response: RawHttpResponse, pub duration_ms: u64 }`
  - `pub fn build_tls_client_config(strict_tls: bool) -> Arc<rustls::ClientConfig>` (shared with `floatsuite-proxy`!)
  - `pub async fn send_raw_request(target: &TargetEndpoint, raw_wire_bytes: &[u8], method: &str, opts: SendOptions, cancel: tokio::sync::watch::Receiver<bool>) -> Result<RepeaterOutcome, RepeaterError>`

- [ ] **Step 1: Write failing integration tests in `crates/floatsuite-core/src/repeater.rs`**

Add tokio tests against ephemeral local mock TCP & TLS servers (`127.0.0.1:0`):
1. `sends_exact_raw_bytes_preserving_header_casing_over_http`: Mock server captures exact bytes received on socket and verifies `"X-CaSe-Test: 1"` arrives verbatim before `"Host:"`, returning a chunked gzip response decoded cleanly into `RepeaterOutcome`.
2. `connects_to_self_signed_tls_server_when_strict_tls_false_and_rejects_when_true`: Spin up local TLS server using `CaAuthority::server_config_for_host("localhost")`; assert `strict_tls: false` succeeds and `strict_tls: true` returns TLS error.
3. `cancels_in_flight_request_promptly`: Mock server holds socket open; flipping `cancel` watch channel returns `Err(RepeaterError::Cancelled)` within 200ms.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-core repeater`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/floatsuite-core/src/repeater.rs`**

Implement `build_tls_client_config(strict_tls)` (using `rustls-platform-verifier` or `webpki-roots` for strict mode, and a custom `ServerCertVerifier` accepting self-signed/expired certs for relaxed debugging mode, ALPN `http/1.1`). Implement `send_raw_request` connecting via `TcpStream` (plus optional `tokio-rustls`), writing `raw_wire_bytes`, and reading response via `read_raw_response`, racing against both `tokio::time::timeout` and `cancel.changed()`.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-core`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-core/
git commit -m "feat(core): add raw wire HTTP/HTTPS Repeater client with TLS modes and cancellation"
```

---

### Task 5: Async HTTP/HTTPS MITM Proxy & Intercept Queue

**Files:**
- Modify: `crates/floatsuite-proxy/Cargo.toml`
- Create: `crates/floatsuite-proxy/src/intercept.rs`
- Create: `crates/floatsuite-proxy/src/server.rs`
- Modify: `crates/floatsuite-proxy/src/lib.rs`
- Create: `crates/floatsuite-proxy/tests/proxy_mitm.rs`

**Interfaces:**
- Consumes: `floatsuite_core::{http_wire::*, ca::CaAuthority, storage::{HistoryStore, HistorySummary, NewHistoryEntry}, repeater::build_tls_client_config}`
- Produces (`floatsuite_proxy`):
  - `pub struct InterceptedRequest { pub id: u64, pub target: TargetEndpoint, pub head_text: String, pub body: RequestBody, pub original_wire: Vec<u8>, pub was_chunked: bool }`
  - `pub enum InterceptDecision { ForwardOriginal, ForwardModified { head_text: String, body: RequestBody, auto_content_length: bool }, Drop }`
  - `pub struct InterceptController { ... }` (`Clone + Send + Sync`): `set_enabled(bool)` (auto-flushes all queued items with `ForwardOriginal` when set `false`), `is_enabled() -> bool`, `decide(id: u64, decision: InterceptDecision) -> bool`, `forward_all()`, `pending_ids() -> Vec<u64>`
  - `pub enum ProxyEvent { Started(SocketAddr), Stopped, Error(String), HistoryAdded(HistorySummary), InterceptQueued(InterceptedRequest), InterceptResolved(u64) }`
  - `pub struct ProxyConfig { pub listen_addr: String, pub strict_upstream_tls: bool }`
  - `pub struct ProxyHandle { pub listen_addr: SocketAddr, pub intercept: InterceptController, ... }` with `pub async fn stop(self)`
  - `pub async fn start_proxy(cfg: ProxyConfig, ca: Arc<CaAuthority>, store: Arc<HistoryStore>, events: Sender<ProxyEvent>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<ProxyHandle, ProxyError>`

- [ ] **Step 1: Write failing integration tests in `crates/floatsuite-proxy/tests/proxy_mitm.rs`**

Write end-to-end async tests exercising every critical path and Review Focus item:
1. `plain_http_capture_and_history_persistence`: Proxy forwards HTTP GET/POST to local mock server, preserves raw headers, writes `HistorySummary` + `HistoryDetail` into SQLite `HistoryStore`.
2. `https_connect_mitm_with_dynamic_leaf_cert`: Client connects via `CONNECT localhost:<port>`, performs TLS handshake trusting `ca.ca_cert_der()`, sends HTTP/1.1 requests over keep-alive (including `204` + chunked response), verifies decrypted traffic is captured in `HistoryStore`.
3. `intercept_modify_forward_drop_and_auto_flush_on_disable`: Enable Intercept, send 3 concurrent requests; modify #1's header (`X-Injected: yes`) + Forward (assert upstream receives it), Drop #2 (assert client gets connection closed), then call `intercept.set_enabled(false)` and assert #3 immediately forwards without hanging!
4. `oversized_request_bypasses_intercept_and_records_truncated`: With Intercept ON, send an 11 MiB POST body; assert proxy bypasses Intercept (no `InterceptQueued` emitted), streams full 11 MiB to upstream mock server, and logs `truncated = true` in History.
5. `non_tls_connect_and_http_101_upgrade_tunnel_transparently`:
   - Send `CONNECT` followed by raw `"PING\n"` (first byte != `0x16`) -> assert echo server replies `"PONG\n"` transparently.
   - Send HTTP `Upgrade: websocket` request where mock server replies `101 Switching Protocols` -> assert subsequent raw frames pass bidirectionally without HTTP parsing errors.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-proxy`
Expected: FAIL.

- [ ] **Step 3: Implement `intercept.rs` and `server.rs`**

- `intercept.rs`: FIFO `VecDeque` + `HashMap<u64, oneshot::Sender<InterceptDecision>>` behind `Mutex`; disabling Intercept drains all senders with `InterceptDecision::ForwardOriginal` and emits `InterceptResolved`.
- `server.rs`: Bind `TcpListener`, accept connections in spawned tasks with shutdown signal. Inspect initial line:
  - `CONNECT host:port`: reply `200 Connection Established\r\n\r\n`, peek 1 byte: if `!= 0x16`, tunnel `tokio::io::copy_bidirectional`; else accept TLS with `ca.server_config_for_host(host)` and run decrypted HTTP/1.1 loop.
  - Plain HTTP: rewrite absolute-form request target to origin-form, strip `Proxy-Connection`, run HTTP/1.1 loop.
  - On each request: if body exceeds `MAX_CAPTURE_BODY_BYTES`, stream-forward bypassing Intercept and log truncated entry; otherwise check `intercept.is_enabled()`, handle `ForwardOriginal` / `ForwardModified` (dechunk + optional `Auto Content-Length`) / `Drop`, forward to upstream, handle `101` upgrade passthrough, record to `HistoryStore`, emit `ProxyEvent` + call `wake()`.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-proxy`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-proxy/
git commit -m "feat(proxy): implement HTTP/HTTPS MITM proxy, Intercept queue, and tunnel fallbacks"
```

---

### Task 6: Interactive PTY Terminal Engine

**Files:**
- Modify: `crates/floatsuite-terminal/Cargo.toml`
- Modify: `crates/floatsuite-terminal/src/lib.rs`

**Interfaces:**
- Produces (`floatsuite_terminal`):
  - `pub struct TerminalConfig { pub cwd: PathBuf, pub rows: u16, pub cols: u16, pub shell: Option<String>, pub scrollback: usize }` (default scrollback: `2000`)
  - `pub enum TerminalColor { Default, Indexed(u8), Rgb(u8, u8, u8) }`
  - `pub struct TerminalCell { pub ch: char, pub fg: TerminalColor, pub bg: TerminalColor, pub bold: bool, pub inverse: bool }`
  - `pub struct TerminalSnapshot { pub rows: u16, pub cols: u16, pub cells: Vec<TerminalCell>, pub cursor: (u16, u16), pub cursor_visible: bool, pub scrollback_len: usize, pub exited: bool }`
  - `pub struct TerminalSession { ... }` (`Send + Sync`):
    - `pub fn spawn(cfg: TerminalConfig, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, TerminalError>`
    - `pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), TerminalError>`
    - `pub fn resize(&self, rows: u16, cols: u16) -> Result<(), TerminalError>`
    - `pub fn set_scrollback_offset(&self, offset: usize)`
    - `pub fn snapshot(&self) -> TerminalSnapshot`
    - `pub fn plain_text(&self) -> String`
    - `pub fn is_exited(&self) -> bool`

- [ ] **Step 1: Write failing tests in `crates/floatsuite-terminal/src/lib.rs`**

Write integration tests asserting:
1. `runs_shell_command_in_cwd_captures_ansi_color_and_exits`: Spawn a session in a temp dir, write `pwd && printf '\x1b[31mRED\x1b[0m\n' && exit\n`, wait (with bounded timeout) for `is_exited()`, verify `plain_text()` contains the temp dir path and `"RED"`, and verify the cell for `'R'` has indexed ANSI red foreground (`TerminalColor::Indexed(1)`).
2. `resize_updates_snapshot_dimensions`: Spawn session, call `resize(30, 100)`, assert `snapshot().rows == 30 && snapshot().cols == 100`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-terminal`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/floatsuite-terminal/src/lib.rs`**

Use `portable_pty::native_pty_system()` to open a PTY pair and spawn user's default shell (`$SHELL` on Unix, fallback `/bin/sh`; `powershell.exe`/`cmd.exe` on Windows) with `TERM=xterm-256color` and `cwd`. Spawn a background reader thread feeding bytes into `Arc<Mutex<vt100::Parser>>` and invoking `wake()` on each read chunk and on EOF/exit. Ensure `Drop` cleanly terminates child / closes master PTY so tests never leak processes.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-terminal`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-terminal/
git commit -m "feat(terminal): implement portable-pty and vt100 interactive terminal engine"
```

---

### Task 7: Winc-Style Workbench Shell, Backend Bridge, Sidebar, Status Bar & File/Terminal Views

**Files:**
- Modify: `crates/floatsuite-app/Cargo.toml`
- Create: `crates/floatsuite-app/src/actions.rs`
- Create: `crates/floatsuite-app/src/clipboard.rs`
- Create: `crates/floatsuite-app/src/backend.rs`
- Create: `crates/floatsuite-app/src/state.rs`
- Create: `crates/floatsuite-app/src/views/mod.rs`
- Create: `crates/floatsuite-app/src/views/sidebar.rs`
- Create: `crates/floatsuite-app/src/views/terminal.rs`
- Create: `crates/floatsuite-app/src/views/file_editor.rs`
- Modify: `crates/floatsuite-app/src/lib.rs`
- Modify: `crates/floatsuite-app/src/main.rs`

**Interfaces:**
- Consumes: `floatsuite_core::*`, `floatsuite_proxy::*`, `floatsuite_terminal::*`, `cpui` (`0.4.3`)
- Produces (`floatsuite_app`):
  - `pub struct FloatSuiteApp { ... }` implementing `cpui::App` with constructor `FloatSuiteApp::new_headless_for_test(workspace_dir: Option<PathBuf>)` and `FloatSuiteApp::new()`
  - `actions::Cmd` (`ToggleSidebar`, `ToggleBottomTerminal`, `SaveActiveTab`, `CloseActiveTab`, `SendRepeater`, `ToggleIntercept`, `OpenFolder`, `NewRepeater`, `NewTerminal`, `ExportCa`) + `build_keymap() -> cpui::Keymap`
  - `backend::BackendBridge` owning Tokio runtime, proxy handle, CA authority, `HistoryStore`, async query/repeater/terminal dispatchers, and draining `BackendEvent`s inside `App::update`
  - Winc-style workbench shell rendering:
    - Left collapsible resizable sidebar (`240px` default, `180..=420px`): top bar (`[◧]` collapse + Files/Modules icon toggle), `[FS] Project ▾ + ···` header, `ui.tree` folder view / module list, collapsible bottom `Proxy` summary card
    - Right unified tab bar (`History`, `Proxy •N`, `*.http` Repeater, plain `File`, `>_ Terminal`, `+` menu, `[⬓]` bottom terminal toggle)
    - Resizable bottom terminal drawer using shared `views::terminal::show_terminal_pane` (`ui.canvas` rendering `TerminalSnapshot`, keyboard -> VT bytes, scrollback, copy/paste)
    - Thin bottom status bar (`26px`) with Proxy status pill, Intercept badge, CA export (`ui.show_file_dialog` save PEM/DER), History count, Light/Dark theme switch, bottom terminal toggle, and Settings popover (`strict_upstream_tls` toggle & default listen address)
    - Welcome view when no folder is open (`打开文件夹...` + recent folders)

- [ ] **Step 1: Write failing `cpui-test::Harness` tests for the workbench shell**

Create `crates/floatsuite-app/tests/workbench_harness.rs` with initial tests:
```rust
#[test]
fn welcome_screen_shows_when_no_workspace_open() {
    let h = Harness::new(FloatSuiteApp::new_headless_for_test(None));
    assert!(h.find(Role::Button, "打开文件夹").is_some());
}

#[test]
fn sidebar_opens_http_and_text_files_toggles_collapse_and_bottom_terminal() {
    // Open temp workspace containing repeater/login.http and notes.md
    // 1) Click notes.md in tree -> opens File tab, edit & Save (mod-s) writes to disk
    // 2) Click Toggle Sidebar button -> sidebar hides; click again -> shows
    // 3) Click Bottom Terminal toggle -> terminal canvas appears
    // 4) Switch Sidebar to Modules mode -> Proxy/History entries visible
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p floatsuite-app --test workbench_harness`
Expected: FAIL.

- [ ] **Step 3: Implement `actions.rs`, `clipboard.rs`, `backend.rs`, `state.rs`, `views/{mod,sidebar,terminal,file_editor}.rs`, `lib.rs`, `main.rs`**

Ensure strict compliance with `docs/guides/cpui-agent-handbook.md`:
- Every icon-only button and unlabeled input has `.aria_label(...)` or `ui.field(...)`.
- All `ui.scroll()` containers specify explicit `.h_fill()` / `.max_h(...)` (and `.w_fill()` where needed).
- All dynamic tab/tree/list loops wrap items with `ui.key(stable_id, |ui| { ... })`.
- Default theme is Winc-inspired `Theme::light().with_base_color(BaseColor::Slate).with_accent(Color::hex(0x2563eb)).with_font_size(14.0).with_radius(6.0)`, with one-click toggle to matching `Theme::dark()`.
- Stub `views/proxy.rs`, `views/history.rs`, `views/repeater.rs` cleanly so Task 7 compiles and passes its shell/file/terminal tests independently.

- [ ] **Step 4: Run verification**

Run: `cargo clippy --all-targets -- -D warnings && cargo test -p floatsuite-app --test workbench_harness`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/floatsuite-app/
git commit -m "feat(app): build Winc-style cpui workbench shell, sidebar, terminal canvas, and backend bridge"
```

---

### Task 8: Proxy, History & Repeater Views + Full E2E Harness Verification

**Files:**
- Create: `crates/floatsuite-app/src/views/proxy.rs`
- Create: `crates/floatsuite-app/src/views/history.rs`
- Create: `crates/floatsuite-app/src/views/repeater.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`
- Modify: `crates/floatsuite-app/src/state.rs`
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`

**Interfaces:**
- Consumes: `state::*`, `backend::BackendBridge`, `floatsuite_core::{http_wire::*, http_file::*, storage::*}`, `floatsuite_proxy::*`
- Produces: Complete interactive Proxy, History, and Repeater tab views wired to `BackendBridge`:
  - **Proxy view**: Listen addr input, Start/Stop button, Intercept ON/OFF switch, `Auto Content-Length` toggle (default ON), queue badge, `Forward` / `Drop` / `Forward All` / `发送到 Repeater` / `导出 CA 证书`, read-only target bar, unified raw `textarea().mono()` for UTF-8 `≤ 512 KiB` OR split editable headers `textarea` + immutable raw body summary/hex preview for binary/`> 512 KiB`, idle proxy usage guide with one-click copy `HTTPS_PROXY` command.
  - **History view**: Search input + `搜索报文内容` checkbox, Method dropdown, Status class dropdown (`全部`/`2xx`/`3xx`/`4xx`/`5xx`), `隐藏静态资源` toggle, `清空历史` (`ui.alert_dialog` confirm), virtualized `ui.table` (`#`, `Host`, `Method`, `Path`, `Status`, `Length`, `MIME`, `Time`), row actions (`发送到 Repeater`, `复制为 curl`, `复制 URL`, `删除`), resizable bottom split Request/Response inspector with `Raw` / `Pretty` switcher and safe preview for binary/`> 512 KiB` payloads.
  - **Repeater view**: Target `Scheme` / `Host` / `Port` inputs, `发送` / `取消` (`mod-enter`), `保存` (`mod-s`), `Auto Content-Length` toggle (default ON), in-session response history stepper (`< n / total >`), status/time/size badges, resizable 50/50 split (left: unified or split-head/body request editor; right: `Raw` / `Pretty` / `Headers` response viewer + inline error card).

- [ ] **Step 1: Write failing `cpui-test::Harness` tests in `crates/floatsuite-app/tests/workbench_harness.rs`**

Add comprehensive headless UI behavior tests covering:
1. `history_filter_inspect_and_send_to_repeater_creates_http_file`: Inject History entries (including a POST JSON request and a `.png` static asset), toggle `隐藏静态资源` and filter by method/search, click row to inspect Request/Response (`Raw` & `Pretty`), click `发送到 Repeater`, assert a new `.http` file is created in `<workspace>/repeater/` and the active tab switches to that Repeater tab with populated target and raw request.
2. `proxy_intercept_queue_forward_drop_and_binary_split_protection`:
   - Enqueue a UTF-8 intercepted request -> verify `Proxy` tab badge shows `1`, edit header, click `Forward` -> verify `InterceptDecision::ForwardModified` emitted and queue clears.
   - Enqueue a binary body (`vec![0xFF, 0x00, 0xFE]`) intercepted request -> verify UI switches to split header-only editor with immutable binary body label, edit header, click `Forward` -> verify exact original binary body bytes are preserved intact (zero `U+FFFD` corruption).
   - Enqueue another request and click `Drop` -> verify `InterceptDecision::Drop` emitted.
3. `repeater_sends_request_to_local_mock_server_and_steps_session_history`: Open a `.http` Repeater tab pointing at an ephemeral local mock HTTP server, click `发送`, pump `Harness::advance` + `update` until response arrives, assert `200` badge and response body appear, send a second request and assert `< 2 / 2 >` history stepper navigates back to `< 1 / 2 >`, then press `mod-s` and assert `.http` file on disk is updated.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p floatsuite-app --test workbench_harness`
Expected: FAIL.

- [ ] **Step 3: Implement `views/proxy.rs`, `views/history.rs`, `views/repeater.rs`, and wire events in `state.rs` & `backend.rs`**

Implement all three views following CPUI handbook invariants (zero `format!` allocations in hot table rows via `format_args!`, `ui.table` virtualization, explicit scroll sizing, `ui.key` on dynamic elements, `.aria_label` on icon buttons, `alert_dialog` for Clear History, debounced/cancellable async History search on background DB thread).

- [ ] **Step 4: Run full workspace verification gate**

Run:
```bash
cargo check --all-targets && cargo clippy --all-targets -- -D warnings && cargo test
```
Expected: ALL workspace crates (`floatsuite-core`, `floatsuite-proxy`, `floatsuite-terminal`, `floatsuite-app`) compile cleanly with 0 warnings and 100% passing unit, integration, and `cpui-test::Harness` tests.

- [ ] **Step 5: Verify static CPUI redlines & commit**

Check:
- No unconditional `request_repaint()` calls anywhere in `crates/floatsuite-app/src/`.
- Every dynamic list/tab loop wrapped in `ui.key(...)`.
- Every `ui.scroll()` has explicit sizing.
- `[profile.dev.package."*"] opt-level = 2` present in root `Cargo.toml`.

```bash
git add crates/floatsuite-app/
git commit -m "feat(app): implement Proxy, History, and Repeater views with full Harness tests"
```
