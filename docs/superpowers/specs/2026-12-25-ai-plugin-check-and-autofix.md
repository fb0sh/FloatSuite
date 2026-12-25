# AI Plugin Verification, Diagnostics & One-Click Autofix

## Intent & Problem
When the built-in AI assistant creates or modifies a `.plugin` file via `write_file` / `edit_file`, it currently receives no feedback from QuickJS compilation, `manifest` validation, `render(ctx)` schema deserialization, or hook execution. Bugs such as returning `cells: [...]` (sequence) instead of `cells: { col: "..." }` (map) only surface when the user opens the plugin page and hits a red render-error banner.

## Approaches Considered
1. **Isolated sandbox dry-run verifier (Chosen)**: Compile and dry-run the plugin in a short-lived, memory-isolated `WorkerVm` backed by in-memory SQLite (`PluginDataStore::open_in_memory`) with optional synthetic `test_request` / `test_response` / `test_event`, plus a read-only live diagnostics tool against `PluginManager`.
   - *Why*: Catches syntax, manifest, empty-state `render(ctx)`, populated-state `render(ctx)` (after `onRequest`/`onResponse` populate `fs.state`/`fs.records`/`fs.db`), and `onEvent` errors deterministically with zero side effects on `<workspace>/.floatsuite/data.db`.
2. **Live-reload-only status inspection (Rejected)**: Only waiting for `PluginManager::reload` and reading `PluginStatus::Error`.
   - *Why*: Cannot test `onRequest` / `onResponse` / `onEvent`, cannot trigger `render(ctx)` unless the tab is open, and mutating live state during tests pollutes real project data.

## Design Summary
- **`floatsuite-core`**: Add `PluginDataStore::open_in_memory()` so isolated plugin checks support `fs.state`, `fs.global`, `fs.records`, `fs.globalRecords`, `fs.db`, and `fs.globalDb` completely in RAM.
- **`floatsuite-plugin`**:
  - Enhance `call_render_on_ns` serde error messages with a UTF-8-safe JSON excerpt around the failing column so both users and the AI pinpoint schema errors immediately.
  - Add `verify::check_plugin_source(...)` returning a structured `PluginCheckReport` covering compile/manifest, scope warnings, empty-state `render(ctx)`, optional `onRequest`/`onResponse` dry-runs + post-hook populated `render(ctx)`, optional `onEvent` + re-render, and captured `fs.log` output.
- **`floatsuite-app`**:
  - Add `check_plugin` and `get_plugin_diagnostics` to `ai_tools.rs` (backed by `PluginManager` + live `plugin_pages` render error snapshot on `AiWorkspaceContext`).
  - Update `AI_SYSTEM_PROMPT` to require `check_plugin` after every `.plugin` write/edit and self-fix until `ok: true`, and highlight `render(ctx)` schema rules (`rows[].id` string, `rows[].cells` object map).
  - Add a `交给 AI 修复` button on plugin compile-error and render-error banners in `views/plugin_page.rs` that opens the AI sidebar and sends the plugin path + exact error to initiate the read → edit → check loop.
