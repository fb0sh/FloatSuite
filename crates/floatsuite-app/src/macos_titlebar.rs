//! macOS traffic-light vertical alignment so AppKit window controls (`close`/`minimize`/`zoom`)
//! sit cleanly centered inside FloatSuite's floating Winc-style top bar without attaching an
//! `NSToolbar` (which would intercept clicks on custom top-bar controls).

use std::cell::Cell;

use cpui::Ui;

thread_local! {
    static ALT_MODIFIER_TEST_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Overrides live Alt/Option modifier detection on the current thread (used by headless UI tests).
pub fn set_alt_modifier_override_for_test(value: Option<bool>) {
    ALT_MODIFIER_TEST_OVERRIDE.with(|cell| cell.set(value));
}

#[cfg(target_os = "macos")]
fn platform_alt_modifier_held() -> bool {
    use objc2::{class, msg_send};
    /// `NSEventModifierFlagOption` (`1 << 19`).
    const MOD_OPTION: usize = 1 << 19;
    // SAFETY: `+[NSEvent modifierFlags]` is an AppKit class getter returning the current modifier
    // bitmask (`NSUInteger`) without allocating or requesting system privacy permissions.
    let flags: usize = unsafe { msg_send![class!(NSEvent), modifierFlags] };
    (flags & MOD_OPTION) != 0
}

#[cfg(target_os = "windows")]
fn platform_alt_modifier_held() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_MENU};
    // SAFETY: `GetKeyState` queries the thread's input queue state with no side effects.
    unsafe { (GetKeyState(i32::from(VK_MENU)) as u16 & 0x8000) != 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_alt_modifier_held() -> bool {
    false
}

/// Returns `true` when Alt (Option on macOS) is currently held.
pub fn is_alt_modifier_held(ui: &Ui<'_>) -> bool {
    if let Some(ov) = ALT_MODIFIER_TEST_OVERRIDE.with(Cell::get) {
        return ov;
    }
    if ui.input().shortcuts.iter().any(|s| s.mods.alt) {
        return true;
    }
    platform_alt_modifier_held()
}

/// Measured macOS traffic-light geometry in logical window coordinates (origin at top-left).
#[derive(Debug, Clone, Copy)]
pub struct TrafficLightMetrics {
    /// Right edge (`x + width`) of the green zoom button relative to the window's left edge.
    pub right_x: f32,
    /// Vertical center of the traffic lights relative to the window's top edge.
    pub center_y: f32,
}

/// Aligns macOS traffic lights to Winc's floating top-bar vertical center (`24.5 pt` from the
/// window top) and returns live traffic-light coordinates, or `None` on non-macOS / fullscreen /
/// headless windows.
#[cfg(not(target_os = "macos"))]
pub fn sync_macos_titlebar(_ui: &Ui<'_>) -> Option<TrafficLightMetrics> {
    None
}

#[cfg(target_os = "macos")]
fn ensure_macos_system_menus() {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::rc::{Allocated, Retained, autoreleasepool};
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{class, msg_send, sel};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Relaxed) {
        return;
    }

    const UTF8: usize = 4;
    /// `NSEventModifierFlagControl` (`1 << 18`).
    const MOD_CONTROL: usize = 1 << 18;
    /// `NSEventModifierFlagCommand` (`1 << 20`).
    const MOD_COMMAND: usize = 1 << 20;

    let ns_string = |text: &str| -> Option<Retained<AnyObject>> {
        // SAFETY: `alloc` is immediately initialized with valid UTF-8 bytes and length.
        unsafe {
            let s: Allocated<AnyObject> = msg_send![class!(NSString), alloc];
            let bytes = text.as_ptr().cast::<c_void>();
            msg_send![s, initWithBytes: bytes, length: text.len(), encoding: UTF8]
        }
    };

    let new_menu = |title: &str| -> Option<Retained<AnyObject>> {
        let title = ns_string(title)?;
        // SAFETY: `NSMenu` allocated and initialized on the main AppKit thread.
        unsafe {
            let menu: Allocated<AnyObject> = msg_send![class!(NSMenu), alloc];
            msg_send![menu, initWithTitle: &*title]
        }
    };

    let new_item = |title: &str,
                    action: Option<Sel>,
                    key_equiv: &str,
                    mask: Option<usize>|
     -> Option<Retained<AnyObject>> {
        let title = ns_string(title)?;
        let key = ns_string(key_equiv)?;
        // SAFETY: `NSMenuItem` allocated and initialized on the main AppKit thread;
        // `Option<Sel>` encodes as a nullable `SEL`.
        unsafe {
            let item: Allocated<AnyObject> = msg_send![class!(NSMenuItem), alloc];
            let item: Option<Retained<AnyObject>> =
                msg_send![item, initWithTitle: &*title, action: action, keyEquivalent: &*key];
            if let (Some(item), Some(mask)) = (item.as_deref(), mask) {
                let _: () = msg_send![item, setKeyEquivalentModifierMask: mask];
            }
            item
        }
    };

    autoreleasepool(|_| {
        // SAFETY: Runs on the main AppKit UI thread after winit's `applicationDidFinishLaunching:`
        // has installed the default Application menu. Every returned pointer is null-checked.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let Some(app) = app.as_ref() else {
                return;
            };
            let main_menu: *mut AnyObject = msg_send![app, mainMenu];
            let Some(main_menu) = main_menu.as_ref() else {
                return;
            };

            // If another subsystem already registered a Windows menu, leave it intact.
            let existing_win_menu: *mut AnyObject = msg_send![app, windowsMenu];
            if !existing_win_menu.is_null() {
                INSTALLED.store(true, Ordering::Relaxed);
                return;
            }

            // 1) Minimal Edit menu (no Cmd+C/V/X/A/Z items so cpui keeps full text/terminal
            //    control, while macOS auto-populates Emoji & Symbols `⌃⌘Space`/`Fn+E` & Dictation).
            if let (Some(edit_item), Some(edit_menu)) =
                (new_item("Edit", None, "", None), new_menu("Edit"))
            {
                let _: () = msg_send![&*edit_item, setSubmenu: &*edit_menu];
                let _: () = msg_send![main_menu, addItem: &*edit_item];
            }

            // 2) View menu with native Enter/Exit Full Screen (`⌃⌘F` and `Fn+F`).
            if let (Some(view_item), Some(view_menu)) =
                (new_item("View", None, "", None), new_menu("View"))
            {
                if let Some(fs_item) = new_item(
                    "Enter Full Screen",
                    Some(sel!(toggleFullScreen:)),
                    "f",
                    Some(MOD_CONTROL | MOD_COMMAND),
                ) {
                    let _: () = msg_send![&*view_menu, addItem: &*fs_item];
                }
                let _: () = msg_send![&*view_item, setSubmenu: &*view_menu];
                let _: () = msg_send![main_menu, addItem: &*view_item];
                let _: () = msg_send![&*view_menu, update];
            }

            // 3) Window menu registered via `[NSApp setWindowsMenu:]` so macOS automatically
            //    injects Sequoia's "Move & Resize" (`Fn+Ctrl+F` Fill, `Fn+Ctrl+C` Center,
            //    `Fn+Ctrl+Arrows` Tile, `Fn+Ctrl+R` Restore), `⌘M` Minimize, `⌘\`` cycling, etc.
            if let (Some(win_item), Some(win_menu)) =
                (new_item("Window", None, "", None), new_menu("Window"))
            {
                if let Some(min_item) = new_item(
                    "Minimize",
                    Some(sel!(performMiniaturize:)),
                    "m",
                    Some(MOD_COMMAND),
                ) {
                    let _: () = msg_send![&*win_menu, addItem: &*min_item];
                }
                if let Some(zoom_item) =
                    new_item("Zoom", Some(sel!(performZoom:)), "", None)
                {
                    let _: () = msg_send![&*win_menu, addItem: &*zoom_item];
                }
                let sep: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
                if let Some(sep) = sep.as_ref() {
                    let _: () = msg_send![&*win_menu, addItem: sep];
                }
                if let Some(front_item) = new_item(
                    "Bring All to Front",
                    Some(sel!(arrangeInFront:)),
                    "",
                    None,
                ) {
                    let _: () = msg_send![&*win_menu, addItem: &*front_item];
                }
                let _: () = msg_send![&*win_item, setSubmenu: &*win_menu];
                let _: () = msg_send![main_menu, addItem: &*win_item];
                let _: () = msg_send![app, setWindowsMenu: &*win_menu];
                let _: () = msg_send![&*win_menu, update];
                INSTALLED.store(true, Ordering::Relaxed);
            }
        }
    });
}

#[cfg(target_os = "macos")]
pub fn sync_macos_titlebar(ui: &Ui<'_>) -> Option<TrafficLightMetrics> {
    use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use objc2::encode::{Encode, Encoding};
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    ensure_macos_system_menus();

    /// `NSWindowStyleMaskFullScreen`.
    const FULL_SCREEN: usize = 1 << 14;
    /// `NSWindowButton`: close (`0`) and zoom (`2`, rightmost green traffic light).
    const CLOSE_BUTTON: usize = 0;
    const ZOOM_BUTTON: usize = 2;
    /// Target vertical center of traffic lights in top-down window points, matching Winc:
    /// outer shell padding (`5pt`) + card border (`1pt`) + half of `37pt` top bar (`18.5pt`).
    const TARGET_CENTER_Y: f64 = 24.5;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    // SAFETY: Matches CoreGraphics 64-bit `CGPoint` (two `double`s, `#[repr(C)]`, same order).
    unsafe impl Encode for CGPoint {
        const ENCODING: Encoding =
            Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }

    // SAFETY: Matches CoreGraphics 64-bit `CGRect` (`CGPoint` + `CGSize`, four `double`s).
    unsafe impl Encode for CGRect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]),
                Encoding::Struct("CGSize", &[Encoding::Double, Encoding::Double]),
            ],
        );
    }

    let handle = ui.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };

    // SAFETY: Called on the main AppKit UI thread with a live `NSView` handle from `cpui`.
    // Every returned pointer is null-checked before messaging.
    unsafe {
        let ns_view: &AnyObject = appkit.ns_view.cast().as_ref();
        let ns_window: *mut AnyObject = msg_send![ns_view, window];
        let ns_window = ns_window.as_ref()?;

        let mask: usize = msg_send![ns_window, styleMask];
        if mask & FULL_SCREEN != 0 {
            return None;
        }

        let close_btn: *mut AnyObject = msg_send![ns_window, standardWindowButton: CLOSE_BUTTON];
        let zoom_btn: *mut AnyObject = msg_send![ns_window, standardWindowButton: ZOOM_BUTTON];
        let (close_btn, zoom_btn) = (close_btn.as_ref()?, zoom_btn.as_ref()?);

        let hidden: bool = msg_send![zoom_btn, isHidden];
        if hidden {
            return None;
        }

        let win_frame: CGRect = msg_send![ns_window, frame];
        let measure = || -> (f64, f64) {
            let bounds: CGRect = msg_send![zoom_btn, bounds];
            let in_win: CGRect =
                msg_send![zoom_btn, convertRect: bounds, toView: std::ptr::null::<AnyObject>()];
            let right_x = (in_win.x + in_win.w).max(0.0);
            let center_y = (win_frame.h - (in_win.y + in_win.h * 0.5)).max(0.0);
            (right_x, center_y)
        };

        let (_, current_center_y) = measure();
        let delta_down = TARGET_CENTER_Y - current_center_y;

        // Shift `NSTitlebarContainerView` (`close.superview.superview`) down so all three
        // traffic lights and their hover tracking area move together without adding an NSToolbar.
        if delta_down.abs() > 0.5 && (-12.0..24.0).contains(&delta_down) {
            let titlebar_view: *mut AnyObject = msg_send![close_btn, superview];
            let titlebar_container: *mut AnyObject = match titlebar_view.as_ref() {
                Some(tv) => msg_send![tv, superview],
                None => std::ptr::null_mut(),
            };
            if let Some(container) = titlebar_container.as_ref() {
                let container_frame: CGRect = msg_send![container, frame];
                if container_frame.h > 10.0
                    && container_frame.h < 80.0
                    && container_frame.w >= win_frame.w - 4.0
                {
                    let new_origin = CGPoint {
                        x: container_frame.x,
                        y: container_frame.y - delta_down,
                    };
                    let _: () = msg_send![container, setFrameOrigin: new_origin];
                }
            }
        }

        let (right_x, center_y) = measure();
        Some(TrafficLightMetrics {
            right_x: right_x as f32,
            center_y: center_y as f32,
        })
    }
}
