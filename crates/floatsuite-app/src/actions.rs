//! Global workbench commands and default keybindings.

use cpui::Keymap;

cpui::actions! {
    /// Unified commands shared by toolbar buttons, menus, shortcuts, and tests.
    pub enum Cmd {
        ToggleSidebar = "toggle_sidebar",
        ToggleBottomTerminal = "toggle_bottom_terminal",
        SaveActiveTab = "save_active_tab",
        CloseActiveTab = "close_active_tab",
        SendRepeater = "send_repeater",
        ToggleIntercept = "toggle_intercept",
        OpenFolder = "open_folder",
        NewRepeater = "new_repeater",
        NewTerminal = "new_terminal",
        ExportCa = "export_ca",
    }
}

/// Builds the default cross-platform keymap (`mod` = Cmd on macOS, Ctrl elsewhere).
pub fn build_keymap() -> Keymap {
    Keymap::new()
        .bind("mod-b", Cmd::ToggleSidebar)
        .bind("mod-`", Cmd::ToggleBottomTerminal)
        .bind("mod-s", Cmd::SaveActiveTab)
        .bind("mod-w", Cmd::CloseActiveTab)
        .bind("mod-enter", Cmd::SendRepeater)
        .bind("mod-shift-i", Cmd::ToggleIntercept)
        .bind("mod-o", Cmd::OpenFolder)
        .bind("mod-n", Cmd::NewRepeater)
        .bind("mod-shift-t", Cmd::NewTerminal)
}
