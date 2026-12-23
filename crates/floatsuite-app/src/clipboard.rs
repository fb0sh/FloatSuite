//! Cross-platform clipboard wrapper with persistent Linux `arboard` ownership.

use cpui::Ui;

/// Clipboard adapter that avoids mutating the host desktop clipboard in headless tests.
pub struct Clipboard {
    headless: bool,
    #[cfg(target_os = "linux")]
    arboard: std::sync::Mutex<Option<arboard::Clipboard>>,
}

impl std::fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("Clipboard");
        s.field("headless", &self.headless);
        #[cfg(target_os = "linux")]
        {
            let initialized = self
                .arboard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            s.field("arboard_initialized", &initialized);
        }
        s.finish()
    }
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard {
    /// Creates a real desktop clipboard adapter.
    pub fn new() -> Self {
        Self {
            headless: false,
            #[cfg(target_os = "linux")]
            arboard: std::sync::Mutex::new(None),
        }
    }

    /// Creates a headless adapter that only delegates to `cpui::Ui` clipboard methods.
    pub fn new_headless() -> Self {
        Self {
            headless: true,
            #[cfg(target_os = "linux")]
            arboard: std::sync::Mutex::new(None),
        }
    }

    #[cfg(target_os = "linux")]
    fn with_arboard<R>(
        &self,
        f: impl FnOnce(&mut arboard::Clipboard) -> Result<R, arboard::Error>,
    ) -> Option<R> {
        if self.headless {
            return None;
        }
        let mut slot = self
            .arboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = arboard::Clipboard::new().ok();
        }
        match slot.as_mut().map(f) {
            Some(Ok(val)) => Some(val),
            Some(Err(_)) => {
                // Drop broken display handle so X11/Wayland connection resets recover cleanly.
                *slot = None;
                None
            }
            None => None,
        }
    }

    /// Reads plain text from the clipboard (call strictly inside user-action handlers).
    pub fn read_text(&self, ui: &Ui<'_>) -> Option<String> {
        #[cfg(target_os = "linux")]
        if let Some(text) = self.with_arboard(arboard::Clipboard::get_text) {
            return Some(text);
        }

        let _ = self.headless;
        ui.clipboard_text()
    }

    /// Writes plain text to the clipboard (call strictly inside user-action handlers).
    pub fn write_text(&self, ui: &mut Ui<'_>, text: &str) {
        #[cfg(target_os = "linux")]
        if self
            .with_arboard(|cb| cb.set_text(text.to_owned()))
            .is_some()
        {
            return;
        }

        let _ = self.headless;
        ui.copy_text(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_clipboard_never_initializes_arboard() {
        let cb = Clipboard::new_headless();
        #[cfg(target_os = "linux")]
        {
            assert!(cb.with_arboard(|_| Ok(())).is_none());
            assert!(
                cb.arboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_none()
            );
        }
        assert!(format!("{cb:?}").contains("headless: true"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn arboard_error_clears_cached_handle() {
        let cb = Clipboard::new();
        let res: Option<()> = cb.with_arboard(|_| Err(arboard::Error::ClipboardNotSupported));
        assert!(res.is_none());
        assert!(
            cb.arboard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }
}
