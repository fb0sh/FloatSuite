//! macOS traffic-light vertical alignment so AppKit window controls (`close`/`minimize`/`zoom`)
//! sit cleanly centered inside FloatSuite's floating Winc-style top bar without attaching an
//! `NSToolbar` (which would intercept clicks on custom top-bar controls).

use cpui::Ui;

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
pub fn sync_macos_titlebar(ui: &Ui<'_>) -> Option<TrafficLightMetrics> {
    use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use objc2::encode::{Encode, Encoding};
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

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
