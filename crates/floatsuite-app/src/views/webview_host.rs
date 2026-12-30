//! Embedded OS native WebView host (`WKWebView` on macOS, `WebView2` on Windows via `wry`) for
//! pixel-accurate HTTP response rendering inside Repeater and Proxy `Render` tabs.
//!
//! Safety & architecture invariants:
//! - JavaScript is unconditionally disabled (`with_javascript_disabled`) and `<script>` tags are
//!   stripped from the HTML before loading.
//! - Ephemeral / incognito data store (`with_incognito(true)`): never persists target cookies or
//!   storage to disk.
//! - Top-level navigations and new-window popups are blocked (`about:blank` / `data:` only).
//! - Automatically hides and returns focus to the parent `cpui` window whenever the Render pane
//!   is not active, has zero area, or is covered by a dialog/dropdown/overlay.
//! - On Linux (where `cpui` uses `winit` without GTK) and in headless `cpui-test` runs (where
//!   `ui.window_handle()` is unavailable), cleanly reports unavailable so the native `cpui`
//!   fallback renderer renders inline.

use std::fmt;
use std::sync::Arc;

use cpui::{Rect, Ui};

/// Converts a `cpui::Color` into an 8-bit `(r, g, b, a)` tuple for `wry`'s native WebView background.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(dead_code)
)]
pub(crate) fn theme_bg_rgba(bg: cpui::Color) -> (u8, u8, u8, u8) {
    let to_u8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_u8(bg.r), to_u8(bg.g), to_u8(bg.b), to_u8(bg.a))
}

/// Desired frame-local placement and content of the embedded native WebView.
#[derive(Debug, Clone)]
pub struct PreviewWebViewSlot {
    pub rect: Rect,
    pub content_key: u64,
    pub prepared_html: Arc<str>,
}

/// Lazily-created child WebView host managed by [`crate::state::FloatSuiteApp`].
#[derive(Default)]
pub struct NativePreviewWebViewHost {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    webview: Option<wry::WebView>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    init_failed: bool,
    last_content_key: Option<u64>,
    last_bounds: Option<(i32, i32, i32, i32)>,
    visible: bool,
}

impl fmt::Debug for NativePreviewWebViewHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativePreviewWebViewHost")
            .field("visible", &self.visible)
            .field("last_bounds", &self.last_bounds)
            .field("last_content_key", &self.last_content_key)
            .finish()
    }
}

impl NativePreviewWebViewHost {
    /// Returns `true` when this build targets an OS with child-window native WebView support
    /// (macOS `WKWebView` or Windows `WebView2`) AND the current `Ui` has a live native window.
    pub fn is_available(&self, ui: &Ui<'_>) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            use cpui::raw_window_handle::HasWindowHandle as _;
            !self.init_failed && ui.window_handle().is_ok()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = ui;
            false
        }
    }

    /// Reconciles the native child WebView position, visibility, and HTML document at the end of
    /// a `cpui` frame. Returns `true` if the native WebView is currently visible and presenting.
    pub fn sync(
        &mut self,
        slot: Option<&PreviewWebViewSlot>,
        obscured: bool,
        ui: &Ui<'_>,
    ) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            use cpui::raw_window_handle::HasWindowHandle as _;

            let Some(slot) = slot else {
                self.hide();
                return false;
            };
            if obscured
                || self.init_failed
                || !(slot.rect.w >= 20.0 && slot.rect.h >= 20.0)
                || ui.window_handle().is_err()
            {
                self.hide();
                return false;
            }

            let x = slot.rect.x.round().max(0.0) as i32;
            let y = slot.rect.y.round().max(0.0) as i32;
            let w = slot.rect.w.round().max(1.0) as i32;
            let h = slot.rect.h.round().max(1.0) as i32;
            let bounds_key = (x, y, w, h);
            let wry_rect = wry::Rect {
                position: wry::dpi::LogicalPosition::new(x, y).into(),
                size: wry::dpi::LogicalSize::new(w, h).into(),
            };

            if self.webview.is_none() {
                let bg_rgba = theme_bg_rgba(ui.theme().background);
                let builder = wry::WebViewBuilder::new()
                    .with_incognito(true)
                    .with_javascript_disabled()
                    .with_background_color(bg_rgba)
                    .with_bounds(wry_rect)
                    .with_visible(true)
                    .with_navigation_handler(|url| {
                        url.starts_with("about:blank") || url.starts_with("data:")
                    })
                    .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                    .with_html(&*slot.prepared_html);
                match builder.build_as_child(ui) {
                    Ok(wv) => {
                        self.webview = Some(wv);
                        self.last_content_key = Some(slot.content_key);
                        self.last_bounds = Some(bounds_key);
                        self.visible = true;
                        return true;
                    }
                    Err(_) => {
                        self.init_failed = true;
                        return false;
                    }
                }
            }

            if let Some(wv) = self.webview.as_ref() {
                if self.last_bounds != Some(bounds_key) {
                    let _ = wv.set_bounds(wry_rect);
                    self.last_bounds = Some(bounds_key);
                }
                if self.last_content_key != Some(slot.content_key) {
                    let _ = wv.load_html(&slot.prepared_html);
                    self.last_content_key = Some(slot.content_key);
                }
                if !self.visible {
                    let _ = wv.set_visible(true);
                    self.visible = true;
                }
                return true;
            }
            false
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (slot, obscured, ui);
            self.visible = false;
            false
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn hide(&mut self) {
        if self.visible
            && let Some(wv) = self.webview.as_ref()
        {
            let _ = wv.set_visible(false);
            let _ = wv.focus_parent();
        }
        self.visible = false;
    }
}

/// Sanitizes raw HTTP response HTML for safe rendering in the embedded WebView:
/// - Strips `<script>...</script>` blocks as defense-in-depth (alongside `with_javascript_disabled`).
/// - When `allow_external` is `true` and `base_url` is provided, injects `<base href="...">` so
///   relative stylesheets and images resolve against the target origin.
/// - When `allow_external` is `false`, injects a strict offline Content-Security-Policy header so
///   zero outbound subresource requests are issued while inline `<style>` and `data:` URIs render.
pub fn prepare_webview_html(
    raw_html: &str,
    base_url: Option<&str>,
    allow_external: bool,
) -> String {
    let without_scripts = strip_script_blocks(raw_html);
    let mut injection = String::new();

    if !allow_external {
        injection.push_str(
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:;">"#,
        );
    } else if let Some(base) = base_url.map(str::trim).filter(|s| !s.is_empty())
        && !contains_ascii_tag(&without_scripts, "<base")
    {
        injection.push_str("<base href=\"");
        for ch in base.chars() {
            match ch {
                '&' => injection.push_str("&amp;"),
                '"' => injection.push_str("&quot;"),
                '<' => injection.push_str("&lt;"),
                '>' => injection.push_str("&gt;"),
                _ => injection.push(ch),
            }
        }
        injection.push_str("\">");
    }

    if injection.is_empty() {
        return without_scripts;
    }

    if let Some(pos) = find_open_tag_end(&without_scripts, "head") {
        let mut out = String::with_capacity(without_scripts.len() + injection.len());
        out.push_str(&without_scripts[..pos]);
        out.push_str(&injection);
        out.push_str(&without_scripts[pos..]);
        return out;
    }

    if let Some(pos) = find_open_tag_end(&without_scripts, "html") {
        let mut out = String::with_capacity(without_scripts.len() + injection.len() + 16);
        out.push_str(&without_scripts[..pos]);
        out.push_str("<head>");
        out.push_str(&injection);
        out.push_str("</head>");
        out.push_str(&without_scripts[pos..]);
        return out;
    }

    format!("<!doctype html><html><head>{injection}</head><body>{without_scripts}</body></html>")
}

/// Computes a deterministic 64-bit content hash for WebView change detection.
pub fn hash_webview_content(
    salt: u64,
    allow_external: bool,
    base_url: Option<&str>,
    raw_html: &str,
) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    salt.hash(&mut h);
    allow_external.hash(&mut h);
    base_url.hash(&mut h);
    raw_html.hash(&mut h);
    h.finish()
}

fn contains_ascii_tag(src: &str, needle_lower: &str) -> bool {
    let hay = src.as_bytes();
    let nb = needle_lower.as_bytes();
    if hay.len() < nb.len() {
        return false;
    }
    for i in 0..=hay.len() - nb.len() {
        if hay[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            let after = i + nb.len();
            if after >= hay.len()
                || hay[after].is_ascii_whitespace()
                || hay[after] == b'>'
                || hay[after] == b'/'
            {
                return true;
            }
        }
    }
    false
}

fn find_open_tag_end(src: &str, tag_lower: &str) -> Option<usize> {
    let needle = format!("<{tag_lower}");
    let hay = src.as_bytes();
    let nb = needle.as_bytes();
    if hay.len() < nb.len() {
        return None;
    }
    for i in 0..=hay.len() - nb.len() {
        if hay[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            let after = i + nb.len();
            if after < hay.len() && (hay[after] == b'>' || hay[after].is_ascii_whitespace()) {
                let mut j = after;
                let mut quote: Option<u8> = None;
                while j < hay.len() {
                    let b = hay[j];
                    if let Some(q) = quote {
                        if b == q {
                            quote = None;
                        }
                    } else if b == b'"' || b == b'\'' {
                        quote = Some(b);
                    } else if b == b'>' {
                        return Some(j + 1);
                    }
                    j += 1;
                }
            }
        }
    }
    None
}

fn strip_script_blocks(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let hay = src.as_bytes();
    let mut i = 0;
    let mut copy_start = 0;
    while i < hay.len() {
        if i + 7 <= hay.len()
            && hay[i] == b'<'
            && hay[i + 1..i + 7].eq_ignore_ascii_case(b"script")
            && (i + 7 == hay.len()
                || hay[i + 7].is_ascii_whitespace()
                || hay[i + 7] == b'>'
                || hay[i + 7] == b'/')
        {
            if copy_start < i {
                out.push_str(&src[copy_start..i]);
            }
            // Advance past closing `</script>`
            let mut j = i + 7;
            let mut found_end = hay.len();
            while j + 9 <= hay.len() {
                if hay[j] == b'<'
                    && hay[j + 1] == b'/'
                    && hay[j + 2..j + 8].eq_ignore_ascii_case(b"script")
                    && (hay[j + 8].is_ascii_whitespace() || hay[j + 8] == b'>')
                {
                    let mut k = j + 8;
                    while k < hay.len() && hay[k] != b'>' {
                        k += 1;
                    }
                    found_end = (k + 1).min(hay.len());
                    break;
                }
                j += 1;
            }
            i = found_end;
            copy_start = i;
            continue;
        }
        i += 1;
    }
    if copy_start < src.len() {
        out.push_str(&src[copy_start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_webview_html_strips_scripts_and_injects_base_or_offline_csp() {
        let html = r#"<!doctype html><html lang="en"><head><title>Login</title><script>alert(1)</script></head><body><h1>Please sign in</h1><SCRIPT src="/evil.js"></SCRIPT></body></html>"#;

        let external = prepare_webview_html(html, Some("http://10.66.66.2:32772/login"), true);
        assert!(!external.contains("alert(1)"));
        assert!(!external.contains("evil.js"));
        assert!(external.contains(r#"<base href="http://10.66.66.2:32772/login">"#));
        assert!(!external.contains("Content-Security-Policy"));

        let offline = prepare_webview_html(html, Some("http://10.66.66.2:32772/login"), false);
        assert!(!offline.contains("alert(1)"));
        assert!(offline.contains("Content-Security-Policy"));
        assert!(!offline.contains("<base href="));
    }

    #[test]
    fn theme_bg_rgba_matches_light_and_dark_theme_backgrounds() {
        let light = theme_bg_rgba(cpui::Color::hex(0xffffff));
        assert_eq!(light, (255, 255, 255, 255));
        let dark = theme_bg_rgba(cpui::Color::hex(0x181c23));
        assert_eq!(dark, (0x18, 0x1c, 0x23, 255));
    }
}
