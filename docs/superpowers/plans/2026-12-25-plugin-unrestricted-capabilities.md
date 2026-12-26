# FloatSuite 插件全能扩展与后台任务引擎 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Expand FloatSuite's QuickJS-NG plugin runtime into an unrestricted, high-concurrency active security testing & debugging platform (`fs.http`/`fetch`/`fs.net`/`fs.dns`, `fs.task` + `onTask` background engine, `fs.exec`/`fs.shell`/`fs.file`/`fs.env`, `fs.history`, live `fs.notify`/`fs.clipboard`/`fs.repeater`/`fs.terminal`, and expanded crypto/encoding/compression/HTTP utilities) with `DryRun` protection during AI `check_plugin`.

**Architecture:** `floatsuite-plugin` isolates workloads across three dedicated thread pools — a Fast lane (`onRequest`/`onResponse` 200ms, `render` 500ms), an Interactive lane (`onEvent`/`onAction` 30s), and a 4-thread `PluginTaskPool` (`onTask` up to 30min) — backed by a shared 4-thread Tokio runtime for non-blocking network I/O and `fs.http.batch` concurrency. Every blocking native API clamps its timeout to the active invocation's deadline and checks a shared cancellation flag, while `floatsuite-app` attaches live `HistoryStore`, `workspace_root`, `proxy_addr`, `ClipboardProvider`, and `HostEventSink` without ever performing I/O on the GUI thread.

**Tech Stack:** Rust `edition = "2024"` (MSRV `1.89`), `rquickjs 0.15`, `tokio 1.55`, `tokio-rustls 0.26`, `rustls 0.23`, `httparse 1.10`, `flate2 1.1`, `brotli 8`, `rusqlite 0.37`, `arboard 3`, `cpui 0.4.3`, `cpui-test 0.4.3`.

**Spec:** [2026-12-25-plugin-unrestricted-capabilities-design.md](../specs/2026-12-25-plugin-unrestricted-capabilities-design.md)

## Global Constraints

- Rust `edition = "2024"`, MSRV `1.89`; preserve `[profile.dev.package."*"] opt-level = 2` in root `Cargo.toml`.
- Strict unidirectional crate dependency graph: `floatsuite-core` <- `floatsuite-plugin` <- `floatsuite-proxy` <- `floatsuite-app`; never introduce `cpui` outside `floatsuite-app`.
- Zero disk I/O, network requests, SQLite queries, or QuickJS execution inside `App::ui` or `App::paint`.
- Zero new external crates outside root `[workspace.dependencies]`.
- `cpui-test::Harness` tests must run cleanly in headless Linux CI without touching the host OS clipboard or external network.
- All code changes must pass `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace`.

## Review Focus

1. **Blocking native call inside `onRequest` (200ms) or cancelled `onTask`**: calling `fs.sleep(5000)`, `fs.http.get` against a blackhole/stalled socket, or `fs.exec("sleep", ["10"])` must abort within the hook's remaining deadline or immediately upon `fs.task.cancel(id)` / plugin reload without leaking child processes or hanging workers.
2. **Side-effect / network call inside `render(ctx)`**: calling `fs.http.get`, `fs.exec`, `fs.sleep`, `fs.notify`, `fs.repeater.open`, or `fs.terminal.run` during `render(ctx)` must throw an explicit error instead of executing on every UI repaint.
3. **`proxy: true` self-proxy deadlock & recursion**: a plugin sending `fs.http.get(..., { proxy: true })` while Proxy Intercept is enabled and an `onRequest` hook matches `*` must NOT stall in Intercept or recursively trigger `onRequest`/`onResponse`, and must strip `X-FloatSuite-Plugin-Internal` before reaching upstream; when proxy is stopped, `proxy: true` must throw a clear error.
4. **Malformed/binary/oversized network responses and `fs.http.batch` partial failures**: non-UTF-8 binary bodies, gzip/brotli bodies, connection refusals, and `stopOnMatch` early-cancellation must return structured items without crashing the batch or truncating `bodyBytes`.
5. **Lifecycle teardown & `DryRun` isolation**: disabling/reloading a plugin or switching workspaces must cancel in-flight `onTask` jobs and stop stale progress updates; `check_plugin_source` (`DryRun`) must never hit real sockets, spawn real OS commands, or mutate real files on disk.

---

### Task 1: Core History Mutations, Repeater Connect Overrides & Proxy Internal Bypass

**Files:**
- Modify: `crates/floatsuite-core/src/storage.rs`
- Modify: `crates/floatsuite-core/src/repeater.rs`
- Modify: `crates/floatsuite-proxy/src/server.rs`
- Test: `crates/floatsuite-core/src/storage.rs`, `crates/floatsuite-core/src/repeater.rs`, `crates/floatsuite-proxy/tests/proxy_mitm.rs`

**Interfaces:**
- Produces:
  - `floatsuite_core::storage::HistoryStore::update_tags(&self, id: i64, tags: &[String]) -> Result<bool, StorageError>`
  - `floatsuite_core::storage::HistoryStore::add_tag(&self, id: i64, tag: &str) -> Result<bool, StorageError>`
  - `floatsuite_core::storage::HistoryStore::update_note(&self, id: i64, note: &str) -> Result<bool, StorageError>`
  - `floatsuite_core::repeater::SendOptions` extended with `connect_host: Option<String>` and `sni_override: Option<String>` (defaulting to `None`; `SendOptions` changes from `Copy` to `Clone`)
  - `floatsuite_proxy::server::PLUGIN_INTERNAL_HEADER: &str = "X-FloatSuite-Plugin-Internal"` — stripped before upstream send, bypasses Intercept & plugin hooks while still persisting to `HistoryStore`.

- [ ] **Step 1: Write failing tests for `HistoryStore::{update_tags, add_tag, update_note}`, `SendOptions` connect/SNI override, and proxy internal bypass**
  - In `crates/floatsuite-core/src/storage.rs` tests: `update_tags_add_tag_and_update_note_persist_and_deduplicate` asserting `add_tag` deduplicates, `update_tags` replaces cleanly, `update_note` updates note, and unknown `id` returns `Ok(false)`.
  - In `crates/floatsuite-core/src/repeater.rs` tests: `send_raw_request_respects_connect_host_override` connecting to `127.0.0.1` while keeping `TargetEndpoint.host = "example.internal"` and verifying the upstream receives `Host: example.internal`.
  - In `crates/floatsuite-proxy/tests/proxy_mitm.rs`: `plugin_internal_header_bypasses_intercept_and_hooks_and_is_stripped_upstream` with Intercept enabled and a `*` `onRequest` hook asserting the request completes immediately, upstream does NOT see `X-FloatSuite-Plugin-Internal`, plugin hook hit count stays `0`, and `HistoryStore` records the exchange.

- [ ] **Step 2: Run targeted tests to verify they fail**
  - Run: `cargo test -p floatsuite-core update_tags_add_tag_and_update_note && cargo test -p floatsuite-proxy plugin_internal_header_bypasses`
  - Expected: FAIL (compile error — methods/fields/constant not yet defined).

- [ ] **Step 3: Implement `HistoryStore` mutation methods, `SendOptions` overrides, and proxy bypass**
  - `crates/floatsuite-core/src/storage.rs`: Implement `update_tags`, `add_tag`, `update_note` reusing existing tag serialization format (`join_tags`/`parse_tags`).
  - `crates/floatsuite-core/src/repeater.rs`: Add `pub connect_host: Option<String>` and `pub sni_override: Option<String>` to `SendOptions` (derive `Clone`, keep `Default`), update TCP connect address and TLS `ServerName` resolution to honor them; fix any call sites passing `SendOptions` by value if needed.
  - `crates/floatsuite-proxy/src/server.rs`: Define `pub const PLUGIN_INTERNAL_HEADER: &str = "X-FloatSuite-Plugin-Internal";`, detect case-insensitively on parsed incoming requests, strip the header line(s) from the forwarded request head, and when present skip Intercept queue & `onRequest`/`onResponse` plugin dispatch while still recording into `HistoryStore`.

- [ ] **Step 4: Run tests and clippy for `floatsuite-core` and `floatsuite-proxy`**
  - Run: `cargo test -p floatsuite-core -p floatsuite-proxy && cargo clippy -p floatsuite-core -p floatsuite-proxy --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-core crates/floatsuite-proxy`
  - `git commit -m "feat(core,proxy): add HistoryStore tag/note mutations, connect/SNI overrides, and internal proxy bypass"`

---

### Task 2: Host Services, Invocation Context, Limits & Fast/Interactive Pool Isolation (`floatsuite-plugin`)

**Files:**
- Modify: `crates/floatsuite-plugin/Cargo.toml`
- Modify: `crates/floatsuite-plugin/src/host_api.rs`
- Modify: `crates/floatsuite-plugin/src/pool.rs`
- Modify: `crates/floatsuite-plugin/src/quickjs.rs`
- Modify: `crates/floatsuite-plugin/src/manager.rs`
- Modify: `crates/floatsuite-plugin/src/lib.rs`

**Interfaces:**
- Consumes: `floatsuite_core::storage::HistoryStore` (Task 1)
- Produces:
  - `PluginHostMode { Live, DryRun }`
  - `PluginHostEvent { Notify { plugin_id, message, tone }, CopyClipboard { text }, OpenRepeater(NewRepeaterSpec), RunTerminal(SendToTerminalSpec), HistoryChanged }`
  - `HostEventSink = Arc<dyn Fn(PluginHostEvent) + Send + Sync>`
  - `ClipboardProvider` trait (`read_text(&self) -> Result<Option<String>, String>`, `write_text(&self, text: &str) -> Result<(), String>`) + `SystemClipboardProvider` (via `arboard`) + `MemoryClipboardProvider`
  - `HookKind { Load, Request, Response, Render, Event, Action, Task }`
  - `ActiveInvocationContext` (cloneable per-worker handle holding `plugin_id`, `hook_kind`, `deadline: Instant`, `cancel: Arc<AtomicBool>`, with `remaining_timeout(&self, requested_ms: u64) -> Result<Duration, String>`, `is_cancelled(&self) -> bool`, `ensure_not_render(&self, api: &str) -> Result<(), String>`)
  - `PluginStateStore` methods: `set_mode`, `mode`, `attach_history_store`, `history_store`, `set_workspace_root`, `workspace_root`, `set_proxy_addr`, `proxy_addr`, `set_host_event_sink`, `emit_host_event`, `set_clipboard_provider`, `clipboard_provider`, `dry_run_file_overlay`
  - `PluginManager` forwarding setters: `set_history_store`, `set_workspace_root`, `set_proxy_addr`, `set_host_event_sink`, `set_clipboard_provider`
  - `QuickJsWorkerPool` split into Fast lane (`Request`/`Response`/`Render`, `2..=6` threads) and Interactive lane (`Event`/`Action`, `2` threads); timeouts: `PROXY_HOOK_TIMEOUT_MS = 200`, `RENDER_TIMEOUT_MS = 500`, `INTERACTIVE_TIMEOUT_MS = 30_000`; `VM_MEMORY_LIMIT_BYTES = 128 MiB`, `VM_STACK_LIMIT_BYTES = 1 MiB`, `MAX_PLUGIN_STATE_BYTES = 16 MiB`, `MAX_PLUGIN_BUNDLE_FILE_BYTES = 16 MiB`, `fs.db` 20_000 rows / 5000ms.

- [ ] **Step 1: Write failing tests for pool isolation, `render()` guard, and invocation deadline clamping**
  - In `crates/floatsuite-plugin/src/pool.rs` / `quickjs.rs` tests:
    - `interactive_lane_does_not_starve_fast_proxy_and_render_lane`: verify `QuickJsWorkerPool` routes `Event`/`Action` separately from `Request`/`Response`/`Render`.
    - `active_invocation_context_clamps_timeout_and_blocks_render_side_effects`: unit test `ActiveInvocationContext::remaining_timeout`, `is_cancelled`, and `ensure_not_render`.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p floatsuite-plugin active_invocation_context`
  - Expected: FAIL (types/methods not defined).

- [ ] **Step 3: Wire dependencies, `PluginHostMode` / `PluginHostEvent` / `ClipboardProvider` / `ActiveInvocationContext`, raised limits, and Fast/Interactive pool split**
  - `crates/floatsuite-plugin/Cargo.toml`: Add workspace deps `tokio = { workspace = true, features = ["rt-multi-thread", "net", "time", "io-util", "sync"] }`, `tokio-rustls.workspace = true`, `rustls.workspace = true`, `brotli.workspace = true`, `httparse.workspace = true`, `arboard.workspace = true`.
  - `crates/floatsuite-core/src/plugin_data.rs`: Raise `MAX_PLUGIN_SQL_ROWS` to `20_000` and `MAX_PLUGIN_SQL_TIMEOUT_MS` to `5_000` (if defined there; keep existing tests green).
  - `crates/floatsuite-plugin/src/host_api.rs`: Implement `PluginHostMode`, `PluginHostEvent`, `HostEventSink`, `ClipboardProvider` (`SystemClipboardProvider` & `MemoryClipboardProvider`), `HookKind`, `ActiveInvocationContext` (replacing bare `ActivePluginTag`), and getters/setters on `PluginStateStore`. Raise state/bundle limits to `16 MiB`.
  - `crates/floatsuite-plugin/src/quickjs.rs`: Update `WorkerVm` to hold `ActiveInvocationContext`, raise VM limits (`128 MiB` / `1 MiB`), update hook timeouts (`200ms` / `500ms` / `30_000ms`), set `HookKind` & `deadline` before each invocation and clear after.
  - `crates/floatsuite-plugin/src/pool.rs`: Maintain two `Sender<WorkItem>` channels (`fast_tx` with `2..=6` threads, `interactive_tx` with `2` threads) and route `Request`/`Response`/`Render` to `fast_tx`, `Action`/`Event` to `interactive_tx`.
  - `crates/floatsuite-plugin/src/manager.rs` & `lib.rs`: Expose the new setter methods and public types.

- [ ] **Step 4: Run tests and clippy**
  - Run: `cargo test -p floatsuite-core -p floatsuite-plugin && cargo clippy -p floatsuite-core -p floatsuite-plugin --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-core crates/floatsuite-plugin`
  - `git commit -m "feat(plugin): split fast/interactive QuickJS pools, raise VM/storage limits, and add host service context"`

---

### Task 3: Active Network APIs (`fs.http`, `fetch`, `fs.net`, `fs.dns`)

**Files:**
- Create: `crates/floatsuite-plugin/src/net_api.rs`
- Modify: `crates/floatsuite-plugin/src/host_api.rs`
- Modify: `crates/floatsuite-plugin/src/lib.rs`

**Interfaces:**
- Consumes: `ActiveInvocationContext`, `PluginStateStore`, `PluginHostMode`, `floatsuite_core::repeater::{send_raw_request, SendOptions, build_tls_client_config}`, `floatsuite_core::http_wire::decompress_body_prefix`, `floatsuite_core::storage::HistoryStore` (Tasks 1–2)
- Produces:
  - `pub(crate) fn shared_tokio_runtime() -> &'static tokio::runtime::Runtime`
  - `pub(crate) fn install_net_api(ctx: &Ctx<'_>, fs_obj: &Object<'_>, inv: ActiveInvocationContext, state: PluginStateStore) -> rquickjs::Result<()>` injecting:
    - `fs.http.{request, get, post, put, delete, head, patch, options, raw, batch}`
    - `globalThis.fetch(url, init?)` (Promise-returning compatibility wrapper over `fs.http.request`)
    - `fs.net.{tcpSend, tlsSend, udpSend, probePort}`
    - `fs.dns.lookup(host)`

- [ ] **Step 1: Write failing tests in `crates/floatsuite-plugin/src/net_api.rs`**
  - `http_request_raw_redirect_gzip_binary_and_record_to_history`: spins up a local Tokio TCP HTTP test server handling `/ok`, `/redirect` (302 -> `/final`), `/gzip` (gzip-encoded JSON), `/bin` (non-UTF-8 bytes `[0xAC, 0xED, 0x00, 0x05]`), and verifies `fs.http.get`, `followRedirects`, `fs.http.raw` (preserving custom header casing), `fetch()`, `bodyBytes` intact for binary, and `recordToHistory: true` inserts into an in-memory/temp `HistoryStore` and emits `PluginHostEvent::HistoryChanged`.
  - `http_batch_runs_concurrently_streams_on_result_and_stops_on_match`: fires 20 requests against a local server with `concurrency: 6`, verifies both declarative `stopOnMatch: { status: 200, bodyIncludes: "HIT" }` and JS predicate `(res, idx) => ...` cancel remaining items cleanly (`error: "cancelled"`) and partial connection errors return `{ ok: false, status: 0, error: ... }` without crashing the batch.
  - `net_tcp_tls_udp_probe_and_dns_work_locally`: spins up local TCP echo/banner, UDP echo, and verifies `fs.net.tcpSend`, `fs.net.probePort` (open vs closed), `fs.net.udpSend`, and `fs.dns.lookup("localhost")`.
  - `net_apis_enforce_render_guard_proxy_stopped_error_deadline_and_dry_run`: verifies `fs.http.get` throws inside `render()`, `proxy: true` throws when `proxy_addr` is `None`, stalled socket aborts within deadline, and `DryRun` returns synthetic `200 OK` (`x-floatsuite-dry-run: 1`) without opening a socket.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p floatsuite-plugin net_api`
  - Expected: FAIL (module not defined).

- [ ] **Step 3: Implement `crates/floatsuite-plugin/src/net_api.rs` and wire into `host_api.rs`**
  - Implement `shared_tokio_runtime()` via `OnceLock<tokio::runtime::Runtime>` (4 worker threads, thread name `floatsuite-plugin-net`).
  - Implement HTTP request builder (URL parsing, `json`/`body` UTF-8 & `Uint8Array`, `autoContentLength`, optional HTTP proxy absolute-form & HTTPS `CONNECT`, `X-FloatSuite-Plugin-Internal: 1` when `proxy: true`, redirect loop up to `maxRedirects`, gzip/deflate/brotli decompression, `recordToHistory` write + `HistoryChanged` event).
  - Implement `fs.http.batch` using Tokio `Semaphore` + `JoinSet` sending `(idx, RawHttpResult)` over `crossbeam_channel` back to the QuickJS thread so `onResult(res, idx)` and `stopOnMatch` (bool / filter object / JS fn) run safely on QuickJS while flipping a shared `AtomicBool` to abort remaining in-flight futures immediately.
  - Implement `fs.net.{tcpSend, tlsSend, udpSend, probePort}` (extracting lightweight DER Subject/Issuer/SAN/Validity summary from peer TLS cert when available) and `fs.dns.lookup`.
  - Implement `DryRun` synthetic responses and `render()` guard on every network entry point; register `globalThis.fetch` JS shim.

- [ ] **Step 4: Run tests and clippy**
  - Run: `cargo test -p floatsuite-plugin && cargo clippy -p floatsuite-plugin --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-plugin`
  - `git commit -m "feat(plugin): add active fs.http/batch/raw, fetch, fs.net TCP/TLS/UDP, and fs.dns APIs"`

---

### Task 4: Unrestricted Local System, File, History, Host-Action & Utility APIs

**Files:**
- Create: `crates/floatsuite-plugin/src/sys_api.rs`
- Create: `crates/floatsuite-plugin/src/util_api.rs`
- Modify: `crates/floatsuite-plugin/src/host_api.rs`
- Modify: `crates/floatsuite-plugin/src/lib.rs`

**Interfaces:**
- Consumes: `ActiveInvocationContext`, `PluginStateStore`, `PluginHostEvent`, `ClipboardProvider`, `HistoryStore` (Tasks 1–2)
- Produces:
  - `sys_api::install_sys_api`: `fs.exec`, `fs.shell`, `fs.file.{readText, readBytes, readLines, readJson, writeText, writeBytes, appendText, exists, stat, list, mkdir, remove}`, `fs.env.{get, all, workspaceDir, pluginDir, proxyAddr, os, arch}`, `fs.sleep(ms)`.
  - `util_api::install_util_api`: extends `fs.compress` (`deflate`/`inflate`/`brotliCompress`/`brotliDecompress`), `fs.encoding` (`urlEncode`/`urlDecode`/`htmlEncode`/`htmlDecode`/`unicodeEncode`/`unicodeDecode`/`jwtDecode`), `fs.crypto` (`hmacSha1`/`hmacSha512`/`pbkdf2Sha256`/`murmur3`/`uuid`/`randomString`), and adds `fs.httpUtil` (`parseUrl`/`parseQuery`/`buildQuery`/`parseCookies`/`parseSetCookie`/`parseRawHttp`/`buildRawHttp`).
  - `host_api.rs`: adds `fs.history.{query, get, count, addTag, setTags, setNote}`, `fs.notify(message, tone?)`, `fs.clipboard.{read, write}`, `fs.repeater.open(spec)`, `fs.terminal.run(command, opts?)` (all with `render()` guard on side-effecting calls).

- [ ] **Step 1: Write failing tests for `sys_api`, `util_api`, `fs.history`, and immediate host actions**
  - `sys_api` tests:
    - `exec_shell_respects_timeout_kills_child_and_dry_run_mocks`: runs a fast echo command, verifies `stdout`/`code`, runs a slow command with `timeoutMs: 120` verifying `timedOut: true` & fast return, and verifies `DryRun` never spawns a real process.
    - `file_and_env_read_write_live_and_isolate_writes_in_dry_run`: reads/writes/appends/lists/stats/removes files in tempdir in `Live` mode; verifies `DryRun` writes go into memory overlay without modifying disk.
    - `sleep_aborts_promptly_on_cancel_and_throws_in_render`: verifies cancel flag wakes `fs.sleep(5000)` in <100ms and `render()` throws.
  - `util_api` tests:
    - `compress_encoding_crypto_and_http_util_round_trip`: verifies deflate/brotli round-trip, URL/HTML/Unicode/JWT decode, `murmur3` known vector (Shodan favicon hash), `pbkdf2Sha256`, `uuid`, `randomString`, `parseUrl`/`parseRawHttp`/`buildRawHttp`.
  - `host_api` tests:
    - `history_clipboard_notify_repeater_and_terminal_host_apis_work_and_guard_render`: verifies `fs.history.{query, get, count, addTag, setTags, setNote}` against a real temp `HistoryStore`, verifies `fs.clipboard.{write, read}` against `MemoryClipboardProvider`, verifies `fs.notify`/`fs.repeater.open`/`fs.terminal.run` emit expected `PluginHostEvent`s, and verifies all side-effecting APIs throw inside `render()`.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p floatsuite-plugin sys_api`
  - Expected: FAIL (modules/APIs not defined).

- [ ] **Step 3: Implement `sys_api.rs`, `util_api.rs`, and `fs.history` / host-action bindings in `host_api.rs`**
  - `sys_api.rs`: Spawn child with piped stdin/stdout/stderr, reader threads capped at `maxOutputBytes`, poll `try_wait()` every 15ms checking deadline + `cancel` -> `child.kill()` + `child.wait()`. Resolve paths supporting `~/`, absolute paths, and relative-to-workspace (fallback plugin dir). Cap single file I/O at `64 MiB`.
  - `util_api.rs`: Pure-Rust implementations using `flate2`, `brotli`, `hmac`, `sha1`, `sha2`, `rand`, `httparse`, and standard 32-bit MurmurHash3 x86 (`seed = 0`).
  - `host_api.rs`: Wire `fs.history.*` directly to `HistoryStore` (decompressed body + raw bytes + parsed headers), emit `PluginHostEvent::HistoryChanged` on tag/note writes; wire `fs.notify`, `fs.clipboard`, `fs.repeater.open`, `fs.terminal.run`.

- [ ] **Step 4: Run tests and clippy**
  - Run: `cargo test -p floatsuite-plugin && cargo clippy -p floatsuite-plugin --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-plugin`
  - `git commit -m "feat(plugin): add fs.exec/shell/file/env/sleep, fs.history, live host actions, and crypto/encoding/httpUtil"`

---

### Task 5: Background Task Engine (`fs.task` + `onTask` + `ctx.tasks` + `DryRun` Verification)

**Files:**
- Create: `crates/floatsuite-plugin/src/tasks.rs`
- Modify: `crates/floatsuite-plugin/src/types.rs`
- Modify: `crates/floatsuite-plugin/src/runtime.rs`
- Modify: `crates/floatsuite-plugin/src/quickjs.rs`
- Modify: `crates/floatsuite-plugin/src/host_api.rs`
- Modify: `crates/floatsuite-plugin/src/manager.rs`
- Modify: `crates/floatsuite-plugin/src/verify.rs`
- Modify: `crates/floatsuite-plugin/src/lib.rs`

**Interfaces:**
- Consumes: `WorkerVm`, `PluginStateStore`, `StateChangeSink`, `ActiveInvocationContext`, `CompiledPlugin` (Tasks 2–4)
- Produces:
  - `PluginTaskStatus { Queued, Running, Done, Error, Cancelled }`
  - `PluginTaskSummary { id, plugin_id, name, title, status, progress, total, message, created_at_ms, started_at_ms, finished_at_ms, error, result }`
  - `PluginUiContext.tasks: Vec<PluginTaskSummary>` (injected into `render(ctx)` as `ctx.tasks`)
  - `CompiledPlugin.has_task_hook: bool`
  - `PluginTaskManager` (4-thread `PluginTaskPool`, 8 in-flight per-plugin cap, 64 global queue cap, 50 finished history cap, `dedupeKey`, throttled 120ms progress `StateChangeSink` wake, `cancel_plugin(id)`, `cancel_all()`, `list_for_plugin(id)`)
  - `fs.task.{spawn, list, get, cancel, cancelAll, clearFinished}`
  - `export function onTask(name, payload, task)` (`task = { id, name, title, progress(done, total, msg?), isCancelled(), log(msg) }`)
  - `PluginCheckReport.task_checks: Vec<TaskCheckSummary>` & `PluginHooksSummary.on_task: bool` in `verify.rs`.

- [ ] **Step 1: Write failing tests for background task lifecycle, deduplication, cancellation on reload/disable, and `check_plugin` `DryRun` task check**
  - In `crates/floatsuite-plugin/src/tasks.rs` / `manager.rs`:
    - `task_spawn_runs_in_background_updates_progress_dedupes_and_cancels_on_reload`: passive `onRequest` calls `fs.task.spawn("scan", { host }, { dedupeKey: host })` twice -> returns same task ID; `onTask` runs asynchronously, reports `task.progress(1, 2, "probing")`, writes to `fs.state`, finishes with result visible in `fs.task.list()` and `render(ctx).tasks`; a long-running task spawned before `reload()` or `set_disabled(id, true)` is cancelled promptly (`status == Cancelled`).
    - `disabled_plugin_cancels_existing_tasks_but_allows_manual_on_event_spawn`: verifies `set_disabled(id, true)` cancels running tasks while manual `invoke_event` on its UI tab can still spawn a task.
  - In `crates/floatsuite-plugin/src/verify.rs`:
    - `check_plugin_dry_runs_spawned_on_task_and_isolates_network_exec_and_files`: plugin calling `fs.task.spawn`, `fs.http.get`, `fs.exec`, and `fs.file.writeText` passes `check_plugin_source` cleanly with `task_checks` populated and zero disk/network side effects.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p floatsuite-plugin task_spawn_runs_in_background`
  - Expected: FAIL (module/APIs not defined).

- [ ] **Step 3: Implement `tasks.rs`, `invoke_task`, `fs.task.*`, `manager.rs` lifecycle cancellation, and `verify.rs` `DryRun` + `onTask` check**
  - `types.rs` / `runtime.rs`: Add `PluginTaskStatus`, `PluginTaskSummary`, `PluginUiContext.tasks`, `CompiledPlugin.has_task_hook`.
  - `tasks.rs`: Implement `PluginTaskManager` with 4 dedicated worker threads (each owning its own `WorkerVm`), plugin lookup closure/handle from `PluginManager` registry, quota checks (8 in-flight/plugin, 64 global), `dedupeKey`, throttled `StateChangeSink` notification (>=120ms on progress, immediate on status transition), and `DryRun` capture queue so `verify.rs` can drain and synchronously dry-run spawned tasks (500ms timeout).
  - `quickjs.rs`: Extract `has_task_hook` in `inspect_esm_plugin`, add `WorkerVm::invoke_task(...)`, serialize `ctx.tasks` into `render(ctx)` and `onEvent(..., ctx)`.
  - `host_api.rs`: Install `fs.task.*` bound to `PluginStateStore`'s `PluginTaskManager` handle (enforce `render()` guard on `spawn`/`cancel`/`cancelAll`/`clearFinished`; `list`/`get` remain readable in `render()`).
  - `manager.rs`: Construct `PluginTaskManager` in `PluginManager::new`, attach to `state_store`, wire `reload_inner`, `set_disabled`, and `clear_all_plugin_states` to cancel affected tasks, and populate `ctx.tasks` when building `PluginUiContext` for `render_plugin_page` / `dispatch_plugin_event`.
  - `verify.rs`: Set `state_store.set_mode(PluginHostMode::DryRun)` + `MemoryClipboardProvider`, capture & dry-run any `onTask` spawned during `onRequest`/`onResponse`/`onEvent` (and if `has_task_hook` is true but no task was spawned, optionally note or dry-run cleanly), record `task_checks` & `hooks.on_task`.

- [ ] **Step 4: Run tests and clippy**
  - Run: `cargo test -p floatsuite-plugin && cargo clippy -p floatsuite-plugin --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-plugin`
  - `git commit -m "feat(plugin): add PluginTaskPool background task engine (fs.task + onTask) and DryRun verification"`

---

### Task 6: App Integration, Live Host Events, Toast/Clipboard Wiring & AI System Prompt

**Files:**
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/src/state.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`
- Modify: `.agents/specs/plugins.md`

**Interfaces:**
- Consumes: `PluginManager::{set_history_store, set_workspace_root, set_proxy_addr, set_host_event_sink, set_clipboard_provider}`, `PluginHostEvent`, `MemoryClipboardProvider`, `SystemClipboardProvider` (Tasks 2–5)
- Produces:
  - `BackendEvent::PluginHost(PluginHostEvent)` routed from `PluginManager` -> `BackendBridge` -> `FloatSuiteApp::poll_backend`
  - `FloatSuiteApp::pending_toasts: VecDeque<(String, cpui::Tone)>` drained in `views/mod.rs::show_workbench` via `ui.toast(msg)`
  - Updated `AI_SYSTEM_PROMPT` documenting all new unrestricted `fs.*` APIs, `onTask`, `ctx.tasks`, and `render()` purity rule.

- [ ] **Step 1: Write failing unit test for `AI_SYSTEM_PROMPT` coverage and `PluginHostEvent` handling in `crates/floatsuite-app/src/state.rs`**
  - Extend `ai_system_prompt_covers_all_plugin_hooks_and_host_apis` to assert presence of `fs.http.batch`, `fetch`, `fs.net.tcpSend`, `fs.dns.lookup`, `fs.task.spawn`, `onTask`, `fs.exec`, `fs.shell`, `fs.file`, `fs.env`, `fs.history`, `fs.notify`, `fs.clipboard`, `fs.repeater.open`, `fs.terminal.run`, `fs.httpUtil`, `murmur3`, and `render()`.
  - Add `apply_plugin_host_event_queues_toast_opens_repeater_and_runs_terminal` verifying `PluginHostEvent::{Notify, CopyClipboard, OpenRepeater, RunTerminal, HistoryChanged}` update app state cleanly.

- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p floatsuite-app ai_system_prompt_covers_all_plugin_hooks_and_host_apis`
  - Expected: FAIL (new APIs missing from `AI_SYSTEM_PROMPT`).

- [ ] **Step 3: Wire `backend.rs`, `state.rs`, `views/mod.rs`, and update `.agents/specs/plugins.md`**
  - `backend.rs`: Add `BackendEvent::PluginHost(PluginHostEvent)`. When initializing `PluginManager`, attach `HostEventSink` (sending `BackendEvent::PluginHost` + `waker.wake()`) and `ClipboardProvider` (`MemoryClipboardProvider` when headless, `SystemClipboardProvider` otherwise). Sync `plugin_manager.set_history_store`, `set_workspace_root`, and `set_proxy_addr` whenever workspace opens/closes or proxy starts/stops.
  - `state.rs`: Handle `BackendEvent::PluginHost` in `poll_backend` (queue toast + set `status_message` on `Notify`, set `pending_clipboard_text` on `CopyClipboard`, call `open_repeater_from_plugin` on `OpenRepeater`, `send_to_terminal` on `RunTerminal`, refresh history summaries on `HistoryChanged`). Update `AI_SYSTEM_PROMPT` concisely and completely with all new APIs and best practices (`onTask` for active probes, `fs.http.batch` for scanning, `recordToHistory: true` for logging).
  - `views/mod.rs`: Drain `app.pending_toasts` at the top of `show_workbench` and emit `ui.toast(msg)` with the mapped `cpui::Tone`.
  - `.agents/specs/plugins.md`: Update plugin spec doc to reflect `.plugin/` bundle directories and the new unrestricted host APIs + background task engine.

- [ ] **Step 4: Run unit tests and clippy**
  - Run: `cargo test -p floatsuite-app --lib && cargo clippy -p floatsuite-app --all-targets -- -D warnings`
  - Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  - `git add crates/floatsuite-app .agents/specs/plugins.md`
  - `git commit -m "feat(app): wire plugin host events, toasts, history/proxy context, and update AI plugin prompt"`

---

### Task 7: End-to-End `cpui-test::Harness` Verification & Full Workspace Quality Gate

**Files:**
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`

**Interfaces:**
- Consumes: All Tasks 1–6

- [ ] **Step 1: Add end-to-end `cpui-test::Harness` test `plugin_active_http_batch_background_task_history_and_dry_run_check`**
  - Spins up a local Tokio/std TCP HTTP test server in the test.
  - Creates a `.plugin/` bundle in workspace `.floatsuite/plugins/active-probe.plugin/index.js` that:
    - On button click (`onEvent`), calls `fs.task.spawn("probe", { port }, { dedupeKey: "probe" })`.
    - In `onTask`, runs `fs.http.batch` with `recordToHistory: true`, updates `task.progress`, saves findings to `fs.state`, queries `fs.history.query()`, calls `fs.notify("探测完成", "success")`, and writes a report via `fs.file.writeText("probe-report.txt", ...)`.
    - In `render(ctx)`, displays `ctx.tasks` progress & findings table.
  - Opens the plugin tab in `Harness`, clicks the probe button, polls frames until the background task finishes, and asserts:
    - Findings appear in the rendered plugin table UI.
    - `probe-report.txt` exists on disk in workspace.
    - `HistoryStore` contains the recorded active probe request.
    - `status_message` reflects `"探测完成"`.
    - Running `check_plugin_source` on the exact same plugin passes in `DryRun` mode without touching the server or writing `probe-report.txt` again.

- [ ] **Step 2: Run full workspace verification suite**
  - Run: `cargo check --all-targets && cargo clippy --all-targets -- -D warnings && cargo test --workspace`
  - Expected: 0 errors, 0 warnings, all tests pass.

- [ ] **Step 3: Commit & push**
  - `git add docs/superpowers/specs/2026-12-25-plugin-unrestricted-capabilities-design.md docs/superpowers/plans/2026-12-25-plugin-unrestricted-capabilities.md crates/floatsuite-app/tests/workbench_harness.rs`
  - `git commit -m "test(app): add end-to-end Harness coverage for active plugin HTTP, background tasks, history, and DryRun"`
  - `git push origin main`
