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
    pub const DISPATCH_ALL: [Cmd; 34] = [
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

/// Builds a Winc-aligned keymap for the chosen `preset` and current OS.
pub fn build_keymap_for(preset: KeymapPreset) -> Keymap {
    let common = Keymap::new()
        .bind("mod-s", Cmd::SaveActiveTab)
        .bind("mod-r", Cmd::ToggleAiPanel)
        .bind("mod-,", Cmd::OpenSettings)
        .bind("mod-enter", Cmd::SendRepeater)
        .bind("mod-shift-i", Cmd::ToggleIntercept)
        .bind("mod-o", Cmd::OpenFolder)
        .bind("mod-f", Cmd::FindInFile)
        .bind("f3", Cmd::FindNext)
        .bind("shift-f3", Cmd::FindPrev)
        .bind("mod-shift-f", Cmd::FindInFiles)
        .bind("mod-shift-h", Cmd::ReplaceInFiles)
        .bind("mod-p", Cmd::QuickOpen)
        .bind("ctrl-g", Cmd::GoToLine)
        .bind("ctrl-tab", Cmd::NextTab)
        .bind("ctrl-shift-tab", Cmd::PrevTab);

    #[cfg(target_os = "macos")]
    let common = common
        .bind("alt-cmd-f", Cmd::ReplaceInFile)
        .bind("cmd-g", Cmd::FindNext)
        .bind("shift-cmd-g", Cmd::FindPrev);

    #[cfg(not(target_os = "macos"))]
    let common = common.bind("ctrl-h", Cmd::ReplaceInFile);

    match preset {
        KeymapPreset::VsCode => build_vscode_keymap(common),
        KeymapPreset::Idea => build_idea_keymap(common),
    }
}

fn build_vscode_keymap(base: Keymap) -> Keymap {
    let km = base
        .bind("mod-b", Cmd::ToggleSidebar)
        .bind("mod-shift-e", Cmd::ShowSidebarFiles)
        .bind("mod-shift-g", Cmd::ShowSidebarModules)
        .bind("ctrl-`", Cmd::ToggleBottomTerminal)
        .bind("mod-j", Cmd::ToggleBottomTerminal)
        .bind("mod-n", Cmd::NewRepeater)
        .bind("ctrl-shift-`", Cmd::NewTerminal)
        .bind("mod-shift-t", Cmd::NewTerminal)
        .bind("mod-w", Cmd::CloseActiveTab);

    #[cfg(target_os = "macos")]
    let km = km
        .bind("cmd-shift-]", Cmd::NextTab)
        .bind("cmd-shift-[", Cmd::PrevTab)
        .bind("ctrl-1", Cmd::FocusTab1)
        .bind("ctrl-2", Cmd::FocusTab2)
        .bind("ctrl-3", Cmd::FocusTab3)
        .bind("ctrl-4", Cmd::FocusTab4)
        .bind("ctrl-5", Cmd::FocusTab5)
        .bind("ctrl-6", Cmd::FocusTab6)
        .bind("ctrl-7", Cmd::FocusTab7)
        .bind("ctrl-8", Cmd::FocusTab8)
        .bind("ctrl-9", Cmd::FocusTab9);

    #[cfg(not(target_os = "macos"))]
    let km = km
        .bind("ctrl-f4", Cmd::CloseActiveTab)
        .bind("ctrl-pagedown", Cmd::NextTab)
        .bind("ctrl-pageup", Cmd::PrevTab)
        .bind("alt-1", Cmd::FocusTab1)
        .bind("alt-2", Cmd::FocusTab2)
        .bind("alt-3", Cmd::FocusTab3)
        .bind("alt-4", Cmd::FocusTab4)
        .bind("alt-5", Cmd::FocusTab5)
        .bind("alt-6", Cmd::FocusTab6)
        .bind("alt-7", Cmd::FocusTab7)
        .bind("alt-8", Cmd::FocusTab8)
        .bind("alt-9", Cmd::FocusTab9);

    km
}

fn build_idea_keymap(base: Keymap) -> Keymap {
    let km = base
        .bind("mod-shift-f12", Cmd::ToggleSidebar)
        .bind("alt-f12", Cmd::ToggleBottomTerminal)
        .bind("mod-shift-t", Cmd::NewTerminal);

    #[cfg(target_os = "macos")]
    let km = km
        .bind("cmd-1", Cmd::ShowSidebarFiles)
        .bind("cmd-2", Cmd::ShowSidebarModules)
        .bind("cmd-3", Cmd::ShowSidebarSearch)
        .bind("cmd-l", Cmd::GoToLine)
        .bind("cmd-n", Cmd::NewRepeater)
        .bind("cmd-w", Cmd::CloseActiveTab)
        .bind("cmd-shift-]", Cmd::NextTab)
        .bind("ctrl-right", Cmd::NextTab)
        .bind("cmd-shift-[", Cmd::PrevTab)
        .bind("ctrl-left", Cmd::PrevTab);

    #[cfg(not(target_os = "macos"))]
    let km = km
        .bind("alt-1", Cmd::ShowSidebarFiles)
        .bind("alt-2", Cmd::ShowSidebarModules)
        .bind("alt-3", Cmd::ShowSidebarSearch)
        .bind("alt-insert", Cmd::NewRepeater)
        .bind("mod-n", Cmd::NewRepeater)
        .bind("ctrl-f4", Cmd::CloseActiveTab)
        .bind("alt-right", Cmd::NextTab)
        .bind("alt-left", Cmd::PrevTab);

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
