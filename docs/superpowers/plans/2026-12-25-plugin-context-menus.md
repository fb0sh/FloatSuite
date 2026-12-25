# Plugin Multi-Level Context Menus Implementation Plan

> **For agentic workers:** Implementing inline per user request ("可以 你先实现吧"). Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Enable QuickJS plugins to inject structured, position-aware multi-level right-click context menus across 10 FloatSuite surfaces with `ctx.selection`, `ctx.folder`, and `replaceProxy` support.

**Architecture:** Extend `floatsuite-plugin`'s `ActionTarget`, `PluginActionSpec`, `ActionContext`, and `ActionEffects` while preserving 100% backward compatibility with string `targets`; build a single reusable pure-Rust menu-tree builder and `cpui::Ui::submenu` renderer (`views/plugin_menu.rs`); wire all 10 right-click surfaces + Repeater toolbar dropdown + backend/state dispatch; upgrade built-in templates, AI system prompt, docs, and `cpui-test::Harness` tests.

**Tech Stack:** Rust 2024 (MSRV 1.89), `cpui 0.4.3` (`ui.context_menu`, `ui.submenu`, `ui.text_selection`), `rquickjs`, `cpui-test::Harness`.

**Spec:** `docs/superpowers/specs/2026-12-25-plugin-context-menus.md`

## Global Constraints

- Rust `edition = "2024"`, MSRV `1.89`, preserve `[profile.dev.package."*"] opt-level = 2`.
- Never execute QuickJS, SQLite, disk IO, or network calls inside `App::ui` / `App::paint`.
- Never place `.overflow_hidden()` on auto-height containers without explicit height; every `.icon_only()` button requires `.tooltip(...)`.
- Mandatory verification before completion: `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` + `cpui-test::Harness` behavioral tests.

## Review Focus

- `targets: ["proxy"]` + `requiresSelection: true` must appear ONLY on `ProxyRequest` (omitted on non-selection `Proxy` queue rows) and never duplicate when a plugin lists both `"proxy"` and `"proxy.request"`.
- Per-plugin `placement: "top"` quota (max 2) must count distinct top-level slots (`Group(first_seg)` or `Action(id)`) so 3+ actions under the same `group: ["编解码"]` stay together in 1 top-level slot.
- `replaceProxy` triggered asynchronously from a non-selected queue row must not overwrite unsaved `editor_dirty` edits on another row, and must gracefully skip if the target row was already forwarded/dropped.
- Deep or malformed `group` paths (empty segments, >3 levels, or >4 total submenu depth) must be sanitized and depth-capped without stack overflow or empty submenu titles.
- Existing `history_and_repeater_right_click_plugin_actions_execute_and_apply_effects` harness test must be updated cleanly if menu hierarchy wraps History actions under `插件 ▸`.

---

### Task 1: Extend `floatsuite-plugin` Action Contract & Parsing

**Files:**
- Modify: `crates/floatsuite-plugin/src/types.rs`
- Modify: `crates/floatsuite-plugin/src/quickjs.rs`
- Modify: `crates/floatsuite-plugin/src/manager.rs`
- Modify: `crates/floatsuite-plugin/src/lib.rs`

**Interfaces:**
- Produces:
  - `ActionTarget::{History, HistoryRequest, HistoryResponse, Proxy, ProxyRequest, Repeater, RepeaterResponse, File, Folder, Editor}` + `ActionTarget::supports_selection(self) -> bool` + `ActionTarget::is_dense_host_menu(self) -> bool` + `ActionTarget::as_js_str(self) -> &'static str`
  - `ActionPlacement::{Auto, PluginRoot, Top}`
  - `ActionTargetBinding { target, group, placement, title, order }`
  - `PluginActionSpec` extended with `bindings`, `group`, `placement`, `order`, `danger`, `separator_before`, `requires_selection` + `PluginActionSpec::resolve_for_target(&self, target: ActionTarget) -> Option<ResolvedPluginAction>`
  - `ActionFolderData { path, relative_path, name }`
  - `ActionContext` extended with `folder: Option<ActionFolderData>`, `selection: Option<String>`
  - `ActionEffects` extended with `replace_proxy: Option<RepeaterMutation>`
  - `PluginManager::actions_for_target(&self, target: ActionTarget) -> Vec<ResolvedPluginMenuAction>`

- [ ] **Step 1:** Update `types.rs` & re-exports in `lib.rs` with all new enums/structs and `ResolvedPluginAction` / `ResolvedPluginMenuAction`.
- [ ] **Step 2:** Update `quickjs.rs` to parse string & object `targets`, `group` (string or string[]), `placement`, `order`, `danger`, `separatorBefore`, `requiresSelection`, inject `ctx.selection` & `ctx.folder`, and extract `replaceProxy`.
- [ ] **Step 3:** Update `manager.rs` `actions_for_target` (handling `Proxy` → `ProxyRequest` fallback with explicit-override precedence, filtering `requires_selection` on non-selection targets).
- [ ] **Step 4:** Add unit tests in `floatsuite-plugin` covering all manifest parsing variants, fallback/dedup, `ctx.selection`/`ctx.folder`, and `replaceProxy`. Run `cargo test -p floatsuite-plugin`.

---

### Task 2: Build Shared Multi-Level Menu Builder & `cpui::Ui::submenu` Renderer

**Files:**
- Create: `crates/floatsuite-app/src/views/plugin_menu.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`

**Interfaces:**
- Consumes: `ActionTarget`, `ActionPlacement`, `ResolvedPluginMenuAction`
- Produces:
  - `PluginMenuInvocation { plugin_id, plugin_name, action_id, action_title }`
  - `PluginMenuNode::{Submenu { label, children, separator_before }, Item { label, invocation, danger, disabled, separator_before }}`
  - `build_plugin_menu_tree(target: ActionTarget, actions: &[ResolvedPluginMenuAction], has_selection: bool) -> Vec<PluginMenuNode>`
  - `show_plugin_menu_items(ui: &mut Ui<'_>, target: ActionTarget, actions: &[ResolvedPluginMenuAction], has_selection: bool, leading_separator: bool) -> Option<PluginMenuInvocation>`

- [ ] **Step 1:** Implement `build_plugin_menu_tree` with dense vs debug default hierarchy, single-action `"{plugin_name} · {title}"` flattening, per-plugin distinct-slot `Top` cap (max 2), shared top-level `group` merging, depth cap (max 4), stable `(order, original_index)` sorting, and orphan leading-separator suppression.
- [ ] **Step 2:** Implement `show_plugin_menu_items` recursively using `ui.submenu(label).icon(IconName::Plug).children(...)` and `ui.menu_item(...)` (with `.danger()` and `.disabled(...)`).
- [ ] **Step 3:** Add comprehensive unit tests in `plugin_menu.rs` covering every rule above.

---

### Task 3: Wire Backend & App State for Proxy, Folder, Editor & Selection Actions

**Files:**
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/src/state.rs`

**Interfaces:**
- Produces:
  - `BackendEvent::PluginActionFinished` extended with `proxy_req_id: Option<u64>`
  - `FloatSuiteApp::plugin_actions_for_target(&self, target: ActionTarget) -> Vec<ResolvedPluginMenuAction>`
  - `FloatSuiteApp::trigger_history_plugin_action(..., target: ActionTarget, selection: Option<String>)`
  - `FloatSuiteApp::trigger_proxy_plugin_action(req_id, target, selection, inv)`
  - `FloatSuiteApp::trigger_repeater_plugin_action(tab_id, rep_id, target, selection, inv)`
  - `FloatSuiteApp::trigger_folder_plugin_action(path, inv)`
  - `FloatSuiteApp::trigger_editor_plugin_action(file_id, selection, inv)`
  - `apply_proxy_mutation(req_id, mutation)` enforcing dirty-editor safety & missing-row notice.

- [ ] **Step 1:** Extend `BackendBridge` (`run_plugin_action` / `run_file_plugin_action` / `run_folder_plugin_action`) with `proxy_req_id: Option<u64>`.
- [ ] **Step 2:** Update `FloatSuiteApp` action dispatchers and `apply_plugin_action_effects` to handle `replace_proxy` safely.

---

### Task 4: Wire All 10 Right-Click Surfaces in Views

**Files:**
- Modify: `crates/floatsuite-app/src/views/history.rs` (`History`, `HistoryRequest`, `HistoryResponse`)
- Modify: `crates/floatsuite-app/src/views/proxy.rs` (`Proxy`, `ProxyRequest`)
- Modify: `crates/floatsuite-app/src/views/repeater.rs` (`Repeater`, `RepeaterResponse`, toolbar dropdown)
- Modify: `crates/floatsuite-app/src/views/sidebar.rs` (`File`, `Folder`)
- Modify: `crates/floatsuite-app/src/views/file_editor.rs` (`Editor` + `selection`)
- Modify: `crates/floatsuite-app/src/views/plugin_page.rs` (pass updated `show_code_canvas` signature if needed)

- [ ] **Step 1:** Wire `views/history.rs` (row menu + Request/Response textarea context menus with `ui.text_selection` + built-in Copy).
- [ ] **Step 2:** Wire `views/proxy.rs` (queue row menu + Raw/Head textarea context menus with `ui.text_selection`).
- [ ] **Step 3:** Wire `views/repeater.rs` (request/head/response textarea context menus with `ui.text_selection` + toolbar dropdown).
- [ ] **Step 4:** Wire `views/sidebar.rs` (file & folder context menus) and `views/file_editor.rs` (editor canvas context menu with `ordered_selection`).

---

### Task 5: Upgrade Templates, AI System Prompt, Docs & Full Verification

**Files:**
- Modify: `crates/floatsuite-plugin/src/templates.rs`
- Modify: `crates/floatsuite-app/src/state.rs` (`AI_SYSTEM_PROMPT`)
- Modify: `.agents/specs/plugins.md`
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`

- [ ] **Step 1:** Upgrade `api-signer.plugin` (add `proxy` target + `replaceProxy`) and `secret-scanner-decoder.plugin` (add `group: ["编解码"]` / `group: ["导出脚本"]` + `editor` / `history.response` / `repeater.response` with `requiresSelection: true`).
- [ ] **Step 2:** Update `AI_SYSTEM_PROMPT` and `.agents/specs/plugins.md`.
- [ ] **Step 3:** Update existing `history_and_repeater_right_click_plugin_actions_execute_and_apply_effects` and add new `cpui-test::Harness` tests verifying multi-level submenus in History/Proxy/Repeater/Folder/Editor, `ctx.selection`, and `replaceProxy` (including dirty-editor protection).
- [ ] **Step 4:** Run `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, commit, and push to `origin/main`.
