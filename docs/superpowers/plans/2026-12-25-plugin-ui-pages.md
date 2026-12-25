# FloatSuite `.plugin` Declarative UI Pages Implementation Plan

**Goal:** Support `.plugin` files (with JS syntax highlighting and full `.js` backwards compatibility) that open in a Winc `渲染 | 源码` dual-mode editor rendering interactive declarative plugin pages backed by QuickJS `render(ctx)` / `onEvent(eventId, payload, ctx)` and thread-safe `globalThis.fs.state`.

**Architecture:**
- `floatsuite-plugin` gains `PluginStateStore` (thread-safe per-plugin JSON state with 2 MiB ceiling + atomic `push` + change sink), `PluginUiPage` / `PluginUiNode` / `PluginEventOutcome` types (with 1000-node & 12-depth caps), `render` / `onEvent` invocation on `QuickJsWorkerPool` (200ms timeout), `.plugin` + `.js` discovery (`.plugin` wins on same-origin ID collision), and upgraded `.plugin` built-in templates.
- `floatsuite-core` updates `write_workspace_plugin` to accept `.plugin` and `.js` (defaulting extensionless names to `.plugin`).
- `floatsuite-app` bridges async `render_plugin_page` / `dispatch_plugin_ui_event` and `PluginStateChanged` notifications on `BackendBridge` (never running QuickJS on `App::ui`), renders `.plugin` / plugin-dir `.js` files through a new `views/plugin_page.rs` dual-mode host (`渲染 | 源码`), highlights `.plugin` as JavaScript in `views/syntax.rs`, and updates the AI system prompt & code block detector.

**Spec:** `docs/superpowers/specs/2026-12-25-plugin-ui-pages.md`

---

### Task 1: `PluginUiPage` Types & Thread-Safe `fs.state` Store
- Add `PluginUiPage`, `PluginUiNode`, `PluginUiContext`, `PluginUiSnapshot`, `PluginEventOutcome`, `PluginUiTone`, `PluginUiTableColumn`, `PluginUiTableRow`, `PluginUiRowAction`, `PluginUiOption`, `PluginUiKvItem`, `has_render_hook`, `has_event_hook` in `crates/floatsuite-plugin/src/types.rs`.
- Implement `PluginStateStore` + `StateChangeSink` and inject `globalThis.fs.state` (`get`, `set`, `delete`, `clear`, `keys`, `push`) in `crates/floatsuite-plugin/src/host_api.rs` with 2 MiB per-plugin cap.

### Task 2: QuickJS `render`/`onEvent` Runtime, `.plugin` Discovery & Templates
- Extend `PluginRuntime`, `QuickJsWorkerPool`, `WorkerVm`, and `PluginManager` with `invoke_render`, `invoke_event`, `render_plugin`, `dispatch_plugin_event`, `clear_plugin_state`, `clear_all_plugin_states`, and `set_state_change_sink`.
- Update `collect_plugin_files` in `manager.rs` to scan `.plugin` and `.js` (`.plugin` overrides `.js` within same origin).
- Update `write_workspace_plugin` in `floatsuite-core/src/workspace.rs` to preserve `.plugin` / `.js` and default extensionless names to `.plugin`.
- Upgrade `BUILTIN_TEMPLATES` in `templates.rs` to `api-signer.plugin` and `secret-scanner-decoder.plugin` with live `render` + `onEvent` + `fs.state` UI.
- Add unit tests in `floatsuite-plugin` covering `.plugin` > `.js` priority, `fs.state` concurrency/push/cap, `render` node limit, and `onEvent` + `setValues`.

### Task 3: Async Backend Bridge & App State
- Add `BackendEvent::PluginPageRendered`, `BackendEvent::PluginPageEventFinished`, `BackendEvent::PluginStateChanged` and `BackendBridge::render_plugin_page` / `dispatch_plugin_ui_event`.
- Wire `PluginManager::set_state_change_sink` in `BackendBridge::new_with_plugins_dir`.
- Add `PluginEditMode` (`Render` | `Source`) on `FileTabState`, `PluginPageState` map on `FloatSuiteApp`, auto-render on open/reload/state-change (only when visible and idle), and clear plugin states on workspace switch/close.

### Task 4: Winc Declarative Plugin Page Renderer & `渲染 | 源码` Dual-Mode Editor
- Create `crates/floatsuite-app/src/views/plugin_page.rs` rendering the slim `渲染 | 源码` header bar, dirty-source notice, compile error card, default overview page (when no `render` hook), and full declarative `PluginUiNode` tree (reusing `views/syntax.rs` for `code` and `views/markdown.rs` for `markdown`).
- Route `.plugin` and plugin-directory `.js` files through `show_plugin_file_editor` in `views/file_editor.rs` / `views/mod.rs`.
- Map `.plugin` → `SyntaxLang::JavaScript` in `views/syntax.rs` and `IconName::Plug` in `views/sidebar.rs` & `views/mod.rs`; add `[打开插件页面]` button in `views/plugins.rs`.

### Task 5: AI Assistant `.plugin` Integration
- Update `AI_SYSTEM_PROMPT`, `extract_ai_plugin_draft`, and `views/markdown.rs::detect_plugin_file` to default to `.plugin` while accepting explicit `.js`, teaching AI `render(ctx)`, `onEvent`, and `fs.state`.

### Task 6: Tests, Full Verification, Docs Sync & Push
- Update default-extension assertions and add `cpui-test::Harness` tests in `workbench_harness.rs` covering `.plugin` dual-mode open/toggle, JS syntax highlight, interactive `input` + `button` + `segmented` `onEvent` + `fs.state` live update + `copy`/`openRepeater`, hot-reload re-render on save, default overview page, and compile error card.
- Sync `.agents/specs/plugins.md` & `.agents/specs/workbench-and-files.md`.
- Run `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, commit, and push to `origin/main`.
