# FloatSuite AI Assistant, Shortcut Migration & Unified Settings Implementation Plan

> **For agentic workers:** Implementing inline task-by-task with TDD/verification at every stage.

**Goal:** Relocate the AI sidebar toggle to the bottom-right status bar bound to `Mod+R` (plus `Mod+,` for Settings), rebuild the AI Assistant panel with SSE streaming, collapsible reasoning, Markdown + Winc syntax-highlighted code cards, and an integrated floating composer with active-flow context attachment, and introduce a unified two-column Winc Settings tab (`TabKind::Settings`) that shares upgraded form renderers with `.floatsuite/config/*.toml`.

**Architecture:**
- `floatsuite-core/src/repeater.rs` gains a raw streaming HTTP/1.1 helper (`stream_raw_request`) reusing existing TCP/TLS connection setup so `floatsuite-app/src/backend.rs` can stream SSE `delta.content` / `delta.reasoning_content` with cancellation (`watch::Sender<bool>`) and JSON fallback, plus timed `test_ai_connection`.
- `floatsuite-app/src/views/markdown.rs` provides a zero-dependency Markdown block/inline parser + renderer backed by `cpui::Ui::rich_text().selectable()` and `views/syntax.rs` highlighting.
- `floatsuite-app/src/views/settings.rs` implements both the two-column `TabKind::Settings` page and reusable value-driven form renderers shared with `views/toml_editor.rs`.

**Tech Stack:** Rust 2024 (MSRV 1.89), `cpui 0.4.3`, `cpui-test 0.4.3`, `tokio`, `tokio-rustls`, `serde_json`, `toml`.

**Spec:** `docs/superpowers/specs/2026-12-24-ai-chat-and-settings-redesign.md`

## Global Constraints
- Rust `edition = "2024"`, MSRV `1.89`, preserve `[profile.dev.package."*"] opt-level = 2`.
- Zero disk/network IO in `App::ui` or `App::paint`; all async completions wake UI via `Waker::wake()`.
- Every dynamic list wrapped in `ui.key(stable_id, ...)`; every `ui.scroll()` has explicit scroll-axis sizing; every icon/input control has `.aria_label(...)` or `ui.field(...)`.
- No idle `ui.request_repaint()`.
- Delivery verification: `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (including `cpui-test::Harness` behavioral tests).

## Review Focus
1. **SSE chunked framing & split UTF-8/line boundaries**: Chunked HTTP/1.1 responses whose `data: {...}\n` lines or multi-byte Chinese UTF-8 characters split across TCP/chunk reads must reassemble cleanly without corruption or dropped tokens (covered in Task 2 unit test).
2. **Non-streaming gateway fallback**: Upstreams returning `application/json` despite `"stream": true` must parse cleanly as a single assistant message (covered in Task 2 & Task 6 tests).
3. **Provider preset switch without leaking API key**: Clicking `DeepSeek` / `Ollama` preset in Settings must update only the uncommitted form draft and MUST NOT write `ai.toml` or send `GET /models` with the previous provider's `api_key` (covered in Task 5 & Task 6 tests).
4. **Dirty `.toml` tab protection**: Opening `.floatsuite/config/ai.toml` with unsaved edits and opening `Settings` must warn instead of silently overwriting, while `.toml` Visual mode retains buffered save semantics (covered in Task 5 & Task 6 tests).
5. **Cross-platform terminal `Mod+R` arbitration & no-workspace Settings**: `Cmd::ToggleAiPanel.active_in_terminal()` must be `cfg!(target_os = "macos")` so Linux/Windows terminal `Ctrl+R` is not hijacked; opening Settings with `workspace == None` must render cleanly without panicking (covered in Task 1 & Task 6 tests).

---

### Task 1: Status Bar AI Toggle & `Mod+R` / `Mod+,` Shortcuts
**Files:**
- Modify: `crates/floatsuite-app/src/actions.rs`
- Modify: `crates/floatsuite-app/src/state.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`

**Interfaces:**
- Produces: `Cmd::ToggleAiPanel`, `Cmd::OpenSettings`, `SettingsSection`, `TabKind::Settings`, `FloatSuiteApp::open_settings_tab(SettingsSection)`.

- [ ] Add `Cmd::ToggleAiPanel = "toggle_ai_panel"` (`mod-r`, `active_in_terminal = cfg!(target_os = "macos")`) and `Cmd::OpenSettings = "open_settings"` (`mod-,`, `active_in_terminal = true`) in `actions.rs`.
- [ ] Move `切换 AI 面板` button from `show_tab_bar` to `show_status_bar` (between bottom terminal and settings icons) with active accent pill styling and dynamic shortcut tooltip.
- [ ] Add `TabKind::Settings` + `SettingsSection` enum (`Ai`, `Proxy`, `Workbench`, `Plugins`) in `state.rs`, wire `handle_command` for `ToggleAiPanel` (sets `ai.focus_input_requested = true` on open) and `OpenSettings`.
- [ ] Run `cargo check --all-targets`.

### Task 2: Backend SSE Streaming, Cancellation & Timed Connection Test
**Files:**
- Modify: `crates/floatsuite-core/src/repeater.rs`
- Modify: `crates/floatsuite-app/src/backend.rs`
- Modify: `crates/floatsuite-app/src/state.rs`

**Interfaces:**
- Produces:
  - `floatsuite_core::repeater::connect_and_write_raw(...)` or `stream_http_response(...)`
  - `BackendEvent::AiChatDelta { request_id: u64, content: String, reasoning: String }`
  - `BackendEvent::AiChatFinished { request_id: u64, result: Result<(), String> }`
  - `BackendEvent::AiConnectionTested { request_id: u64, result: Result<(Vec<String>, u64), String> }`
  - `Backend::cancel_ai_chat()`, `Backend::test_ai_connection(...)`

- [ ] Implement HTTP/1.1 streaming response reader (handling headers, `Transfer-Encoding: chunked`, and plain/content-length bodies) with SSE `data:` line parsing and JSON fallback, plus `watch::Sender<bool>` cancellation.
- [ ] Write unit tests for SSE streaming across split chunk boundaries, `reasoning_content` extraction, non-streaming JSON fallback, and cancellation.
- [ ] Update `AiChatMessage` (`reasoning`, `thinking_secs`, `reasoning_expanded`, `context_label`) and `AiState` (`thinking_started_at`, `attached_context`, `focus_input_requested`, `connection_test_*`, `send_ai_message`, `stop_ai_chat`, `regenerate_last_ai_message`, `attach_active_context`).
- [ ] Run `cargo test -p floatsuite-core -p floatsuite-app --lib`.

### Task 3: Lightweight Markdown & Winc Syntax-Highlighted Code Renderer
**Files:**
- Create: `crates/floatsuite-app/src/views/markdown.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`

**Interfaces:**
- Produces:
  - `parse_markdown(src: &str) -> Vec<MdBlock>` (headings, paragraphs, bullet/ordered lists, blockquotes, horizontal rules, fenced code blocks including unclosed streaming fences)
  - `show_markdown(ui, id_prefix, src, clipboard, &mut Option<MarkdownAction>)` with `MarkdownAction::CopyCode(String)` and `MarkdownAction::SavePlugin { file_name: String, source: String }`

- [ ] Implement block & inline Markdown parser with unit tests (including unclosed streaming code fences, plugin directive detection, inline bold/italic/code/links).
- [ ] Render prose via `ui.rich_text::<()>(...).selectable()` and code blocks via `syntax::highlight_line` + `token_style` inside a Winc code card with language badge, `[复制]`, and `[保存为插件]` (for FloatSuite JS plugins).

### Task 4: Redesigned Winc AI Assistant Sidebar
**Files:**
- Modify: `crates/floatsuite-app/src/views/ai_sidebar.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`
- Modify: `crates/floatsuite-app/src/state.rs`

**Interfaces:**
- Consumes: `views/markdown.rs`, `AiState` streaming & context fields, `FloatSuiteApp::open_settings_tab(SettingsSection::Ai)`.

- [ ] Implement slim 1-row header (`AI 助手` + `清空` / `AI 设置` / `收起`), removing stacked model dropdown & permanent `models.dev 未收录` banner.
- [ ] Implement centered empty state with 3 domain-authentic starter prompt chips.
- [ ] Implement editorial conversation stream: right-aligned compact user bubble with optional context chip; open-surface assistant reply with collapsible thinking block, Markdown/highlighted code cards, and subtle `[复制]` / `[重新生成]` footer.
- [ ] Implement unified floating Composer dock: optional removable context chip, borderless multiline input (auto-focused when opened, `Mod+Enter` or `Enter` send), inline toolbar with compact Model Picker popover (search + refresh + `models.dev` info strip), compact Reasoning Effort selector, `[+ 引用当前流量]` button, and `[发送]` / `[停止]` button.

### Task 5: Unified Winc Settings Tab & Shared `.toml` Forms
**Files:**
- Create: `crates/floatsuite-app/src/views/settings.rs`
- Modify: `crates/floatsuite-app/src/views/toml_editor.rs`
- Modify: `crates/floatsuite-app/src/views/mod.rs`
- Modify: `crates/floatsuite-app/src/state.rs`

**Interfaces:**
- Consumes: `TabKind::Settings`, `SettingsSection`, `Backend::test_ai_connection`.
- Produces: `views/settings.rs::show_settings_tab(...)` and shared form renderers (`show_ai_config_form`, `show_proxy_config_form`, `show_workbench_config_form`, `show_plugins_config_form`) consumed by `views/toml_editor.rs`.

- [ ] Implement `TabKind::Settings` two-column Winc view (left 188pt nav rail with 4 sections + `查看源码`, right scrollable 680pt canvas).
- [ ] Build AI Settings form: provider presets (draft-only until save/test — zero API key leak), password-masked API Key with show/hide toggle, `[测试连接并拉取模型]` with latency & model count feedback, filterable/creatable model `combobox`, compact `models.dev` capability strip, `ui.segmented` reasoning effort, max_tokens with auto reset, collapsible `models.dev` URL advanced section.
- [ ] Build Proxy, Workbench (theme toggle + keymap preset + dynamic shortcut cheat sheet), and Plugins (interactive enable/disable switches + manual fallback) forms; handle dirty `.toml` tab warning and no-workspace graceful degradation.
- [ ] Wire status bar gear button to `app.open_settings_tab(...)` (replacing the 272px popover) and refactor `toml_editor.rs` built-in config forms to share `views/settings.rs` components while keeping buffered save semantics and hiding generic "添加配置项" on built-in configs.

### Task 6: Harness Tests, Full Verification, Context Sync & Push
**Files:**
- Modify: `crates/floatsuite-app/tests/workbench_harness.rs`
- Modify: `.agents/specs/workbench-and-files.md`

- [ ] Update affected existing harness tests (Settings gear opens Settings tab, AI button in status bar, etc.) and add comprehensive new `cpui-test::Harness` tests covering all spec behaviors and Review Focus items.
- [ ] Run `cargo check --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` until 100% green.
- [ ] Update `.agents/specs/workbench-and-files.md` to reflect the new status bar AI entry, `Mod+R` / `Mod+,`, streaming AI panel, and unified Settings tab.
- [ ] Commit cleanly and push to `origin/main`.
