//! Winc-style FloatSuite desktop workbench crate.

pub mod actions;
pub mod ai_tools;
pub mod backend;
pub mod cli;
pub mod clipboard;
pub mod file_dialog;
pub mod macos_titlebar;
pub mod mcp_client;
pub mod state;
pub mod views;

pub use actions::{
    Cmd, KeymapPreset, build_keymap, build_keymap_for, cmd_shortcut_label, format_shortcut,
};
pub use backend::{
    BackendBridge, BackendEvent, BrowserConsoleEntry, BrowserConsoleJumpTarget,
    BrowserConsoleSource, FuzzerSendMode,
};
pub use clipboard::Clipboard;
pub use state::{
    BrowserConsoleEditorTab, BrowserConsoleLayoutMode, BrowserConsoleOutputTab, CaExportFormat,
    FileTabState, FloatSuiteApp, HistoryState, PayloadViewMode, PluginsTabView, ProxyState,
    RepeaterHistoryItem, RepeaterMode, RepeaterSendMode, RepeaterTabState, SidebarMode, TabEntry,
    TabKind, TerminalTabState, ThemeMode, build_theme,
};
