//! Global workbench commands, Winc-aligned keymap presets (VS Code / IntelliJ IDEA),
//! and dynamic shortcut label formatting.

use cpui::{Key, KeyCode, Keymap, Shortcut, Ui};

/// Built-in keymap presets matching Winc's dual preset architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeymapPreset {
    /// VS Code defaults (`Ctrl/Cmd+B`, `Ctrl+\`` / `Mod+J`, `Ctrl+W`, `Alt+1..9` / `Ctrl+1..9`).
    #[default]
    VsCode,
    /// IntelliJ IDEA defaults (Winc's out-of-box preset: `Mod+Shift+F12`, `Alt+F12`,
    /// `Ctrl+F4` / `Cmd+W`, `Alt+Left/Right`, `Alt+1/2` / `Cmd+1/2`).
    Idea,
}

impl KeymapPreset {
    /// Options list for the Settings preset selector.
    pub const OPTIONS: [(KeymapPreset, &'static str); 2] = [
        (KeymapPreset::VsCode, "VS Code"),
        (KeymapPreset::Idea, "IntelliJ IDEA (Winc)"),
    ];

    /// Stable config serialization key stored in `.floatsuite/config/workbench.toml`.
    pub const fn as_key(self) -> &'static str {
        match self {
            KeymapPreset::VsCode => "vscode",
            KeymapPreset::Idea => "idea",
        }
    }

    /// Parses a stored preset key; unknown values fall back to `VsCode`.
    pub fn from_key(key: &str) -> Self {
        match key.trim().to_ascii_lowercase().as_str() {
            "idea" | "intellij" | "winc" => KeymapPreset::Idea,
            _ => KeymapPreset::VsCode,
        }
    }

    /// Human-readable display title.
    pub const fn title(self) -> &'static str {
        match self {
            KeymapPreset::VsCode => "VS Code",
            KeymapPreset::Idea => "IntelliJ IDEA",
        }
    }
}

cpui::actions! {
    /// Unified commands shared by toolbar buttons, menus, shortcuts, and tests.
    pub enum Cmd {
        ToggleSidebar = "toggle_sidebar",
        ShowSidebarFiles = "show_sidebar_files",
        ShowSidebarSearch = "show_sidebar_search",
        ShowSidebarModules = "show_sidebar_modules",
        FindInFile = "find_in_file",
        ReplaceInFile = "replace_in_file",
        FindNext = "find_next",
        FindPrev = "find_prev",
        FindInFiles = "find_in_files",
        ReplaceInFiles = "replace_in_files",
        QuickOpen = "quick_open",
        GoToLine = "go_to_line",
        ToggleBottomTerminal = "toggle_bottom_terminal",
        ToggleAiPanel = "toggle_ai_panel",
        AskAi = "ask_ai",
        OpenSettings = "open_settings",
        SaveActiveTab = "save_active_tab",
        CloseActiveTab = "close_active_tab",
        NextTab = "next_tab",
        PrevTab = "prev_tab",
        FocusTab1 = "focus_tab_1",
        FocusTab2 = "focus_tab_2",
        FocusTab3 = "focus_tab_3",
        FocusTab4 = "focus_tab_4",
        FocusTab5 = "focus_tab_5",
        FocusTab6 = "focus_tab_6",
        FocusTab7 = "focus_tab_7",
        FocusTab8 = "focus_tab_8",
        FocusTab9 = "focus_tab_9",
        SendRepeater = "send_repeater",
        ToggleIntercept = "toggle_intercept",
        OpenFolder = "open_folder",
        NewRepeater = "new_repeater",
        NewTerminal = "new_terminal",
        ExportCa = "export_ca",
    }
}

impl Cmd {
    /// All commands polled by the workbench dispatcher each frame.
    pub const DISPATCH_ALL: [Cmd; 35] = [
        Cmd::ToggleSidebar,
        Cmd::ShowSidebarFiles,
        Cmd::ShowSidebarSearch,
        Cmd::ShowSidebarModules,
        Cmd::FindInFile,
        Cmd::ReplaceInFile,
        Cmd::FindNext,
        Cmd::FindPrev,
        Cmd::FindInFiles,
        Cmd::ReplaceInFiles,
        Cmd::QuickOpen,
        Cmd::GoToLine,
        Cmd::ToggleBottomTerminal,
        Cmd::ToggleAiPanel,
        Cmd::AskAi,
        Cmd::OpenSettings,
        Cmd::SaveActiveTab,
        Cmd::CloseActiveTab,
        Cmd::NextTab,
        Cmd::PrevTab,
        Cmd::FocusTab1,
        Cmd::FocusTab2,
        Cmd::FocusTab3,
        Cmd::FocusTab4,
        Cmd::FocusTab5,
        Cmd::FocusTab6,
        Cmd::FocusTab7,
        Cmd::FocusTab8,
        Cmd::FocusTab9,
        Cmd::SendRepeater,
        Cmd::ToggleIntercept,
        Cmd::OpenFolder,
        Cmd::NewRepeater,
        Cmd::NewTerminal,
        Cmd::ExportCa,
    ];

    /// Whether this command is always active inside a focused terminal (matching Winc's
    /// `When::Everywhere` vs `When::Global` terminal focus arbitration).
    ///
    /// Keeps tab-switching (`Alt+1..9`, `Alt/Ctrl+Left/Right`) and `Ctrl+Shift+T` out of this set
    /// so readline digit-arguments, shell word-navigation, and the terminal's own new-tab shortcut
    /// are never hijacked.
    pub const fn active_in_terminal(self) -> bool {
        match self {
            Cmd::ToggleSidebar
            | Cmd::ToggleBottomTerminal
            | Cmd::OpenSettings
            | Cmd::ToggleIntercept
            | Cmd::FindInFiles
            | Cmd::ReplaceInFiles
            | Cmd::QuickOpen => true,
            // macOS `⌘R` does not conflict with shell `Ctrl+R` reverse-i-search; on Linux/Windows
            // `mod-r` is `Ctrl+R`, so let the focused terminal handle it.
            Cmd::ToggleAiPanel => cfg!(target_os = "macos"),
            _ => false,
        }
    }

    /// Maps `FocusTab1..=FocusTab9` to a 0-based tab index.
    pub const fn focus_tab_index(self) -> Option<usize> {
        match self {
            Cmd::FocusTab1 => Some(0),
            Cmd::FocusTab2 => Some(1),
            Cmd::FocusTab3 => Some(2),
            Cmd::FocusTab4 => Some(3),
            Cmd::FocusTab5 => Some(4),
            Cmd::FocusTab6 => Some(5),
            Cmd::FocusTab7 => Some(6),
            Cmd::FocusTab8 => Some(7),
            Cmd::FocusTab9 => Some(8),
            _ => None,
        }
    }
}

/// Builds the default cross-platform keymap (`KeymapPreset::VsCode`).
pub fn build_keymap() -> Keymap {
    build_keymap_for(KeymapPreset::default())
}

/// Returns the `(shortcut_spec, Cmd)` bindings for `preset` and target platform (`is_macos`).
///
/// Factored out from [`build_keymap_for`] so unit tests verify both macOS and PC/Linux keymaps
/// for duplicate-binding panics on every host OS.
fn keymap_bindings(preset: KeymapPreset, is_macos: bool) -> Vec<(&'static str, Cmd)> {
    let mut bindings = vec![
        ("mod-s", Cmd::SaveActiveTab),
        ("mod-r", Cmd::ToggleAiPanel),
        ("mod-,", Cmd::OpenSettings),
        ("mod-enter", Cmd::SendRepeater),
        ("mod-shift-i", Cmd::ToggleIntercept),
        ("mod-o", Cmd::OpenFolder),
        ("mod-f", Cmd::FindInFile),
        ("f3", Cmd::FindNext),
        ("shift-f3", Cmd::FindPrev),
        ("mod-shift-f", Cmd::FindInFiles),
        ("mod-shift-h", Cmd::ReplaceInFiles),
        ("mod-p", Cmd::QuickOpen),
        ("ctrl-g", Cmd::GoToLine),
        ("ctrl-tab", Cmd::NextTab),
        ("ctrl-shift-tab", Cmd::PrevTab),
    ];

    if is_macos {
        bindings.extend_from_slice(&[
            ("alt-cmd-f", Cmd::ReplaceInFile),
            ("cmd-g", Cmd::FindNext),
            ("shift-cmd-g", Cmd::FindPrev),
        ]);
    } else {
        bindings.push(("ctrl-h", Cmd::ReplaceInFile));
    }

    match preset {
        KeymapPreset::VsCode => {
            bindings.extend_from_slice(&[
                ("mod-b", Cmd::ToggleSidebar),
                ("mod-l", Cmd::AskAi),
                ("mod-shift-e", Cmd::ShowSidebarFiles),
                // Matches VS Code: `Ctrl+Shift+G` on both macOS (`⌃⇧G`) and PC (`Ctrl+Shift+G`),
                // avoiding a collision with macOS's standard `⇧⌘G` (`FindPrev`).
                ("ctrl-shift-g", Cmd::ShowSidebarModules),
                ("ctrl-`", Cmd::ToggleBottomTerminal),
                ("mod-j", Cmd::ToggleBottomTerminal),
                ("mod-n", Cmd::NewRepeater),
                ("ctrl-shift-`", Cmd::NewTerminal),
                ("mod-shift-t", Cmd::NewTerminal),
                ("mod-w", Cmd::CloseActiveTab),
            ]);
            if is_macos {
                bindings.extend_from_slice(&[
                    ("cmd-shift-]", Cmd::NextTab),
                    ("cmd-shift-[", Cmd::PrevTab),
                    ("ctrl-1", Cmd::FocusTab1),
                    ("ctrl-2", Cmd::FocusTab2),
                    ("ctrl-3", Cmd::FocusTab3),
                    ("ctrl-4", Cmd::FocusTab4),
                    ("ctrl-5", Cmd::FocusTab5),
                    ("ctrl-6", Cmd::FocusTab6),
                    ("ctrl-7", Cmd::FocusTab7),
                    ("ctrl-8", Cmd::FocusTab8),
                    ("ctrl-9", Cmd::FocusTab9),
                ]);
            } else {
                bindings.extend_from_slice(&[
                    ("ctrl-f4", Cmd::CloseActiveTab),
                    ("ctrl-pagedown", Cmd::NextTab),
                    ("ctrl-pageup", Cmd::PrevTab),
                    ("alt-1", Cmd::FocusTab1),
                    ("alt-2", Cmd::FocusTab2),
                    ("alt-3", Cmd::FocusTab3),
                    ("alt-4", Cmd::FocusTab4),
                    ("alt-5", Cmd::FocusTab5),
                    ("alt-6", Cmd::FocusTab6),
                    ("alt-7", Cmd::FocusTab7),
                    ("alt-8", Cmd::FocusTab8),
                    ("alt-9", Cmd::FocusTab9),
                ]);
            }
        }
        KeymapPreset::Idea => {
            bindings.extend_from_slice(&[
                ("mod-shift-f12", Cmd::ToggleSidebar),
                ("alt-f12", Cmd::ToggleBottomTerminal),
                ("mod-shift-t", Cmd::NewTerminal),
            ]);
            if is_macos {
                bindings.extend_from_slice(&[
                    ("cmd-1", Cmd::ShowSidebarFiles),
                    ("cmd-2", Cmd::ShowSidebarModules),
                    ("cmd-3", Cmd::ShowSidebarSearch),
                    ("cmd-l", Cmd::GoToLine),
                    ("cmd-shift-l", Cmd::AskAi),
                    ("cmd-n", Cmd::NewRepeater),
                    ("cmd-w", Cmd::CloseActiveTab),
                    ("cmd-shift-]", Cmd::NextTab),
                    ("ctrl-right", Cmd::NextTab),
                    ("cmd-shift-[", Cmd::PrevTab),
                    ("ctrl-left", Cmd::PrevTab),
                ]);
            } else {
                bindings.extend_from_slice(&[
                    ("alt-1", Cmd::ShowSidebarFiles),
                    ("alt-2", Cmd::ShowSidebarModules),
                    ("alt-3", Cmd::ShowSidebarSearch),
                    ("mod-l", Cmd::AskAi),
                    ("alt-insert", Cmd::NewRepeater),
                    ("mod-n", Cmd::NewRepeater),
                    ("ctrl-f4", Cmd::CloseActiveTab),
                    ("alt-right", Cmd::NextTab),
                    ("alt-left", Cmd::PrevTab),
                ]);
            }
        }
    }

    bindings
}

/// Builds a Winc-aligned keymap for the chosen `preset` and current OS.
pub fn build_keymap_for(preset: KeymapPreset) -> Keymap {
    let mut km = Keymap::new();
    for (spec, cmd) in keymap_bindings(preset, cfg!(target_os = "macos")) {
        km = km.bind(spec, cmd);
    }
    km
}

/// Formats a `Shortcut` into a compact OS-native keycap label (macOS symbols vs PC `Ctrl+...`).
pub fn format_shortcut(shortcut: Shortcut) -> String {
    let key_str = match shortcut.key {
        KeyCode::Char(ch) => ch.to_ascii_uppercase().to_string(),
        KeyCode::Named(key) => match key {
            Key::Enter => {
                if cfg!(target_os = "macos") {
                    "↩".to_owned()
                } else {
                    "Enter".to_owned()
                }
            }
            Key::Tab => {
                if cfg!(target_os = "macos") {
                    "⇥".to_owned()
                } else {
                    "Tab".to_owned()
                }
            }
            Key::Escape => "Esc".to_owned(),
            Key::Space => "Space".to_owned(),
            Key::Backspace => {
                if cfg!(target_os = "macos") {
                    "⌫".to_owned()
                } else {
                    "Backspace".to_owned()
                }
            }
            Key::Delete => "Del".to_owned(),
            Key::Insert => "Ins".to_owned(),
            Key::Left => "←".to_owned(),
            Key::Right => "→".to_owned(),
            Key::Up => "↑".to_owned(),
            Key::Down => "↓".to_owned(),
            Key::Home => "Home".to_owned(),
            Key::End => "End".to_owned(),
            Key::PageUp => "PgUp".to_owned(),
            Key::PageDown => "PgDn".to_owned(),
            Key::F1 => "F1".to_owned(),
            Key::F2 => "F2".to_owned(),
            Key::F3 => "F3".to_owned(),
            Key::F4 => "F4".to_owned(),
            Key::F5 => "F5".to_owned(),
            Key::F6 => "F6".to_owned(),
            Key::F7 => "F7".to_owned(),
            Key::F8 => "F8".to_owned(),
            Key::F9 => "F9".to_owned(),
            Key::F10 => "F10".to_owned(),
            Key::F11 => "F11".to_owned(),
            Key::F12 => "F12".to_owned(),
            _ => String::new(),
        },
    };

    if cfg!(target_os = "macos") {
        let mut out = String::new();
        if shortcut.mods.ctrl {
            out.push('⌃');
        }
        if shortcut.mods.alt {
            out.push('⌥');
        }
        if shortcut.mods.shift {
            out.push('⇧');
        }
        if shortcut.mods.cmd {
            out.push('⌘');
        }
        out.push_str(&key_str);
        out
    } else {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if shortcut.mods.ctrl {
            parts.push("Ctrl");
        }
        if shortcut.mods.alt {
            parts.push("Alt");
        }
        if shortcut.mods.shift {
            parts.push("Shift");
        }
        if shortcut.mods.cmd {
            parts.push("Super");
        }
        if !key_str.is_empty() {
            parts.push(&key_str);
        }
        parts.join("+")
    }
}

/// Returns the formatted primary shortcut bound to `cmd` in the active `Ui` keymap.
pub fn cmd_shortcut_label(ui: &Ui<'_>, cmd: Cmd) -> String {
    ui.key_for(cmd).map(format_shortcut).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn resolve_for_os(spec: &str, is_macos: bool) -> Shortcut {
        let mut normalized = Vec::new();
        for part in spec.split('-') {
            if part.eq_ignore_ascii_case("mod") {
                normalized.push(if is_macos { "cmd" } else { "ctrl" });
            } else {
                normalized.push(part);
            }
        }
        let resolved = normalized.join("-");
        Shortcut::parse(&resolved)
            .unwrap_or_else(|| panic!("invalid shortcut `{spec}` (resolved `{resolved}`)"))
    }

    #[test]
    fn all_presets_have_no_duplicate_shortcuts_on_macos_or_pc() {
        for preset in [KeymapPreset::VsCode, KeymapPreset::Idea] {
            // Also verify `build_keymap_for` does not panic on the host OS.
            let _ = build_keymap_for(preset);

            for is_macos in [false, true] {
                let mut seen: HashMap<Shortcut, (&'static str, Cmd)> = HashMap::new();
                for (spec, cmd) in keymap_bindings(preset, is_macos) {
                    let shortcut = resolve_for_os(spec, is_macos);
                    if let Some((prev_spec, prev_cmd)) = seen.insert(shortcut, (spec, cmd)) {
                        panic!(
                            "duplicate shortcut on {} ({:?}): `{prev_spec}` ({prev_cmd:?}) collides with `{spec}` ({cmd:?})",
                            if is_macos { "macOS" } else { "PC/Linux" },
                            preset,
                        );
                    }
                }
            }
        }
    }
}
