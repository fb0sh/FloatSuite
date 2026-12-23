//! Winc-style FloatSuite desktop workbench crate.

pub mod actions;
pub mod backend;
pub mod clipboard;
pub mod macos_titlebar;
pub mod state;
pub mod views;

pub use actions::{Cmd, build_keymap};
pub use backend::{BackendBridge, BackendEvent};
pub use clipboard::Clipboard;
pub use state::{
    CaExportFormat, FileTabState, FloatSuiteApp, HistoryState, PayloadViewMode, ProxyState,
    RepeaterHistoryItem, RepeaterTabState, SidebarMode, TabEntry, TabKind, TerminalTabState,
    ThemeMode, build_theme,
};
