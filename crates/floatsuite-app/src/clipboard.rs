//! Cross-platform clipboard wrapper with persistent Linux `arboard` ownership.

use cpui::Ui;

/// Clipboard adapter that avoids mutating the host desktop clipboard in headless tests.
pub struct Clipboard {
    headless: bool,
    headless_image: std::sync::Mutex<Option<cpui::ClipboardImage>>,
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
            headless_image: std::sync::Mutex::new(None),
            #[cfg(target_os = "linux")]
            arboard: std::sync::Mutex::new(None),
        }
    }

    /// Creates a headless adapter that only delegates to `cpui::Ui` clipboard methods.
    pub fn new_headless() -> Self {
        Self {
            headless: true,
            headless_image: std::sync::Mutex::new(None),
            #[cfg(target_os = "linux")]
            arboard: std::sync::Mutex::new(None),
        }
    }

    /// Seeds a synthetic clipboard image for headless tests (no-op on live desktop clipboards).
    pub fn set_headless_image(&self, image: Option<cpui::ClipboardImage>) {
        if !self.headless {
            return;
        }
        *self
            .headless_image
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = image;
    }

    #[cfg(target_os = "linux")]
    fn should_drop_arboard_handle(err: &arboard::Error) -> bool {
        !matches!(
            err,
            arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure
        )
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
            Some(Err(err)) => {
                // Only drop broken display handles; `ContentNotAvailable` (e.g. checking for a
                // clipboard image while plain text is held) must keep the persistent handle alive
                // so X11/Wayland selection ownership is not revoked.
                if Self::should_drop_arboard_handle(&err) {
                    *slot = None;
                }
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

    /// Reads an image from the clipboard as PNG bytes (call strictly inside user-action handlers).
    ///
    /// Checks `cpui`'s cross-platform clipboard first (which also supports `cpui-test::Harness`
    /// synthetic clipboard images), then falls back to `arboard` on Linux desktop sessions.
    pub fn read_image(&self, ui: &Ui<'_>) -> Option<cpui::ClipboardImage> {
        if self.headless
            && let Some(img) = self
                .headless_image
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        {
            return Some(img);
        }

        if let Some(img) = ui.clipboard_image() {
            return Some(img);
        }

        #[cfg(target_os = "linux")]
        if let Some(img) = self.with_arboard(arboard::Clipboard::get_image) {
            let width = u32::try_from(img.width).ok()?;
            let height = u32::try_from(img.height).ok()?;
            let bitmap = cpui::Bitmap::from_rgba(width, height, img.bytes.into_owned())?;
            return cpui::ClipboardImage::from_bitmap(&bitmap);
        }

        let _ = self.headless;
        None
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

    #[cfg(target_os = "linux")]
    #[test]
    fn arboard_content_not_available_keeps_cached_handle() {
        assert!(!Clipboard::should_drop_arboard_handle(
            &arboard::Error::ContentNotAvailable
        ));
        assert!(!Clipboard::should_drop_arboard_handle(
            &arboard::Error::ConversionFailure
        ));
        assert!(Clipboard::should_drop_arboard_handle(
            &arboard::Error::ClipboardNotSupported
        ));
    }
}
