# Free-Form Plugin Pages, Page Context Menus & Cross-Module Handoff

## Intent & Problem
Plugins currently render inside a fixed 980px centered vertical scroll stack (`PluginUiPage`), forcing data-heavy security plugins (such as Shiro/fingerprint scanners) to cram row actions into a single trailing table button (`Repeater 复现`) without split panes, clickable master-detail HTTP inspection, or right-click menus to send findings into Repeater, AI Assistant, Terminal, History, or other plugins.

## Approaches Considered
1. **Native `cpui` Free-Form Layout Primitives + Context Menu & Module Bus (Chosen)**: Extend declarative `render(ctx)` with full-viewport workbench layouts (`layout: "full"`, `split`, `tabs`, `scroll`, `box`, `collapse`), domain widgets (`httpView`, `progress`, `tags`, selectable table rows), node/row-level `contextMenu` + `context` (auto-injecting built-in "Send to..." and other plugins' `onAction` menus), and cross-module `ActionEffects`.
   - *Why*: Zero WebView overhead, native Winc visual fidelity & theme parity, deterministic `check_plugin` schema verification, and full `cpui-test::Harness` testability.
2. **Embedded WebView per Plugin (Rejected)**: Heavy cross-platform dependency, theme/shortcut mismatch with Winc, and breaks headless Rust verification.

## Design Summary
- **`floatsuite-plugin`**:
  - `PluginUiPage` adds `layout: "centered" | "full"` and optional `padding`.
  - `PluginUiNode` adds `split`, `tabs`, `scroll`, `box`, `collapse`, `httpView`, `progress`, `tags`; `table` adds `selectedId`, `selectEvent`, `maxHeight`, and row-level `payload`, `contextMenu`, `context`; `card`/`box`/`code`/`httpView` also accept `contextMenu` and `context`.
  - `ActionEffects` adds `sendToAi`, `sendToTerminal`, `openHistory`, `openFile`, `openDatabase`, and `openPlugin` (works in both `onEvent` and `onAction`).
- **`floatsuite-app`**:
  - `views/plugin_page.rs` renders all new layout/domain components (including persisted resizable splits, tab state, collapse toggles, Raw/Pretty/Headers HTTP viewer, selectable table rows) and unified right-click context menus combining custom multi-level plugin items + built-in module actions + other plugins' `onAction` menus.
  - `state.rs` executes all cross-module `ActionEffects` cleanly off-blocking-IO and updates `AI_SYSTEM_PROMPT` so the built-in AI knows how to build full-featured split-pane plugins.
