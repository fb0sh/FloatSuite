//! Cross-platform clipboard wrapper with Linux Wayland support via `arboard`.

use cpui::Ui;

/// Clipboard adapter that avoids mutating the host desktop clipboard in headless tests.
#[derive(Debug, Default)]
pub struct Clipboard {
    headless: bool,
}

impl Clipboard {
    /// Creates a real desktop clipboard adapter.
    pub fn new() -> Self {
        Self { headless: false }
    }

    /// Creates a headless adapter that only delegates to `cpui::Ui` clipboard methods.
    pub fn new_headless() -> Self {
        Self { headless: true }
    }

    /// Reads plain text from the clipboard (call strictly inside user-action handlers).
    pub fn read_text(&self, ui: &Ui<'_>) -> Option<String> {
        #[cfg(target_os = "linux")]
        if !self.headless
            && let Ok(mut cb) = arboard::Clipboard::new()
            && let Ok(text) = cb.get_text()
        {
            return Some(text);
        }

        let _ = self.headless;
        ui.clipboard_text()
    }

    /// Writes plain text to the clipboard (call strictly inside user-action handlers).
    pub fn write_text(&self, ui: &mut Ui<'_>, text: &str) {
        #[cfg(target_os = "linux")]
        if !self.headless
            && let Ok(mut cb) = arboard::Clipboard::new()
            && cb.set_text(text.to_owned()).is_ok()
        {
            return;
        }

        let _ = self.headless;
        ui.copy_text(text);
    }
}
