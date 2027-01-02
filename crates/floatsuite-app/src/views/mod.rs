//! Workbench shell, Winc-style floating cards, tab bar, shortcut welcome launcher, and status bar.

pub mod ai_sidebar;
pub mod browser_console;
pub mod file_editor;
pub mod find_bar;
pub mod fuzzer;
pub mod global_search;
pub mod history;
pub mod markdown;
pub mod markdown_doc;
pub mod notice;
pub mod plugin_menu;
pub mod plugin_page;
pub mod plugins;
pub mod proxy;
pub mod quick_codec;
pub mod quick_open;
pub mod repeater;
pub mod response_render;
pub mod rich_preview;
pub mod settings;
pub mod sidebar;
pub mod site;
pub mod sqlite_viewer;
pub mod sse_view;
pub mod syntax;
pub mod terminal;
pub mod toml_editor;
pub mod toml_meta;
pub mod webview_host;
pub mod ws_repeater;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, FileDialog, IconName, Key, Motion, Place, Rect, Scrollbar, Side,
    Sizing, Tone, Ui,
};

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::file_dialog::{self, DialogPurpose};
use crate::state::{
    BottomTerminalDrag, CaExportFormat, CsvViewMode, DEFAULT_BOTTOM_TERMINAL_HEIGHT,
    DEFAULT_SIDEBAR_WIDTH, FloatSuiteApp, MarkdownViewMode, NoticeTone, SettingsSection,
    SidebarDrag, TabKind, ThemeMode,
};

/// Sidebar expand/collapse slide duration matching Winc (`SIDEBAR_ANIMATION = 200ms`).
const SIDEBAR_MOTION_SECS: f32 = 0.20;
/// Outer margin around floating cards (`5pt`).
const ISLAND_MARGIN: f32 = 5.0;
/// Gap (and invisible drag hit area) between sidebar card and right pane card, matching Winc's
/// `ISLAND_GAP = 6.0`.
const ISLAND_GAP: f32 = 6.0;
/// Minimum right-pane width preserved while widening the sidebar, matching Winc's `320pt`.
const MIN_RIGHT_PANE_WIDTH: f32 = 320.0;
/// Minimum width of the right-side AI assistant panel in logical pixels.
const MIN_AI_PANEL_WIDTH: f32 = 280.0;

/// Horizontal drag distance in logical pixels before a tab press enters reorder drag mode.
const TAB_DRAG_THRESHOLD_PX: f32 = 6.0;

fn min_sidebar_width(chrome: TopBarChrome) -> f32 {
    // Base minimum keeps `[FS] name ∨` and toolbar icons legible; on macOS / left-button chrome
    // also reserve room for traffic lights + collapse button + `[Files|Search|Modules]` pill.
    let chrome_min = if chrome.left_pad > 20.0 {
        chrome.left_pad + 28.0 + 96.0 + 18.0
    } else {
        196.0
    };
    chrome_min.max(196.0).round()
}

fn max_sidebar_width(window_width: f32, min_w: f32, ai_panel_visible: bool) -> f32 {
    let ai_taken = if ai_panel_visible {
        MIN_AI_PANEL_WIDTH + ISLAND_GAP
    } else {
        0.0
    };
    (window_width - 2.0 * ISLAND_MARGIN - ISLAND_GAP - ai_taken - MIN_RIGHT_PANE_WIDTH).max(min_w)
}

/// Computes non-mutating display widths `(sidebar_w, ai_w)` so the center workspace card always
/// preserves `>= MIN_RIGHT_PANE_WIDTH` (320px) whenever the window can accommodate it, without
/// overwriting the user's saved panel widths.
fn compute_mutual_panel_widths(
    win_w: f32,
    sidebar_active: bool,
    sidebar_width: f32,
    min_sb: f32,
    ai_active: bool,
    ai_width: f32,
    min_ai: f32,
) -> (f32, f32) {
    match (sidebar_active, ai_active) {
        (false, false) => (sidebar_width.max(min_sb).round(), ai_width.max(min_ai).round()),
        (true, false) => {
            let budget =
                (win_w - 2.0 * ISLAND_MARGIN - ISLAND_GAP - MIN_RIGHT_PANE_WIDTH).max(0.0);
            let sb = if budget >= min_sb {
                sidebar_width.clamp(min_sb, budget).round()
            } else {
                budget.floor().max(0.0)
            };
            (sb, ai_width.max(min_ai).round())
        }
        (false, true) => {
            let budget =
                (win_w - 2.0 * ISLAND_MARGIN - ISLAND_GAP - MIN_RIGHT_PANE_WIDTH).max(0.0);
            let ai = if budget >= min_ai {
                ai_width.clamp(min_ai, budget).round()
            } else {
                budget.floor().max(0.0)
            };
            (sidebar_width.max(min_sb).round(), ai)
        }
        (true, true) => {
            let both_budget =
                (win_w - 2.0 * ISLAND_MARGIN - 2.0 * ISLAND_GAP - MIN_RIGHT_PANE_WIDTH).max(0.0);
            let want_sb = sidebar_width.max(min_sb);
            let want_ai = ai_width.max(min_ai);
            if want_sb + want_ai <= both_budget {
                (want_sb.round(), want_ai.round())
            } else if min_sb + min_ai <= both_budget {
                let surplus = both_budget - min_sb - min_ai;
                let excess_sb = (want_sb - min_sb).max(0.0);
                let excess_ai = (want_ai - min_ai).max(0.0);
                let total_excess = excess_sb + excess_ai;
                let sb = if total_excess > 0.0 {
                    (min_sb + surplus * (excess_sb / total_excess)).floor()
                } else {
                    min_sb.floor()
                };
                let ai = (both_budget - sb).clamp(min_ai, want_ai).floor();
                (sb, ai)
            } else {
                let min_sum = (min_sb + min_ai).max(1.0);
                let scale = (both_budget / min_sum).clamp(0.0, 1.0);
                let sb = (min_sb * scale).floor().max(0.0);
                let ai = (both_budget - sb).floor().max(0.0);
                (sb, ai)
            }
        }
    }
}

/// Outer cool-neutral window frame color matching Winc's floating-card shell (`#E8EBF0`).
pub(crate) fn shell_bg(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x13161b)
    } else {
        Color::hex(0xe8ebf0)
    }
}

/// Subtle off-white fill for the left floating sidebar card (matching Winc `#FBFBFC`).
pub(crate) fn sidebar_bg(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x1b1f27)
    } else {
        Color::hex(0xfbfbfc)
    }
}

/// Concentric floating-card corner radius (`12pt` on macOS to track Tahoe's outer window curve
/// smoothly across the `5pt` shell margin; `10pt` on Linux/Windows).
pub(crate) const CARD_RADIUS: f32 = if cfg!(target_os = "macos") { 12.0 } else { 10.0 };

/// Soft elevation shadow matching Winc's borderless floating paper cards in light mode.
pub(crate) fn card_shadow(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x000000).alpha(0.28)
    } else {
        Color::hex(0x0f172a).alpha(0.055)
    }
}

/// Delicate floating-card border color (used only in dark mode; light mode uses Winc's borderless
/// elevated paper sheet + whisper-soft ambient shadow).
pub(crate) fn card_border(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x2a303d)
    } else {
        Color::hex(0xe2e5ec)
    }
}

/// Calm slate-gray ink for toolbar/sidebar chrome icons (matching Winc `#5C6470`).
pub(crate) fn chrome_icon(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x94a3b8)
    } else {
        Color::hex(0x5c6470)
    }
}

/// Runs `f` with `theme.foreground` softened to Winc's calm slate chrome ink (`#5C6470` light),
/// so ghost icon buttons (`[◧]`, `[📁]`, `[+📄]`, `···`, `+`, `[⬓]`) match Winc's stroke weight.
pub(crate) fn with_chrome_icons<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let mut icon_theme = ui.theme();
    icon_theme.foreground = chrome_icon(icon_theme.is_dark());
    ui.with_theme(icon_theme, f)
}

/// Runs `f` with Winc's top-bar chrome proportions (`16pt` crisp icon glyphs inside `28×28`
/// buttons, calm `#5C6470` slate ink) so `[◧]`, `[⬓]`, `+`, and `[Files|Modules]` balance cleanly
/// with macOS traffic lights.
pub(crate) fn with_top_chrome_icons<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let mut icon_theme = ui.theme();
    icon_theme.foreground = chrome_icon(icon_theme.is_dark());
    icon_theme.font_size = 14.0;
    icon_theme.control_height = 28.0;
    icon_theme.control_height_sm = 26.0;
    ui.with_theme(icon_theme, f)
}

/// Runs `f` with unified `12pt` toolbar typography and calm slate ink so inline checkboxes/switches
/// match the exact visual scale of neighboring `.small()` inputs, selects, and buttons.
pub(crate) fn with_toolbar_controls<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let mut bar_theme = ui.theme();
    bar_theme.font_size = 12.0;
    bar_theme.foreground = if bar_theme.is_dark() {
        Color::hex(0xb8c2d1)
    } else {
        Color::hex(0x4b5563)
    };
    ui.with_theme(bar_theme, f)
}

/// Computes `(current_px, min_pane_px, max_first_px)` for a proportional horizontal two-pane
/// `ui.resizable`, keeping both panes balanced when the AI sidebar toggles or the window narrows.
pub(crate) fn responsive_split_bounds(avail_w: f32, ratio: f32) -> (f32, f32, f32) {
    let w = avail_w.max(1.0);
    let min_pane = (w * 0.28).clamp(150.0, 240.0).min((w * 0.45).max(1.0));
    let max_first = (w - min_pane).max(min_pane);
    let current = (w * ratio).clamp(min_pane, max_first);
    (current, min_pane, max_first)
}

/// Renders a quiet Winc-style centered empty state (`13pt` muted slate instead of loud `17pt` black).
pub(crate) fn show_quiet_empty(ui: &mut Ui<'_>, icon: IconName, message: impl std::fmt::Display) {
    let t = ui.theme();
    ui.column().items_center().gap(8).children(|ui| {
        ui.icon(icon)
            .size(20)
            .text_color(t.muted_foreground.alpha(0.55));
        ui.text(format_args!("{message}"))
            .text_size(13)
            .muted();
    });
}

/// Soft cool-tinted active tab pill fill (matching Winc `#EAEFF8`).
pub(crate) fn active_tab_bg(is_dark: bool) -> Color {
    if is_dark {
        Color::hex(0x272f3e)
    } else {
        Color::hex(0xeaeff8)
    }
}

/// Computed top-bar metrics aligned to macOS traffic lights when present.
#[derive(Debug, Clone, Copy)]
pub struct TopBarChrome {
    pub height: f32,
    pub left_pad: f32,
}

fn chrome_from_traffic_lights(m: crate::macos_titlebar::TrafficLightMetrics) -> TopBarChrome {
    const SHELL_PAD: f32 = 5.0;
    let height = ((m.center_y - SHELL_PAD) * 2.0).clamp(36.0, 44.0);
    // Align `[◧]` glyph at x ≈ 96pt (17pt past green dot right edge), matching Winc.
    // For a 28×28 button with a 16pt icon, internal left inset is 6pt -> button left = right_x + 11pt.
    let left_pad = (m.right_x - SHELL_PAD + 11.0).max(10.0);
    TopBarChrome { height, left_pad }
}

fn compute_top_bar_chrome(ui: &Ui<'_>) -> TopBarChrome {
    const SHELL_PAD: f32 = 5.0;

    if let Some(m) = crate::macos_titlebar::sync_macos_titlebar(ui) {
        chrome_from_traffic_lights(m)
    } else {
        let insets = ui.title_bar_insets();
        if insets.left > 0.0 {
            let approx_green_right = (insets.left + 56.0) * 0.5;
            let left_pad = (approx_green_right - SHELL_PAD + 11.0).max(10.0);
            TopBarChrome {
                height: 38.0,
                left_pad,
            }
        } else {
            TopBarChrome {
                height: 38.0,
                left_pad: 10.0,
            }
        }
    }
}

/// Maps an HTTP status code to a semantic `cpui::Tone` for badges.
pub(crate) fn status_tone(code: u16) -> Tone {
    if (200..300).contains(&code) {
        Tone::Success
    } else if (300..400).contains(&code) {
        Tone::Accent
    } else if (400..500).contains(&code) {
        Tone::Warning
    } else if code >= 500 {
        Tone::Danger
    } else {
        Tone::Neutral
    }
}

/// Returns a display file name without allocating when the path's file name is valid UTF-8.
pub(crate) fn path_name_cow(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map(|n| n.to_string_lossy())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy())
}

enum TabBarAction {
    Activate(u64),
    Reorder { tab_id: u64, target_slot: usize },
    Close(u64),
    CloseOthers(u64),
    CloseUnpinned,
    TogglePin(u64),
    PromptRename(u64),
    DemoteTerminalToPanel(u64),
    OpenFolder,
    OpenWorkspace(PathBuf),
    NewRepeater,
    NewWsRepeater,
    NewTerminal,
    OpenHistory,
    OpenProxy,
    OpenPlugins,
    OpenReleaseNotes,
    ToggleIntercept,
    ToggleSidebar,
    ToggleBottomTerminal,
    SetMarkdownMode(u64, MarkdownViewMode),
    SetCsvMode(u64, CsvViewMode),
}

/// Renders the entire Winc-style FloatSuite workbench (floating sidebar + main card + shell footer).
pub fn show_workbench(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    app.preview_webview_slot = None;
    app.preview_webview_obscured = false;
    if let Some(curl) = app.history.pending_curl_clipboard.take() {
        app.clipboard.write_text(ui, &curl);
        app.status_message = Some("已复制为 curl 命令".to_owned());
    }
    if let Some(plugin_clip) = app.plugins.pending_clipboard_text.take() {
        app.clipboard.write_text(ui, &plugin_clip);
    }
    while let Some((msg, tone)) = app.pending_toasts.pop_front() {
        ui.toast(msg).tone(tone);
    }
    let window_focused = ui.window_focused();
    if window_focused && !app.plugins.was_window_focused {
        app.check_plugin_mtime_on_focus();
        app.check_config_mtime_on_focus();
    }
    app.plugins.was_window_focused = window_focused;
    let active_tab_is_ai_chat = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
    if !app.ai_panel_visible && !active_tab_is_ai_chat {
        app.ai.input_focused = false;
    }
    // Debounced global workspace search trigger (zero idle repaint when no deadline is armed).
    if let Some(deadline) = app.global_search.debounce_deadline {
        let now = std::time::Instant::now();
        if now >= deadline {
            app.global_search.debounce_deadline = None;
            app.start_global_search();
        } else {
            ui.request_repaint_after(deadline.saturating_duration_since(now));
        }
    }
    dispatch_actions(app, ui);
    app.terminal_focused = false;
    handle_file_dialogs(app, ui);
    let dropped_external: Vec<PathBuf> = ui.dropped_files().to_vec();
    if !dropped_external.is_empty() {
        app.handle_external_dropped_files(&dropped_external);
    }

    // Strict top-down z-order Escape consumption before lower panes (Find Bar / Editor / Terminal)
    // render so pressing Esc to close a modal, Quick Open, Go to Line, or Notice Center never
    // leaks into layers underneath.
    if ui.is_dialog_open("ai_global_write_approval_modal") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("ai_global_write_approval_modal");
            app.resolve_ai_write_approval(crate::ai_tools::AiWriteApprovalDecision::Deny);
        }
    } else if ui.is_dialog_open("plugin_diff_modal") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("plugin_diff_modal");
            app.plugin_diff_modal = None;
        }
    } else if ui.is_dialog_open("plugin_store_github_install_modal") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("plugin_store_github_install_modal");
            app.plugins.store.github_dialog_open = false;
        }
    } else if ui.is_dialog_open("workspace_trust_modal") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("workspace_trust_modal");
        }
    } else if ui.is_dialog_open("rename_tab_modal") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("rename_tab_modal");
            app.rename_tab_id = None;
            app.rename_tab_input.clear();
        }
    } else if ui.is_dialog_open("delete_tree_entry") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("delete_tree_entry");
            app.pending_delete_paths.clear();
        }
    } else if ui.is_dialog_open("reset_settings_section_confirm") {
        if ui.take_key(Key::Escape) {
            ui.close_dialog("reset_settings_section_confirm");
        }
    } else if app.quick_open.open {
        if ui.take_key(Key::Escape) {
            app.close_quick_open();
        }
    } else if app.goto_line.open {
        if ui.take_key(Key::Escape) {
            app.cancel_goto_line();
        }
    } else if app.notices.panel_open && ui.take_key(Key::Escape) {
        app.notices.panel_open = false;
    }

    let base_theme = ui.theme();
    let is_dark = base_theme.is_dark();
    let outer_bg = shell_bg(is_dark);
    let chrome = compute_top_bar_chrome(ui);
    let (win_w, _) = ui.window_size();
    let min_w = min_sidebar_width(chrome);
    let max_w = max_sidebar_width(win_w, min_w, app.ai_panel_visible);

    // Winc `Drag::Splitter` behavior:
    // - Smooth integer-pixel resize between `min_w` and `max_w` (reserving >=320px center pane
    //   plus the right AI panel's minimum width when open)
    // - Dragging below `min_w / 2` auto-collapses the sidebar (preserving pre-drag width for reopen)
    // - Dragging back right past `min_w / 2` in the same unbroken drag reopens the sidebar
    if let Some(drag) = app.sidebar_drag {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            app.sidebar_drag = None;
        } else {
            ui.set_cursor(CursorIcon::ResizeHorizontal);
            if let Some((px, _)) = ui.pointer() {
                let wanted = drag.start_width + (px - drag.start_x);
                if wanted < min_w / 2.0 {
                    if app.sidebar_visible {
                        app.sidebar_width = drag.start_width;
                        app.sidebar_visible = false;
                    }
                } else {
                    app.sidebar_width = wanted.clamp(min_w, max_w).round();
                    if !app.sidebar_visible {
                        app.sidebar_visible = true;
                    }
                }
            }
        }
    }

    // Right-side AI assistant panel: mirrors the left sidebar's drag/collapse/animation model.
    let ai_min_w = MIN_AI_PANEL_WIDTH;
    let left_min_taken = if app.sidebar_visible {
        min_w + ISLAND_GAP
    } else {
        0.0
    };
    let ai_max_w =
        (win_w - 2.0 * ISLAND_MARGIN - left_min_taken - ISLAND_GAP - MIN_RIGHT_PANE_WIDTH)
            .max(ai_min_w);
    if let Some(drag) = app.ai_panel_drag {
        let input = ui.input();
        if !input.down || input.released || input.cancel {
            app.ai_panel_drag = None;
        } else {
            ui.set_cursor(CursorIcon::ResizeHorizontal);
            if let Some((px, _)) = ui.pointer() {
                let wanted = drag.start_width + (drag.start_x - px);
                if wanted < ai_min_w / 2.0 {
                    if app.ai_panel_visible {
                        app.ai_panel_width = drag.start_width;
                        app.ai_panel_visible = false;
                    }
                } else {
                    app.ai_panel_width = wanted.clamp(ai_min_w, ai_max_w).round();
                    if !app.ai_panel_visible {
                        app.ai_panel_visible = true;
                        app.ai.focus_input_requested = true;
                    }
                }
            }
        }
    }

    let sidebar_target = if app.sidebar_visible { 1.0 } else { 0.0 };
    let sidebar_progress = ui
        .animate_with(
            "sidebar_slide",
            sidebar_target,
            Motion::new(SIDEBAR_MOTION_SECS).ease_out(),
        )
        .clamp(0.0, 1.0);
    let ai_target = if app.ai_panel_visible { 1.0 } else { 0.0 };
    let ai_progress = ui
        .animate_with(
            "ai_panel_slide",
            ai_target,
            Motion::new(SIDEBAR_MOTION_SECS).ease_out(),
        )
        .clamp(0.0, 1.0);
    let (clamped_w, ai_clamped_w) = compute_mutual_panel_widths(
        win_w,
        app.sidebar_visible || sidebar_progress > 0.001,
        app.sidebar_width,
        min_w,
        app.ai_panel_visible || ai_progress > 0.001,
        app.ai_panel_width,
        ai_min_w,
    );
    let mut ai_action: Option<ai_sidebar::AiSidebarAction> = None;

    let sidebar_visible_w = if app.sidebar_visible && sidebar_progress >= 0.999 {
        clamped_w
    } else if sidebar_progress > 0.001 {
        (clamped_w * sidebar_progress).round().max(1.0)
    } else {
        0.0
    };
    let sidebar_gap_w = if app.sidebar_visible && sidebar_progress >= 0.999 {
        ISLAND_GAP
    } else if sidebar_progress > 0.001 {
        (ISLAND_GAP * sidebar_progress).round()
    } else {
        0.0
    };
    let right_card_left_x = ISLAND_MARGIN + sidebar_visible_w + sidebar_gap_w;

    let linux_border = cfg!(target_os = "linux") && !ui.window_maximized();
    ui.stack().fill().children(|ui| {
    ui.column()
        .fill()
        .bg(outer_bg)
        .when(linux_border, |c| c.border(1.0, card_border(is_dark)))
        .children(|ui| {
            ui.row()
                .w_fill()
                .h_fill()
                .pt(ISLAND_MARGIN)
                .px(ISLAND_MARGIN)
                .children(|ui| {
                    if app.sidebar_visible && sidebar_progress >= 0.999 {
                        ui.column().w(clamped_w).h_fill().children(|ui| {
                            sidebar::show_sidebar(app, chrome, ui);
                        });

                        // Clean invisible 6px Winc island gap: no hover/focus line, only
                        // `ResizeHorizontal` cursor, drag resize / drag-to-collapse, and
                        // double-click to reset to default width.
                        let splitter = ui
                            .canvas(ISLAND_GAP, Sizing::FILL)
                            .aria_role(Role::Splitter)
                            .aria_label("侧栏宽度分隔条")
                            .aria_range(
                                f64::from(clamped_w),
                                f64::from(min_w.min(clamped_w)),
                                f64::from(max_w.max(clamped_w)),
                            )
                            .track_pointer()
                            .paint(|_| {});
                        ui.grab(&splitter);
                        if splitter.hovered() || app.sidebar_drag.is_some() {
                            ui.set_cursor(CursorIcon::ResizeHorizontal);
                        }
                        if splitter.double_clicked() {
                            app.sidebar_drag = None;
                            app.sidebar_width = DEFAULT_SIDEBAR_WIDTH.clamp(min_w, max_w).round();
                        } else if splitter.pressed()
                            && app.sidebar_drag.is_none()
                            && let Some((px, _)) = ui.pointer()
                        {
                            app.sidebar_drag = Some(SidebarDrag {
                                start_x: px,
                                start_width: clamped_w,
                            });
                        }
                    } else if sidebar_progress > 0.001 {
                        // Winc-style horizontal slide: full-width sidebar card translates out
                        // to the left (`slide_x = visible_w - full_w`) inside a clipping slot,
                        // fading smoothly so its header controls never clash with the stationary
                        // top-left sidebar toggle icon.
                        let full_w = clamped_w;
                        let visible_w = sidebar_visible_w;
                        let slide_x = visible_w - full_w;
                        let card_gap = sidebar_gap_w;
                        let card_alpha = (sidebar_progress * sidebar_progress).clamp(0.0, 1.0);
                        ui.row()
                            .w(visible_w)
                            .h_fill()
                            .overflow_hidden()
                            .translate(slide_x, 0.0)
                            .opacity(card_alpha)
                            .children(|ui| {
                                ui.column().w(full_w).h_fill().children(|ui| {
                                    sidebar::show_sidebar(app, chrome, ui);
                                });
                            });
                        ui.canvas(card_gap, Sizing::FILL)
                            .pointer_events_none()
                            .paint(|_| {});
                    }

                    // Center workspace card always fills the space left between both side panels.
                    // `min_w(0)` is essential so wide content (e.g. plugin tables/grids or long
                    // tab bars) shrinks inside the middle pane instead of pushing the right AI
                    // panel past the window edge.
                    ui.column().fill().min_w(0).children(|ui| {
                        show_right_pane(app, chrome, right_card_left_x, ui);
                    });

                    let ai_full = app.ai_panel_visible && ai_progress >= 0.999;
                    let ai_anim = !ai_full && ai_progress > 0.001;
                    // Re-apply composer focus when the slide-in finishes transitioning from
                    // `ai_anim` to `ai_full` (their outer containers differ, which changes widget ID).
                    let ai_just_settled = ui.local_mut("ai_panel_was_full", || false, |was| {
                        let settled = ai_full && !*was;
                        *was = ai_full;
                        settled
                    });
                    if ai_just_settled {
                        app.ai.focus_input_requested = true;
                    }
                    if ai_full {
                        // Clean invisible 6px splitter mirroring the left sidebar separator.
                        let splitter = ui
                            .canvas(ISLAND_GAP, Sizing::FILL)
                            .aria_role(Role::Splitter)
                            .aria_label("AI 面板宽度分隔条")
                            .aria_range(
                                f64::from(ai_clamped_w),
                                f64::from(ai_min_w.min(ai_clamped_w)),
                                f64::from(ai_max_w.max(ai_clamped_w)),
                            )
                            .track_pointer()
                            .paint(|_| {});
                        ui.grab(&splitter);
                        if splitter.hovered() || app.ai_panel_drag.is_some() {
                            ui.set_cursor(CursorIcon::ResizeHorizontal);
                        }
                        if splitter.double_clicked() {
                            app.ai_panel_drag = None;
                            app.ai_panel_width =
                                crate::state::DEFAULT_AI_PANEL_WIDTH
                                    .clamp(ai_min_w, ai_max_w)
                                    .round();
                        } else if splitter.pressed()
                            && app.ai_panel_drag.is_none()
                            && let Some((px, _)) = ui.pointer()
                        {
                            app.ai_panel_drag = Some(SidebarDrag {
                                start_x: px,
                                start_width: ai_clamped_w,
                            });
                        }
                        ui.column().w(ai_clamped_w).h_fill().children(|ui| {
                            ai_action = ai_sidebar::show_ai_panel(app, chrome, ui);
                        });
                    } else if ai_anim {
                        // Mirror of the left sidebar slide: the card translates in from the
                        // right edge (`slide_x = full_w - visible_w`) inside a clipping slot.
                        let full_w = ai_clamped_w;
                        let visible_w = (full_w * ai_progress).round().max(1.0);
                        let slide_x = full_w - visible_w;
                        let card_gap = (ISLAND_GAP * ai_progress).round();
                        let card_alpha = (ai_progress * 1.15).clamp(0.0, 1.0);
                        ui.canvas(card_gap, Sizing::FILL)
                            .pointer_events_none()
                            .paint(|_| {});
                        ui.row()
                            .w(visible_w)
                            .h_fill()
                            .overflow_hidden()
                            .translate(slide_x, 0.0)
                            .opacity(card_alpha)
                            .children(|ui| {
                                ui.column().w(full_w).h_fill().children(|ui| {
                                    ai_action = ai_sidebar::show_ai_panel(app, chrome, ui);
                                });
                            });
                    }
                });

            show_status_bar(app, ui);

            notice::show_notice_overlay(app, ui);
        });

    // Stationary Winc-style top-left sidebar toggle icon: stays locked at the exact same pixel
    // coordinate beside macOS traffic lights across expanded, sliding, and collapsed states —
    // flipping icon cleanly in-place with zero jumping, duplication, or traffic-light overlap.
    let toggle_sb_key = cmd_shortcut_label(ui, Cmd::ToggleSidebar);
    ui.row()
        .pt(ISLAND_MARGIN)
        .pl(ISLAND_MARGIN + chrome.left_pad)
        .children(|ui| {
            ui.row().h(chrome.height).items_center().children(|ui| {
                with_top_chrome_icons(ui, |ui| {
                    let (label, icon, tip_prefix) = if app.sidebar_visible {
                        ("折叠侧栏", IconName::Sidebar, "折叠侧栏")
                    } else {
                        ("展开侧栏", IconName::SidebarCollapsed, "展开侧栏")
                    };
                    if ui
                        .button(label)
                        .icon(icon)
                        .icon_only()
                        .ghost()
                        .aria_label(label)
                        .tooltip(format_args!("{tip_prefix} ({toggle_sb_key})"))
                        .clicked()
                    {
                        app.sidebar_visible = !app.sidebar_visible;
                    }
                });
            });
        });

    quick_open::show_navigation_overlays(app, ui);
    });

    show_workspace_trust_modal(app, ui);
    show_plugin_diff_modal(app, ui);
    show_ai_write_approval_modal(app, ui);
    show_ai_btw_modal(app, ui);
    show_close_running_tab_modal(app, ui);

    let webview_obscured = app.preview_webview_obscured
        || app.quick_open.open
        || app.goto_line.open
        || app.notices.panel_open
        || app.trust_prompt_pending
        || ui.is_dialog_open("workspace_trust_modal")
        || app.plugin_diff_modal.is_some()
        || ui.is_dialog_open("plugin_diff_modal")
        || app.plugins.store.github_dialog_open
        || ui.is_dialog_open("plugin_store_github_install_modal")
        || app.ai.pending_write_approval.is_some()
        || ui.is_dialog_open("ai_global_write_approval_modal")
        || app.ai.btw.open
        || ui.is_dialog_open("ai_btw_modal")
        || app.pending_tab_close.is_some()
        || ui.is_dialog_open("confirm_close_running_tab")
        || ui.is_dialog_open("rename_tab_modal")
        || ui.is_dialog_open("delete_tree_entry")
        || ui.is_dialog_open("reset_settings_section_confirm")
        || ui.is_dialog_open("global_replace_confirm")
        || ui.is_dialog_open("clear_history")
        || app.sidebar_modal.is_some()
        || app.sidebar_drag.is_some()
        || app.bottom_terminal_drag.is_some()
        || app.ai_panel_drag.is_some();
    app.preview_webview
        .sync(app.preview_webview_slot.as_ref(), webview_obscured, ui);

    if let Some(act) = ai_action {
        dispatch_ai_sidebar_action(app, ui, act);
    }

    // Sync any status_message written directly by views during this frame and schedule an exact
    // repaint to auto-clear it after 4 seconds (zero idle repaint when no status message is shown).
    app.tick_status_message_timeout();
    if app.status_message.is_some()
        && let Some(set_at) = app.status_message_set_at
    {
        let remaining = crate::state::STATUS_MESSAGE_AUTO_CLEAR.saturating_sub(set_at.elapsed());
        if remaining.is_zero() {
            app.tick_status_message_timeout();
        } else {
            ui.request_repaint_after(remaining);
        }
    }
}

fn dispatch_ai_sidebar_action(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    act: ai_sidebar::AiSidebarAction,
) {
    match act {
        ai_sidebar::AiSidebarAction::Send => app.send_ai_message(),
        ai_sidebar::AiSidebarAction::Queue => app.queue_ai_message(),
        ai_sidebar::AiSidebarAction::Steer => app.steer_ai_message(),
        ai_sidebar::AiSidebarAction::SteerQueued(id) => app.steer_queued_ai_message(id),
        ai_sidebar::AiSidebarAction::RemoveQueued(id) => app.remove_queued_ai_message(id),
        ai_sidebar::AiSidebarAction::NewSession => app.new_ai_session(),
        ai_sidebar::AiSidebarAction::NewSessionTab => app.open_ai_chat_tab(None),
        ai_sidebar::AiSidebarAction::SelectSession(id) => app.select_ai_session(id),
        ai_sidebar::AiSidebarAction::DeleteSession(id) => app.delete_ai_session(id),
        ai_sidebar::AiSidebarAction::SendStarter {
            prompt,
            attach_context,
        } => {
            let ctx = if attach_context {
                app.capture_active_ai_context()
            } else {
                None
            };
            app.send_ai_prompt(prompt, ctx);
        }
        ai_sidebar::AiSidebarAction::Stop => app.stop_ai_chat(),
        ai_sidebar::AiSidebarAction::RetryNow => app.trigger_ai_retry_now(),
        ai_sidebar::AiSidebarAction::Clear => app.clear_ai_chat(),
        ai_sidebar::AiSidebarAction::Regenerate => app.regenerate_last_ai_message(),
        ai_sidebar::AiSidebarAction::ToggleContext => app.toggle_attach_ai_context(),
        ai_sidebar::AiSidebarAction::RemoveContext => {
            app.ai.attached_context = None;
        }
        ai_sidebar::AiSidebarAction::PasteImage(img) => {
            app.attach_ai_clipboard_image(img);
        }
        ai_sidebar::AiSidebarAction::PickImage => {
            file_dialog::show_dialog(
                ui,
                &app.file_dialogs,
                DialogPurpose::AttachAiImage,
                FileDialog::open_file()
                    .title("选择要发送的图片")
                    .filter("图片文件", &["png", "jpg", "jpeg", "webp", "gif"]),
            );
        }
        ai_sidebar::AiSidebarAction::RemoveImage(id) => app.remove_pending_ai_image(id),
        ai_sidebar::AiSidebarAction::SavePluginCode { file_name, source } => {
            app.save_ai_plugin_code(&file_name, &source);
        }
        ai_sidebar::AiSidebarAction::CopyText(text) => {
            app.clipboard.write_text(ui, &text);
            app.status_message = Some("已复制到剪贴板".to_owned());
        }
        ai_sidebar::AiSidebarAction::OpenInEditor(content) => {
            app.open_scratch_editor_tab("AI 回复", "md", content);
        }
        ai_sidebar::AiSidebarAction::ToggleReasoning(msg_id) => {
            if let Some(msg) = app.ai.messages.iter_mut().find(|m| m.id == msg_id) {
                msg.reasoning_expanded = !msg.reasoning_expanded;
            }
        }
        ai_sidebar::AiSidebarAction::CompactContext(focus_hint) => {
            app.compact_ai_context(focus_hint);
        }
        ai_sidebar::AiSidebarAction::ToggleCompactSummary(msg_id) => {
            app.toggle_ai_compact_summary(msg_id);
        }
        ai_sidebar::AiSidebarAction::ToggleCompactEarlier => {
            app.toggle_ai_compact_earlier();
        }
        ai_sidebar::AiSidebarAction::ContinueAfterLimit => {
            app.continue_ai_after_limit();
        }
        ai_sidebar::AiSidebarAction::DismissCompactNotice => {
            app.ai.compact_notice = None;
        }
        ai_sidebar::AiSidebarAction::OpenSettings(section) => {
            app.open_settings_tab(section);
        }
        ai_sidebar::AiSidebarAction::OpenAgentsMd => app.open_agents_md(),
        ai_sidebar::AiSidebarAction::OpenMcpJson => app.open_agents_mcp_json(),
        ai_sidebar::AiSidebarAction::OpenSkillsDir => app.open_agents_skills_dir(),
        ai_sidebar::AiSidebarAction::RefreshMcp => app.refresh_mcp_servers(),
        ai_sidebar::AiSidebarAction::PromoteToMainTab => app.promote_ai_to_main_tab(),
        ai_sidebar::AiSidebarAction::DemoteToSidebar(tab_id) => {
            app.demote_ai_tab_to_sidebar(tab_id);
        }
        ai_sidebar::AiSidebarAction::Close => app.ai_panel_visible = false,
        ai_sidebar::AiSidebarAction::RefreshModels => app.refresh_ai_models(),
        ai_sidebar::AiSidebarAction::RefreshModelInfo => app.lookup_ai_model_info(),
        ai_sidebar::AiSidebarAction::SelectModel(model) => app.select_ai_model(model),
        ai_sidebar::AiSidebarAction::SetReasoning(level) => {
            app.set_ai_reasoning_effort(level);
        }
        ai_sidebar::AiSidebarAction::SetPermissionMode(mode) => {
            app.set_ai_permission_mode(mode);
        }
    }
}

fn dispatch_actions(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    // Match Winc's terminal focus arbitration: on Windows/Linux, plain Ctrl+<letter> commands
    // not marked `active_in_terminal` yield to the focused PTY shell so Ctrl+W/Ctrl+S/Ctrl+N
    // do not hijack shell editing; macOS Cmd shortcuts never collide with PTY control bytes.
    let yield_non_terminal_cmds = app.terminal_focused && !cfg!(target_os = "macos");
    // While the AI composer holds focus (in either right sidebar or a main-area AiChat tab),
    // Mod+Enter belongs to AI Send/Steer and must never trigger `Cmd::SendRepeater`.
    let active_tab_is_ai_chat = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
    let ai_input_focused = (app.ai_panel_visible || active_tab_is_ai_chat) && app.ai.input_focused;
    for cmd in Cmd::DISPATCH_ALL {
        let enabled = (!yield_non_terminal_cmds || cmd.active_in_terminal())
            && !(ai_input_focused && cmd == Cmd::SendRepeater);
        ui.set_action_enabled(cmd, enabled);
    }
    for cmd in Cmd::DISPATCH_ALL {
        if ui.action(cmd) {
            app.handle_command(cmd, ui);
        }
    }
}

fn handle_file_dialogs(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    // Poll completed outcomes first so finishing a plugin dialog can immediately dequeue the
    // next waiting plugin dialog on the same frame without stalling until an external event.
    for result in file_dialog::poll_results(ui, &app.file_dialogs) {
        if result.purpose == DialogPurpose::PluginPick {
            if let Some(pending) = app.pending_plugin_dialog.take() {
                let answer = if result.unavailable || result.cancelled {
                    None
                } else if !result.paths.is_empty() {
                    Some(result.paths)
                } else {
                    result.path.map(|p| vec![p])
                };
                let _ = pending.reply_tx.send(answer);
            }
            continue;
        }
        if result.unavailable || result.cancelled {
            match result.purpose {
                DialogPurpose::ExportCa => {
                    app.pending_ca_export_format = None;
                }
                DialogPurpose::SaveScratchFile => {
                    app.pending_save_scratch_tab_id = None;
                }
                DialogPurpose::PickFuzzWordlist => {
                    app.pending_fuzz_wordlist_target = None;
                }
                _ => {}
            }
            if result.unavailable {
                app.status_message =
                    Some("无法打开系统文件对话框，可直接将文件夹拖入窗口".to_owned());
            }
            continue;
        }
        let Some(path) = result.path else {
            continue;
        };
        match result.purpose {
            DialogPurpose::PluginPick => {}
            DialogPurpose::OpenFolder => {
                if let Err(err) = app.open_workspace(path) {
                    app.status_message = Some(err);
                }
            }
            DialogPurpose::ExportCa => {
                let format = app
                    .pending_ca_export_format
                    .take()
                    .unwrap_or(CaExportFormat::Pem);
                let res = match format {
                    CaExportFormat::Pem => app.backend.export_ca_pem(&path),
                    CaExportFormat::Der => app.backend.export_ca_der(&path),
                };
                app.status_message = Some(match res {
                    Ok(()) => format!("已导出 CA 证书: {}", path.display()),
                    Err(err) => err,
                });
            }
            DialogPurpose::ImportPlugin => {
                app.import_plugin_file(&path);
            }
            DialogPurpose::AttachAiImage => {
                app.attach_ai_image_file(&path);
            }
            DialogPurpose::SaveScratchFile => {
                if let Some(tab_id) = app.pending_save_scratch_tab_id.take() {
                    app.save_scratch_file_tab_to(tab_id, path);
                }
            }
            DialogPurpose::PickFuzzWordlist => {
                if let Some((rep_id, set_idx)) = app.pending_fuzz_wordlist_target.take() {
                    app.set_fuzz_wordlist_path(rep_id, set_idx, path);
                }
            }
        }
    }

    if let Some((tab_id, suggested_name)) = app.pending_save_scratch_dialog.take() {
        app.pending_save_scratch_tab_id = Some(tab_id);
        let dialog = FileDialog::save_file()
            .title("保存缓冲区")
            .file_name(&suggested_name);
        app.show_file_dialog(ui, DialogPurpose::SaveScratchFile, dialog);
    }
    if app.pending_plugin_dialog.is_none()
        && let Some(req_item) = app.backend.try_recv_plugin_dialog()
    {
        let mut dialog = match req_item.request.kind {
            floatsuite_plugin::PluginDialogKind::OpenFile => FileDialog::open_file(),
            floatsuite_plugin::PluginDialogKind::OpenFiles => FileDialog::open_files(),
            floatsuite_plugin::PluginDialogKind::OpenFolder => FileDialog::open_folder(),
            floatsuite_plugin::PluginDialogKind::SaveFile => FileDialog::save_file(),
        };
        if let Some(title) = req_item.request.title.as_deref() {
            dialog = dialog.title(title);
        }
        if let Some(dir) = req_item.request.default_dir.as_ref() {
            dialog = dialog.directory(dir);
        }
        if let Some(name) = req_item.request.default_name.as_deref() {
            dialog = dialog.file_name(name);
        }
        for flt in &req_item.request.filters {
            let exts: Vec<&str> = flt.extensions.iter().map(String::as_str).collect();
            dialog = dialog.filter(&flt.name, &exts);
        }
        app.pending_plugin_dialog = Some(req_item);
        app.show_file_dialog(ui, DialogPurpose::PluginPick, dialog);
    }
}

fn show_right_pane(
    app: &mut FloatSuiteApp,
    chrome: TopBarChrome,
    right_card_left_x: f32,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let has_tabs = !app.tabs.is_empty();
    let (_, win_h) = ui.window_size();
    let min_term_h: f32 = 140.0;
    let max_term_h: f32 = (win_h - 210.0).max(min_term_h);

    // Handle active Winc-style vertical drag between the main card and bottom terminal card.
    if let Some(drag) = app.bottom_terminal_drag {
        let input = ui.input();
        if !input.down || input.released || input.cancel || !app.bottom_terminal_open {
            app.bottom_terminal_drag = None;
        } else {
            ui.set_cursor(CursorIcon::ResizeVertical);
            if let Some((_, py)) = ui.pointer() {
                let wanted = drag.start_height - (py - drag.start_y);
                app.bottom_terminal_height = wanted.clamp(min_term_h, max_term_h).round();
            }
        }
    }

    let mut dropped_to_open: Vec<PathBuf> = Vec::new();
    let clamped_term_h = app
        .bottom_terminal_height
        .clamp(min_term_h, max_term_h)
        .round();
    let term_target = if app.bottom_terminal_open { 1.0 } else { 0.0 };
    let term_progress = ui
        .animate_with(
            "bottom_terminal_slide",
            term_target,
            Motion::new(SIDEBAR_MOTION_SECS).ease_out(),
        )
        .clamp(0.0, 1.0);
    let term_full = app.bottom_terminal_open && term_progress >= 0.999;
    let term_anim = !term_full && term_progress > 0.001;

    let min_tab_screen_x = ISLAND_MARGIN + chrome.left_pad + 28.0 + 6.0;
    let tab_left_pad = (min_tab_screen_x - right_card_left_x).max(8.0);

    // Right column hosts either a single full-height floating card, a maximized floating terminal
    // card, or two stacked Winc floating cards separated by a clean 6px ISLAND_GAP drag bar.
    ui.column().fill().min_w(0).children(|ui| {
        if app.bottom_terminal_open && app.bottom_terminal_maximized {
            show_bottom_terminal_card(app, true, tab_left_pad, ui);
            return;
        }

        let (_, pane_resp) = ui
            .column()
            .fill()
            .min_w(0)
            .bg(t.background)
            .rounded(CARD_RADIUS)
            .shadow(3.0, 0.5, shadow)
            .when(is_dark, |c| c.border(1.0, border))
            .overflow_hidden()
            .children_with_response(|ui| {
                show_tab_bar(app, chrome, tab_left_pad, ui);
                if has_tabs {
                    ui.separator();
                }
                show_restricted_workspace_banner(app, ui);
                ui.column()
                    .fill()
                    .min_w(0)
                    .min_h(0)
                    .overflow_hidden()
                    .children(|ui| {
                        show_active_tab(app, ui);
                    });
            });

        let mut pane_drop = ui.drop_target::<sidebar::DraggedTreePaths>(&pane_resp);
        if let Some(sidebar::DraggedTreePaths(paths)) = pane_drop.drop() {
            for path in paths {
                if !sidebar::is_dir_in_cached_trees(app, &path) {
                    dropped_to_open.push(path);
                }
            }
        }

        if term_full || term_anim {
            if term_full {
                // Clean invisible 6px Winc island gap between main card and floating terminal card:
                // vertical resize cursor on hover/drag, double-click resets to default height.
                let splitter = ui
                    .canvas(Sizing::FILL, ISLAND_GAP)
                    .aria_role(Role::Splitter)
                    .aria_label("终端高度分隔条")
                    .aria_range(
                        f64::from(clamped_term_h),
                        f64::from(min_term_h),
                        f64::from(max_term_h),
                    )
                    .track_pointer()
                    .paint(|_| {});
                ui.grab(&splitter);
                if splitter.hovered() || app.bottom_terminal_drag.is_some() {
                    ui.set_cursor(CursorIcon::ResizeVertical);
                }
                if splitter.double_clicked() {
                    app.bottom_terminal_drag = None;
                    app.bottom_terminal_height = DEFAULT_BOTTOM_TERMINAL_HEIGHT
                        .clamp(min_term_h, max_term_h)
                        .round();
                } else if splitter.pressed()
                    && app.bottom_terminal_drag.is_none()
                    && let Some((_, py)) = ui.pointer()
                {
                    app.bottom_terminal_drag = Some(BottomTerminalDrag {
                        start_y: py,
                        start_height: clamped_term_h,
                    });
                }
            } else {
                let card_gap = (ISLAND_GAP * term_progress).round();
                ui.canvas(Sizing::FILL, card_gap)
                    .pointer_events_none()
                    .paint(|_| {});
            }

            // Winc-style vertical slide-up/slide-down: keep the terminal card at its full target
            // height inside a clipping slot so opening/closing glides smoothly without squishing
            // text or thrashing PTY resize dimensions, while preserving widget key/focus.
            let visible_h = if term_full {
                clamped_term_h
            } else {
                (clamped_term_h * term_progress).round().max(1.0)
            };
            let card_alpha = (term_progress * 1.15).clamp(0.0, 1.0);
            ui.key("bottom_terminal_slot", |ui| {
                ui.column()
                    .w_fill()
                    .h(visible_h)
                    .when(term_anim, |c| c.overflow_hidden().opacity(card_alpha))
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .h(clamped_term_h)
                            .children(|ui| {
                                show_bottom_terminal_card(app, false, 8.0, ui);
                            });
                    });
            });
        }
    });

    for path in dropped_to_open {
        app.open_path(path);
    }
}

fn show_close_running_tab_modal(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    if app.pending_tab_close.is_some() && !ui.is_dialog_open("confirm_close_running_tab") {
        ui.open_dialog("confirm_close_running_tab");
    }
    let Some(pending) = app.pending_tab_close.as_ref() else {
        return;
    };
    let description = match pending {
        crate::state::PendingTabCloseConfirm::MainTabs { reasons, .. } => {
            if reasons.len() == 1 {
                format!("{}，关闭后将立即终止该进程或任务。", reasons[0])
            } else {
                format!(
                    "以下 {} 个标签页仍在运行，关闭后将立即终止：\n{}",
                    reasons.len(),
                    reasons.join("\n")
                )
            }
        }
        crate::state::PendingTabCloseConfirm::BottomTerminal { reason, .. } => {
            format!("{reason}，关闭后将立即终止该终端进程。")
        }
    };
    let confirmed = ui
        .alert_dialog("confirm_close_running_tab", "关闭正在运行的标签页？")
        .description(description)
        .cancel("取消")
        .confirm("强制关闭")
        .danger()
        .confirmed();
    if confirmed {
        app.confirm_pending_tab_close();
    } else if !ui.is_dialog_open("confirm_close_running_tab") {
        app.pending_tab_close = None;
    }
}

fn show_workspace_trust_modal(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let Some(ws) = app.workspace.as_ref() else {
        app.trust_prompt_pending = false;
        return;
    };
    if app.trust_prompt_pending {
        app.trust_prompt_pending = false;
        ui.open_dialog("workspace_trust_modal");
    }

    let t = ui.theme();
    let modal_w = (ui.window_size().0 - 64.0).clamp(280.0, 440.0);
    let mut trust_now = false;
    let mut stay_restricted = false;

    ui.dialog("workspace_trust_modal")
        .title("是否信任此工作区中的插件？")
        .children(|ui| {
            ui.column().w(modal_w).gap(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .p(10)
                    .gap(8)
                    .rounded(7)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Shield)
                            .size(18)
                            .text_color(t.warning);
                        ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                            ui.text(ws.name.as_str()).text_sm();
                            ui.text(format_args!("{}", ws.root.display()))
                                .text_size(11.0)
                                .mono()
                                .muted()
                                .truncate();
                        });
                    });

                ui.text(
                    "FloatSuite 插件可读写本地文件、执行本机命令并发起网络请求。仅在确认此目录来源可信时启用插件；受限模式下仍可正常抓包、使用 Request 与查看源码。",
                )
                .text_size(12.5)
                .muted();

                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui
                        .button("以受限模式浏览")
                        .small()
                        .outline()
                        .aria_label("以受限模式浏览工作区")
                        .clicked()
                    {
                        stay_restricted = true;
                    }
                    if ui
                        .button("信任此工作区")
                        .icon(IconName::Shield)
                        .small()
                        .primary()
                        .aria_label("信任此工作区并启用插件")
                        .clicked()
                    {
                        trust_now = true;
                    }
                });
            });
        });

    if trust_now {
        ui.close_dialog("workspace_trust_modal");
        app.trust_current_workspace();
    } else if stay_restricted {
        ui.close_dialog("workspace_trust_modal");
    }
}

fn show_plugin_diff_modal(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    const MODAL_ID: &str = "plugin_diff_modal";
    if app.plugin_diff_modal.is_none() {
        app.plugin_diff_modal_open_pending = false;
        if ui.is_dialog_open(MODAL_ID) {
            ui.close_dialog(MODAL_ID);
        }
        return;
    }
    if app.plugin_diff_modal_open_pending {
        app.plugin_diff_modal_open_pending = false;
        ui.open_dialog(MODAL_ID);
    }
    let is_dark = ui.theme().is_dark();
    let (win_w, win_h) = ui.window_size();
    let modal_w = (win_w - 64.0).clamp(320.0, 760.0);
    let diff_max_h = (win_h - 180.0).clamp(180.0, 460.0);
    let seq = app.plugin_diff_modal_seq;
    let mut close_now = false;

    if let Some(spec) = app.plugin_diff_modal.as_ref() {
        let title = spec
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("差异对比");
        ui.dialog(MODAL_ID).title(title).children(|ui| {
            ui.column().w(modal_w).gap(10).children(|ui| {
                plugin_page::render_plugin_diff_node(
                    "__workbench_diff__",
                    seq,
                    seq,
                    Some(""),
                    spec.left_title.as_deref(),
                    spec.right_title.as_deref(),
                    &spec.left,
                    &spec.right,
                    Some(diff_max_h),
                    is_dark,
                    ui,
                );
                ui.row().w_fill().items_center().children(|ui| {
                    ui.spacer();
                    if ui
                        .button("关闭")
                        .small()
                        .primary()
                        .aria_label("关闭差异对比弹窗")
                        .clicked()
                    {
                        close_now = true;
                    }
                });
            });
        });
    }

    if close_now || !ui.is_dialog_open(MODAL_ID) {
        ui.close_dialog(MODAL_ID);
        app.plugin_diff_modal = None;
    }
}

fn show_ai_write_approval_modal(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    use crate::ai_tools::{AiApprovalKind, AiWriteApprovalDecision};

    if app.ai.pending_write_approval.is_none() {
        app.ai.write_approval_dialog_open_pending = false;
        if ui.is_dialog_open("ai_global_write_approval_modal") {
            ui.close_dialog("ai_global_write_approval_modal");
        }
        return;
    }

    if app.ai.write_approval_dialog_open_pending {
        app.ai.write_approval_dialog_open_pending = false;
        ui.open_dialog("ai_global_write_approval_modal");
    }

    let t = ui.theme();
    let modal_w = (ui.window_size().0 - 64.0).clamp(300.0, 480.0);
    let mut chosen: Option<AiWriteApprovalDecision> = None;

    if let Some(pending) = app.ai.pending_write_approval.as_ref() {
        let req = &pending.request;
        let (dialog_title, description, icon, deny_aria, once_aria, session_aria) = match req.kind {
            AiApprovalKind::ExternalRead => (
                "确认读取工作区外路径？",
                "默认仅当前工作区、全局插件与只读文档允许 AI 直接读取。授权后仅开放只读访问，不会修改工作区外文件。",
                IconName::FolderOpen,
                "拒绝读取工作区外路径",
                "仅允许本次读取工作区外路径",
                "本会话允许读取工作区外路径",
            ),
            AiApprovalKind::ShellCommand => (
                "确认执行本地 Shell 命令？",
                "AI 请求在本机终端环境中执行以下命令。请核对命令内容与工作目录；授权「本会话允许」后，当前会话后续命令将直接执行。",
                IconName::Terminal,
                "拒绝执行 Shell 命令",
                "仅允许本次执行 Shell 命令",
                "本会话允许执行 Shell 命令",
            ),
            AiApprovalKind::GlobalPluginWrite => (
                "确认修改全局插件？",
                "默认仅当前工作区允许 AI 直接读写，全局插件库默认只读。修改全局插件会影响所有启用它的工作区。",
                IconName::Shield,
                "拒绝写入全局插件",
                "仅允许本次写入全局插件",
                "本会话允许写入全局插件",
            ),
        };

        ui.dialog("ai_global_write_approval_modal")
            .title(dialog_title)
            .children(|ui| {
                ui.column().w(modal_w).gap(12).children(|ui| {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(8)
                        .rounded(7)
                        .bg(t.surface)
                        .border(1.0, t.border)
                        .items_center()
                        .children(|ui| {
                            ui.icon(icon)
                                .size(18)
                                .text_color(t.warning);
                            ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                                ui.text(format_args!(
                                    "AI 请求执行 {} · {}",
                                    req.tool_name, req.action_summary
                                ))
                                .text_sm();
                                ui.text(format_args!("{}", req.display_path))
                                    .text_size(11.0)
                                    .mono()
                                    .muted()
                                    .truncate();
                                if req.via_workspace_symlink {
                                    ui.text("该路径通过工作区软链接指向全局插件库 ~/.floatsuite/plugins/")
                                        .text_size(11.0)
                                        .text_color(t.warning);
                                }
                            });
                        });

                    ui.text(description).text_size(12.0).muted();

                    if !req.preview.trim().is_empty() {
                        ui.scroll()
                            .w_fill()
                            .max_h(140)
                            .p(8)
                            .rounded(7)
                            .bg(t.surface)
                            .border(1.0, t.border)
                            .children(|ui| {
                                ui.text(format_args!("{}", req.preview))
                                    .text_size(11.0)
                                    .mono()
                                    .muted();
                            });
                    }

                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui
                            .button("拒绝")
                            .small()
                            .outline()
                            .aria_label(deny_aria)
                            .clicked()
                        {
                            chosen = Some(AiWriteApprovalDecision::Deny);
                        }
                        if ui
                            .button("仅允许本次")
                            .small()
                            .outline()
                            .aria_label(once_aria)
                            .clicked()
                        {
                            chosen = Some(AiWriteApprovalDecision::AllowOnce);
                        }
                        if ui
                            .button("本会话允许")
                            .icon(IconName::Shield)
                            .small()
                            .primary()
                            .aria_label(session_aria)
                            .clicked()
                        {
                            chosen = Some(AiWriteApprovalDecision::AllowSession);
                        }
                    });
                });
            });
    }

    if let Some(decision) = chosen {
        ui.close_dialog("ai_global_write_approval_modal");
        app.resolve_ai_write_approval(decision);
    } else if !ui.is_dialog_open("ai_global_write_approval_modal") {
        // User dismissed the dialog via Esc or backdrop click -> treat as Deny so worker unblocks.
        app.resolve_ai_write_approval(AiWriteApprovalDecision::Deny);
    }
}

fn show_ai_btw_modal(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    use crate::views::markdown::{MarkdownAction, show_markdown_streaming};

    if !app.ai.btw.open {
        app.ai.btw.open_pending = false;
        if ui.is_dialog_open("ai_btw_modal") {
            ui.close_dialog("ai_btw_modal");
        }
        return;
    }

    if app.ai.btw.open_pending {
        app.ai.btw.open_pending = false;
        ui.open_dialog("ai_btw_modal");
    }

    let t = ui.theme();
    let modal_w = (ui.window_size().0 - 64.0).clamp(380.0, 660.0);
    let mut should_close = false;
    let mut should_stop = false;
    let mut copy_text: Option<String> = None;
    let mut submit_question: Option<String> = None;

    let btw_req_id = app.ai.btw.request_id;
    let btw_loading = app.ai.btw.loading;
    let btw_question = app.ai.btw.question.clone();
    let btw_answer = app.ai.btw.answer.clone();
    let btw_reasoning = app.ai.btw.reasoning.clone();
    let btw_error = app.ai.btw.error.clone();
    let btw_elapsed = app
        .ai
        .btw
        .elapsed_secs
        .or_else(|| app.ai.btw.started_at.map(|s| s.elapsed().as_secs_f32()));

    if btw_loading {
        ui.request_repaint_after(std::time::Duration::from_millis(80));
    }

    ui.dialog("ai_btw_modal")
        .title("临时提问 · /btw")
        .children(|ui| {
            ui.column().w(modal_w).gap(10).children(|ui| {
                ui.text("复用当前对话上下文 · 仅弹窗展示，不写入对话历史、不调用工具")
                    .text_size(11.5)
                    .muted();

                if !btw_question.is_empty() {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(7)
                        .gap(6)
                        .rounded(7)
                        .bg(t.background)
                        .border(1.0, t.border)
                        .items_center()
                        .children(|ui| {
                            ui.badge("/btw");
                            ui.text(format_args!("{btw_question}"))
                                .text_size(12.5)
                                .font_medium()
                                .w_fill();
                        });
                }

                if !btw_reasoning.is_empty() {
                    let chev = if app.ai.btw.reasoning_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    let mut muted_btn = t;
                    muted_btn.foreground = t.muted_foreground;
                    ui.with_theme(muted_btn, |ui| {
                        if ui
                            .button(if btw_loading && btw_answer.is_empty() {
                                "正在思考…"
                            } else {
                                "思考过程"
                            })
                            .icon(chev)
                            .small()
                            .ghost()
                            .aria_label("切换临时提问思考过程")
                            .clicked()
                        {
                            app.ai.btw.reasoning_expanded = !app.ai.btw.reasoning_expanded;
                        }
                    });
                    if app.ai.btw.reasoning_expanded {
                        ui.row()
                            .w_fill()
                            .max_h(120)
                            .pl(6)
                            .gap(8)
                            .children(|ui| {
                                ui.row().w(2).h_fill().bg(t.border_strong);
                                ui.scroll()
                                    .w_fill()
                                    .max_h(120)
                                    .children(|ui| {
                                        ui.text(format_args!("{btw_reasoning}"))
                                            .text_size(11.5)
                                            .muted();
                                    });
                            });
                    }
                }

                // Answer area
                if let Some(err) = btw_error.as_deref() {
                    ui.alert(format_args!("{err}")).danger();
                } else if btw_loading && btw_answer.is_empty() {
                    ui.row()
                        .w_fill()
                        .py(18)
                        .gap(8)
                        .items_center()
                        .children(|ui| {
                            ui.spinner();
                            ui.text("正在基于当前上下文生成临时回答…")
                                .text_size(12.0)
                                .muted();
                        });
                } else if !btw_answer.is_empty() {
                    ui.scroll()
                        .w_fill()
                        .min_h(80)
                        .max_h(340)
                        .px(2)
                        .children(|ui| {
                            let mut md_act: Option<MarkdownAction> = None;
                            show_markdown_streaming(
                                ui,
                                btw_req_id.saturating_add(900_000),
                                &btw_answer,
                                btw_loading,
                                &mut md_act,
                            );
                            if let Some(MarkdownAction::CopyCode(code)) = md_act {
                                copy_text = Some(code);
                            }
                        });
                } else {
                    ui.row().w_fill().py(8).children(|ui| {
                        ui.text("在下方输入问题，立即在弹窗中获得回答（不影响当前对话流）。")
                            .text_size(12.0)
                            .muted();
                    });
                }

                ui.separator();

                // Quick ask / follow-up input inside modal
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let submitted = ui
                        .text_input(&mut app.ai.btw.input)
                        .placeholder("输入临时问题（Enter 发送）…")
                        .w_fill()
                        .aria_label("临时提问输入框")
                        .submitted();
                    let can_send = !app.ai.btw.input.trim().is_empty();
                    if (submitted && can_send)
                        || ui
                            .button("提问")
                            .icon(IconName::Send)
                            .small()
                            .primary()
                            .disabled(!can_send)
                            .aria_label("发送临时提问")
                            .clicked()
                    {
                        submit_question = Some(app.ai.btw.input.trim().to_owned());
                    }
                });

                // Footer: status + Stop / Copy / Close
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            if btw_loading {
                                ui.spinner();
                                if let Some(s) = btw_elapsed {
                                    ui.text(format_args!("生成中… {s:.1}s"))
                                        .text_size(11.0)
                                        .tabular_nums(true)
                                        .muted();
                                } else {
                                    ui.text("生成中…").text_size(11.0).muted();
                                }
                            } else if let Some(s) = btw_elapsed
                                && !btw_answer.is_empty()
                            {
                                ui.text(format_args!("已完成 · {s:.1}s"))
                                    .text_size(11.0)
                                    .tabular_nums(true)
                                    .muted();
                            }
                        });
                        ui.row().gap(8).items_center().children(|ui| {
                            if btw_loading
                                && ui
                                    .button("停止")
                                    .small()
                                    .outline()
                                    .aria_label("停止临时提问生成")
                                    .clicked()
                            {
                                should_stop = true;
                            }
                            if !btw_answer.is_empty()
                                && ui
                                    .button("复制回答")
                                    .icon(IconName::Copy)
                                    .small()
                                    .outline()
                                    .aria_label("复制临时提问回答")
                                    .clicked()
                            {
                                copy_text = Some(btw_answer.clone());
                            }
                            if ui
                                .button("关闭")
                                .small()
                                .ghost()
                                .aria_label("关闭临时提问弹窗")
                                .clicked()
                            {
                                should_close = true;
                            }
                        });
                    });
            });
        });

    if let Some(text) = copy_text {
        app.clipboard.write_text(ui, &text);
        app.set_status_message("已复制临时回答");
    }
    if should_stop {
        app.backend.cancel_ai_btw();
        app.ai.btw.loading = false;
    }
    if let Some(q) = submit_question {
        app.submit_ai_btw(q);
    } else if should_close {
        ui.close_dialog("ai_btw_modal");
        app.close_ai_btw();
    } else if !ui.is_dialog_open("ai_btw_modal") {
        // User dismissed the dialog via Esc or backdrop click.
        app.close_ai_btw();
    }
}

fn show_restricted_workspace_banner(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    if app.workspace.is_none() || app.workspace_trusted {
        return;
    }
    let t = ui.theme();
    let is_dark = t.is_dark();
    let banner_bg = if is_dark {
        Color::hex(0x2a2315)
    } else {
        Color::hex(0xfffbeb)
    };
    let mut trust_clicked = false;
    ui.row()
        .w_fill()
        .min_w(0)
        .h(34)
        .px(12)
        .gap(8)
        .items_center()
        .overflow_hidden()
        .bg(banner_bg)
        .children(|ui| {
            ui.icon(IconName::Shield).size(14).text_color(t.warning);
            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                ui.text("受限模式 · 当前工作区尚未信任，插件已停用")
                    .text_size(12.0)
                    .truncate();
            });
            if ui
                .button("信任此工作区")
                .icon(IconName::Shield)
                .small()
                .primary()
                .aria_label("横幅信任当前工作区")
                .clicked()
            {
                trust_clicked = true;
            }
        });
    ui.separator();
    if trust_clicked {
        app.trust_current_workspace();
    }
}

#[derive(Clone, Copy)]
struct TabDragState {
    tab_id: u64,
    pinned: bool,
    start_x: f32,
    dragging: bool,
}

fn compute_tab_drop_slot(
    pointer_x: f32,
    drag_tab_id: u64,
    drag_pinned: bool,
    pinned_count: usize,
    tab_rects: &[(usize, u64, Rect)],
) -> Option<usize> {
    let total = tab_rects.len();
    let (group_start, group_end) = if drag_pinned {
        (0, pinned_count.min(total))
    } else {
        (pinned_count.min(total), total)
    };
    if group_end.saturating_sub(group_start) <= 1 {
        return None;
    }
    let src_idx = tab_rects.iter().find_map(|&(idx, id, _)| (id == drag_tab_id).then_some(idx))?;
    if src_idx < group_start || src_idx >= group_end {
        return None;
    }
    let mut slot = group_end;
    for &(idx, _, rect) in &tab_rects[group_start..group_end] {
        let mid_x = rect.x + rect.w * 0.5;
        if pointer_x < mid_x {
            slot = idx;
            break;
        }
    }
    if slot == src_idx || slot == src_idx + 1 {
        None
    } else {
        Some(slot)
    }
}

fn compute_tab_drop_indicator_x(
    slot: usize,
    drag_pinned: bool,
    pinned_count: usize,
    tab_rects: &[(usize, u64, Rect)],
    strip_rect: Rect,
) -> Option<f32> {
    let total = tab_rects.len();
    let (group_start, group_end) = if drag_pinned {
        (0, pinned_count.min(total))
    } else {
        (pinned_count.min(total), total)
    };
    if group_start >= group_end || slot < group_start || slot > group_end {
        return None;
    }
    let raw_x = if slot == group_start {
        tab_rects[group_start].2.x - 2.0
    } else if slot == group_end {
        let last = tab_rects[group_end - 1].2;
        last.x + last.w + 1.0
    } else {
        let prev = tab_rects[slot - 1].2;
        let next = tab_rects[slot].2;
        (prev.x + prev.w + next.x) * 0.5 - 1.0
    };
    let min_x = strip_rect.x;
    let max_x = (strip_rect.x + strip_rect.w - 2.0).max(min_x);
    Some(raw_x.round().clamp(min_x, max_x))
}

fn reorder_tab_to_slot(tabs: &mut Vec<crate::state::TabEntry>, tab_id: u64, target_slot: usize) {
    let Some(src_idx) = tabs.iter().position(|t| t.id == tab_id) else {
        return;
    };
    let pinned_count = tabs.iter().take_while(|t| t.pinned).count();
    let (group_start, group_end) = if tabs[src_idx].pinned {
        (0, pinned_count)
    } else {
        (pinned_count, tabs.len())
    };
    let clamped_slot = target_slot.clamp(group_start, group_end);
    if clamped_slot == src_idx || clamped_slot == src_idx + 1 {
        return;
    }
    let tab = tabs.remove(src_idx);
    let insert_idx = if src_idx < clamped_slot {
        clamped_slot - 1
    } else {
        clamped_slot
    };
    tabs.insert(insert_idx, tab);
}

fn show_tab_bar(
    app: &mut FloatSuiteApp,
    chrome: TopBarChrome,
    tab_left_pad: f32,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let tab_active_fill = active_tab_bg(is_dark);
    let active_id = app.active_tab_id;
    let queue_len = app.proxy.queue.len();
    let ws_history_db = app.cached_ws_history_db.as_deref();
    let mut action: Option<TabBarAction> = None;
    let mut menu_open = false;

    let input_down = ui.input().down;
    let input_pressed = ui.input().pressed;
    let input_released = ui.input().released;
    let input_cancel = ui.input().cancel;
    let ptr_now = ui.pointer();

    let mut drag_state = ui.local("tab_bar_drag", || None::<TabDragState>);
    let mut drag_was_active_on_release = false;
    let mut pending_drop: Option<(u64, bool, f32)> = None;
    if let Some(mut st) = drag_state {
        let tab_still_exists = app.tabs.iter().any(|tab| tab.id == st.tab_id);
        if !tab_still_exists || input_cancel || (st.dragging && ui.take_key(Key::Escape)) {
            drag_state = None;
        } else if !input_down || input_released {
            let end_x = ptr_now.map(|(x, _)| x).unwrap_or(st.start_x);
            if st.dragging || (end_x - st.start_x).abs() >= TAB_DRAG_THRESHOLD_PX {
                drag_was_active_on_release = true;
                pending_drop = Some((st.tab_id, st.pinned, end_x));
            }
            drag_state = None;
        } else if let Some((px, _)) = ptr_now {
            if !st.dragging && (px - st.start_x).abs() >= TAB_DRAG_THRESHOLD_PX {
                st.dragging = true;
            }
            drag_state = Some(st);
        }
    }
    let active_dragging_tab = drag_state.filter(|st| st.dragging).map(|st| st.tab_id);
    let suppress_tab_click = active_dragging_tab.is_some() || drag_was_active_on_release;
    let pinned_count = app.tabs.iter().take_while(|t| t.pinned).count();
    let collect_tab_rects = active_dragging_tab.is_some() || pending_drop.is_some();
    let mut tab_rects: Vec<(usize, u64, Rect)> = if collect_tab_rects {
        Vec::with_capacity(app.tabs.len())
    } else {
        Vec::new()
    };
    let mut strip_rect = Rect::new(0.0, 0.0, 0.0, 0.0);

    ui.row()
        .w_fill()
        .min_w(0)
        .h(chrome.height)
        .pl(tab_left_pad)
        .pr(8)
        .gap(4)
        .items_center()
        .bg(t.background)
        .drag_window()
        .children(|ui| {
            // Winc-style flat tab strip: active tab is a solid rounded pill, inactive tabs are
            // transparent with a thin hairline divider between adjacent plain tabs. Overflow
            // scrolls horizontally with NO visible scrollbar; a ``⌄`` menu lists every tab.
            let unpinned_count = app.tabs.iter().filter(|t| !t.pinned).count();
            let any_unpinned = unpinned_count > 0;
            let mut tab_overflow = ui.local("tab_bar_overflow", || false);
            let (_, strip_resp) = ui
                .scroll()
                .w_fill()
                .min_w(0)
                .h(32)
                .flex_row()
                .scrollbar(Scrollbar::Never)
                .children_with_response(|ui| {
                    ui.row().h_fill().gap(3).items_center().children(|ui| {
                        for (index, tab) in app.tabs.iter().enumerate() {
                            let tab_id = tab.id;
                            let is_active = active_id == Some(tab_id);
                            let is_dirty = tab.dirty;
                            let is_pinned = tab.pinned;
                            let kind = tab.kind;
                            let title = &tab.title;
                            let has_other_unpinned = if is_pinned {
                                unpinned_count > 0
                            } else {
                                unpinned_count > 1
                            };
                            let prev_plain = index
                                .checked_sub(1)
                                .and_then(|i| app.tabs.get(i))
                                .is_some_and(|prev| active_id != Some(prev.id));
                            if !is_active && prev_plain {
                                let divider = if is_dark {
                                    Color::hex(0x3a4354)
                                } else {
                                    Color::hex(0xd7dde8)
                                };
                                ui.canvas(1, 14).pointer_events_none().paint(|p| {
                                    p.rounded(
                                        Rect::new(0.0, 0.0, 1.0, 14.0),
                                        0.5,
                                        divider,
                                    );
                                });
                            }
                            let tab_icon = match kind {
                                TabKind::History => IconName::History,
                                TabKind::Proxy => IconName::Zap,
                                TabKind::BrowserConsole => IconName::FileCode,
                                TabKind::Plugins => IconName::Plug,
                                TabKind::Settings => IconName::Settings,
                                TabKind::ReleaseNotes => IconName::FileText,
                                TabKind::Repeater(id) => app
                                    .repeaters
                                    .get(&id)
                                    .and_then(|r| r.path.as_deref())
                                    .map(|p| {
                                        crate::views::sidebar::icon_for_file(p, ws_history_db)
                                    })
                                    .unwrap_or(IconName::Send),
                                TabKind::WsRepeater(_) => IconName::Globe,
                                TabKind::File(id) => app
                                    .files
                                    .get(&id)
                                    .map(|f| {
                                        crate::views::sidebar::icon_for_file(
                                            &f.path,
                                            ws_history_db,
                                        )
                                    })
                                    .unwrap_or(IconName::FileText),
                                TabKind::Plugin(_) => IconName::Plug,
                                TabKind::Terminal(_) => IconName::Terminal,
                                TabKind::Database(_) => IconName::Database,
                                TabKind::SiteNode(_) => IconName::Globe,
                                TabKind::AiChat(_) => IconName::MessageSquare,
                            };
                            let ws_connected = matches!(kind, TabKind::WsRepeater(wid) if app.ws_repeaters.get(&wid).is_some_and(|w| w.connected));
                            let label_text: Cow<'_, str> =
                                if matches!(kind, TabKind::Proxy) && queue_len > 0 {
                                    Cow::Owned(format!("{title} •{queue_len}"))
                                } else if matches!(kind, TabKind::BrowserConsole)
                                    && app.browser_console.connected
                                {
                                    Cow::Owned(format!("{title} ●"))
                                } else if let TabKind::AiChat(cid) = kind
                                    && app.is_ai_chat_tab_busy(cid)
                                {
                                    Cow::Owned(format!("{title} ●"))
                                } else {
                                    Cow::Borrowed(title.as_str())
                                };
                            ui.key(tab_id, |ui| {
                                // Hover state comes from the previous frame's pill hit area, so
                                // hovering anywhere in `[icon title ×]` reveals the close button.
                                let tab_hovered = ui.local(("tab_pill_hover", tab_id), || false);
                                let is_dragged = active_dragging_tab == Some(tab_id);
                                let tab_bg = if is_active {
                                    tab_active_fill
                                } else if tab_hovered {
                                    t.muted
                                } else {
                                    t.background.alpha(0.0)
                                };
                                let mut label_hovered = false;
                                let mut trail_hovered = false;
                                let (_, pill_resp) = ui
                                    .row()
                                    .h(28)
                                    .pl(3)
                                    .pr(3)
                                    .gap(2)
                                    .items_center()
                                    .rounded(8)
                                    .bg(tab_bg)
                                    .when(is_dragged, |r| r.opacity(0.65))
                                    .children_with_response(|ui| {
                                        let mut label_theme = ui.theme();
                                        label_theme.foreground = if is_active {
                                            t.foreground
                                        } else {
                                            chrome_icon(is_dark)
                                        };
                                        label_theme.muted = t.background.alpha(0.0);
                                        let display_label = truncate_tab_label(&label_text, 146.0);
                                        let tab_resp = ui
                                            .row()
                                            .max_w(180)
                                            .min_w(0)
                                            .overflow_hidden()
                                            .items_center()
                                            .gap(4)
                                            .children(|ui| {
                                                let btn_resp = ui.with_theme(label_theme, |ui| {
                                                    let mut btn = ui
                                                        .button(display_label.as_ref())
                                                        .icon(tab_icon)
                                                        .ghost()
                                                        .aria_label(label_text.as_ref());
                                                    if display_label.as_ref() != label_text.as_ref() {
                                                        btn = btn.tooltip(label_text.as_ref());
                                                    }
                                                    btn.response()
                                                });
                                                if ws_connected {
                                                    ui.canvas(6, 6)
                                                        .pointer_events_none()
                                                        .paint(|p| {
                                                            p.rounded(
                                                                Rect::new(0.0, 0.0, 6.0, 6.0),
                                                                3.0,
                                                                t.success,
                                                            );
                                                        });
                                                }
                                                btn_resp
                                            });
                                        label_hovered = tab_resp.hovered();
                                        if tab_resp.pressed()
                                            && input_pressed
                                            && drag_state.is_none()
                                            && let Some((px, _)) = ptr_now
                                        {
                                            drag_state = Some(TabDragState {
                                                tab_id,
                                                pinned: is_pinned,
                                                start_x: px,
                                                dragging: false,
                                            });
                                        }
                                        if tab_resp.middle_clicked() && !is_pinned {
                                            action = Some(TabBarAction::Close(tab_id));
                                        } else if !suppress_tab_click && tab_resp.double_clicked() {
                                            action = Some(TabBarAction::PromptRename(tab_id));
                                        } else if !suppress_tab_click && tab_resp.clicked() {
                                            action = Some(TabBarAction::Activate(tab_id));
                                        }
                                        ui.context_menu(&tab_resp).children(|ui| {
                                            menu_open = true;
                                            if ui
                                                .menu_item("重命名标签页")
                                                .icon(IconName::Edit)
                                                .clicked()
                                            {
                                                action = Some(TabBarAction::PromptRename(tab_id));
                                            }
                                            if is_pinned {
                                                if ui
                                                    .menu_item("取消固定")
                                                    .icon(IconName::PinOff)
                                                    .clicked()
                                                {
                                                    action =
                                                        Some(TabBarAction::TogglePin(tab_id));
                                                }
                                            } else if ui
                                                .menu_item("固定标签页")
                                                .icon(IconName::Pin)
                                                .clicked()
                                            {
                                                action = Some(TabBarAction::TogglePin(tab_id));
                                            }
                                            if matches!(kind, TabKind::Terminal(_))
                                                && ui
                                                    .menu_item("移至底部面板")
                                                    .icon(IconName::PanelBottom)
                                                    .clicked()
                                            {
                                                action = Some(
                                                    TabBarAction::DemoteTerminalToPanel(tab_id),
                                                );
                                            }
                                            ui.menu_separator();
                                            if ui
                                                .menu_item("关闭")
                                                .icon(IconName::Close)
                                                .disabled(is_pinned)
                                                .clicked()
                                            {
                                                action = Some(TabBarAction::Close(tab_id));
                                            }
                                            if ui
                                                .menu_item("关闭其他标签页")
                                                .disabled(!has_other_unpinned)
                                                .clicked()
                                            {
                                                action = Some(TabBarAction::CloseOthers(tab_id));
                                            }
                                            if ui
                                                .menu_item("关闭全部未固定标签页")
                                                .disabled(!any_unpinned)
                                                .clicked()
                                            {
                                                action = Some(TabBarAction::CloseUnpinned);
                                            }
                                        });

                                        // Fixed 18×18 trail slot keeps every tab the same width:
                                        // pinned tab -> pin button, active/hovered clean tab ->
                                        // circular close button, dirty inactive tab -> 6px dot,
                                        // otherwise an empty spacer.
                                        let mut trail_theme = ui.theme();
                                        trail_theme.foreground = chrome_icon(is_dark);
                                        trail_theme.control_height_sm = 18.0;
                                        trail_theme.font_size_sm = 10.0;
                                        trail_theme.radius = 9.0;
                                        trail_theme.muted = if is_dark {
                                            Color::hex(0x3a4354)
                                        } else {
                                            Color::hex(0xdce2ec)
                                        };
                                        if is_pinned {
                                            ui.with_theme(trail_theme, |ui| {
                                                let unpin_resp = ui
                                                    .button(format_args!("取消固定 {title}"))
                                                    .icon(IconName::Pin)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!(
                                                        "取消固定标签页 {title}"
                                                    ))
                                                    .tooltip(format_args!("取消固定 {title}"))
                                                    .response();
                                                trail_hovered = unpin_resp.hovered();
                                                if unpin_resp.clicked() {
                                                    action =
                                                        Some(TabBarAction::TogglePin(tab_id));
                                                }
                                            });
                                        } else if is_active || tab_hovered {
                                            ui.with_theme(trail_theme, |ui| {
                                                let close_resp = ui
                                                    .button(format_args!("关闭 {title}"))
                                                    .icon(IconName::Close)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!(
                                                        "关闭标签页 {title}"
                                                    ))
                                                    .tooltip(format_args!("关闭 {title}"))
                                                    .response();
                                                trail_hovered = close_resp.hovered();
                                                if close_resp.clicked() {
                                                    action = Some(TabBarAction::Close(tab_id));
                                                }
                                            });
                                        } else if is_dirty {
                                            ui.row()
                                                .w(18)
                                                .h(18)
                                                .justify_center()
                                                .items_center()
                                                .children(|ui| {
                                                    ui.canvas(6, 6)
                                                        .pointer_events_none()
                                                        .paint(|p| {
                                                            p.rounded(
                                                                Rect::new(0.0, 0.0, 6.0, 6.0),
                                                                3.0,
                                                                t.warning,
                                                            );
                                                        });
                                                });
                                        } else {
                                            ui.row().w(18).h(18).children(|_| {});
                                        }
                                    });
                                ui.local_mut(("tab_pill_hover", tab_id), || false, |h| {
                                    *h = pill_resp.hovered() || label_hovered || trail_hovered;
                                });
                                if collect_tab_rects {
                                    tab_rects.push((index, tab_id, pill_resp.rect()));
                                }
                                if pill_resp.middle_clicked() && !is_pinned && action.is_none() {
                                    action = Some(TabBarAction::Close(tab_id));
                                }
                                // Reveal the active tab whenever the active tab changes.
                                if is_active {
                                    let revealed =
                                        ui.local("tab_bar_revealed", || None::<u64>);
                                    if revealed != Some(tab_id) {
                                        ui.scroll_into_view(&pill_resp);
                                        ui.local_mut("tab_bar_revealed", || None::<u64>, |v| {
                                            *v = Some(tab_id);
                                        });
                                    }
                                }
                            });
                        }
                    });
                });
            strip_rect = strip_resp.rect();
            // Overflow detection has one frame of latency (layout metrics arrive after the
            // strip lays out), with hysteresis so the ``⌄`` button does not flicker.
            if let Some(metrics) = ui.scroll_metrics(&strip_resp) {
                tab_overflow = if tab_overflow {
                    metrics.extent > metrics.viewport + 26.0
                } else {
                    metrics.max_offset() > 0.5
                };
            }
            ui.local_mut("tab_bar_overflow", || false, |v| *v = tab_overflow);

            with_top_chrome_icons(ui, |ui| {
                let add_btn = ui
                    .button("新建标签页")
                    .icon(IconName::Plus)
                    .icon_only()
                    .ghost()
                    .aria_label("新建标签页")
                    .tooltip("新建标签页")
                    .response();
                ui.dropdown_menu(&add_btn).children(|ui| {
                    menu_open = true;
                    if ui
                        .menu_item("打开目录...")
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        action = Some(TabBarAction::OpenFolder);
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item("新建 Request")
                        .icon(IconName::Send)
                        .clicked()
                    {
                        action = Some(TabBarAction::NewRepeater);
                    }
                    if ui
                        .menu_item("新建 WebSocket (.ws)")
                        .icon(IconName::Globe)
                        .clicked()
                    {
                        action = Some(TabBarAction::NewWsRepeater);
                    }
                    if ui
                        .menu_item("新建终端")
                        .icon(IconName::Terminal)
                        .clicked()
                    {
                        action = Some(TabBarAction::NewTerminal);
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item("打开 history.flow")
                        .icon(IconName::History)
                        .clicked()
                    {
                        action = Some(TabBarAction::OpenHistory);
                    }
                    if ui.menu_item("打开 Proxy").icon(IconName::Zap).clicked() {
                        action = Some(TabBarAction::OpenProxy);
                    }
                    if ui.menu_item("打开 Plugins").icon(IconName::Plug).clicked() {
                        action = Some(TabBarAction::OpenPlugins);
                    }
                });

                if tab_overflow {
                    let list_btn = ui
                        .button("全部标签页")
                        .icon(IconName::ChevronDown)
                        .icon_only()
                        .ghost()
                        .aria_label("全部标签页")
                        .tooltip("全部标签页")
                        .response();
                    ui.dropdown_menu(&list_btn).children(|ui| {
                        menu_open = true;
                        for tab in &app.tabs {
                            let tab_id = tab.id;
                            let marker = if active_id == Some(tab_id) {
                                "● "
                            } else {
                                ""
                            };
                            if ui
                                .menu_item(format_args!("{marker}{}", tab.title))
                                .clicked()
                            {
                                action = Some(TabBarAction::Activate(tab_id));
                            }
                        }
                    });
                }
            });

            let active_markdown_tab = active_id
                .and_then(|id| app.tabs.iter().find(|t| t.id == id))
                .and_then(|tab| match tab.kind {
                    TabKind::File(fid) => app
                        .files
                        .get(&fid)
                        .filter(|f| f.is_markdown())
                        .map(|f| (fid, f.md_mode)),
                    _ => None,
                });
            if let Some((md_file_id, current_mode)) = active_markdown_tab {
                ui.row().gap(2).items_center().children(|ui| {
                    let modes = [
                        (
                            MarkdownViewMode::Source,
                            IconName::Code,
                            "Markdown 源码视图",
                            "源码",
                        ),
                        (
                            MarkdownViewMode::Split,
                            IconName::Compare,
                            "Markdown 分栏预览",
                            "分栏预览",
                        ),
                        (
                            MarkdownViewMode::Preview,
                            IconName::Eye,
                            "Markdown 实时预览",
                            "实时预览",
                        ),
                    ];
                    for (mode, icon, aria, tip) in modes {
                        let on = current_mode == mode;
                        let mut mt = ui.theme();
                        mt.control_height = 28.0;
                        mt.font_size = 15.0;
                        mt.radius = 7.0;
                        mt.foreground = if on { t.foreground } else { chrome_icon(is_dark) };
                        let fill = if on {
                            tab_active_fill
                        } else {
                            t.background.alpha(0.0)
                        };
                        ui.row().rounded(7).bg(fill).children(|ui| {
                            let clicked = ui.with_theme(mt, |ui| {
                                ui.button(aria)
                                    .icon(icon)
                                    .icon_only()
                                    .ghost()
                                    .aria_label(aria)
                                    .tooltip(tip)
                                    .clicked()
                            });
                            if clicked {
                                action = Some(TabBarAction::SetMarkdownMode(md_file_id, mode));
                            }
                        });
                    }
                });
            }

            let active_csv_tab = active_id
                .and_then(|id| app.tabs.iter().find(|t| t.id == id))
                .and_then(|tab| match tab.kind {
                    TabKind::File(fid) => app
                        .files
                        .get(&fid)
                        .filter(|f| f.is_csv_or_tsv())
                        .map(|f| (fid, f.csv_mode)),
                    _ => None,
                });
            if let Some((csv_file_id, current_mode)) = active_csv_tab {
                ui.row().gap(2).items_center().children(|ui| {
                    let modes = [
                        (CsvViewMode::Table, IconName::Eye, "CSV 表格视图", "表格预览"),
                        (CsvViewMode::Source, IconName::Code, "CSV 源码视图", "源码编辑"),
                    ];
                    for (mode, icon, aria, tip) in modes {
                        let on = current_mode == mode;
                        let mut mt = ui.theme();
                        mt.control_height = 28.0;
                        mt.font_size = 15.0;
                        mt.radius = 7.0;
                        mt.foreground = if on { t.foreground } else { chrome_icon(is_dark) };
                        let fill = if on {
                            tab_active_fill
                        } else {
                            t.background.alpha(0.0)
                        };
                        ui.row().rounded(7).bg(fill).children(|ui| {
                            let clicked = ui.with_theme(mt, |ui| {
                                ui.button(aria)
                                    .icon(icon)
                                    .icon_only()
                                    .ghost()
                                    .aria_label(aria)
                                    .tooltip(tip)
                                    .clicked()
                            });
                            if clicked {
                                action = Some(TabBarAction::SetCsvMode(csv_file_id, mode));
                            }
                        });
                    }
                });
            }

            show_window_controls(ui);
        });

    ui.local_mut("tab_bar_drag", || None::<TabDragState>, |slot| {
        *slot = drag_state;
    });

    if let Some((drag_tab_id, drag_pinned, end_x)) = pending_drop {
        if let Some(target_slot) =
            compute_tab_drop_slot(end_x, drag_tab_id, drag_pinned, pinned_count, &tab_rects)
        {
            action = Some(TabBarAction::Reorder {
                tab_id: drag_tab_id,
                target_slot,
            });
        }
    } else if let Some(st) = drag_state
        && st.dragging
    {
        ui.set_cursor(CursorIcon::Grabbing);
        if let Some((px, _)) = ptr_now
            && let Some(slot) =
                compute_tab_drop_slot(px, st.tab_id, st.pinned, pinned_count, &tab_rects)
            && let Some(line_x) =
                compute_tab_drop_indicator_x(slot, st.pinned, pinned_count, &tab_rects, strip_rect)
        {
            let line_y = strip_rect.y + 5.0;
            let line_h = (strip_rect.h - 10.0).max(16.0);
            ui.overlay(Place::At(line_x, line_y))
                .w(2)
                .h(line_h)
                .rounded(1)
                .bg(t.accent)
                .children(|_| {});
        }
    }

    if menu_open {
        app.preview_webview_obscured = true;
    }

    if let Some(act) = action {
        match act {
            TabBarAction::Activate(id) => app.activate_tab(id),
            TabBarAction::Reorder {
                tab_id,
                target_slot,
            } => reorder_tab_to_slot(&mut app.tabs, tab_id, target_slot),
            TabBarAction::Close(id) => app.request_close_tab(id),
            TabBarAction::CloseOthers(id) => app.request_close_other_tabs(id),
            TabBarAction::CloseUnpinned => app.request_close_unpinned_tabs(),
            TabBarAction::TogglePin(id) => app.toggle_pin_tab(id),
            TabBarAction::DemoteTerminalToPanel(id) => app.demote_terminal_tab_to_panel(id),
            TabBarAction::PromptRename(id) => {
                if let Some(tab) = app.tabs.iter().find(|t| t.id == id) {
                    app.rename_tab_id = Some(id);
                    app.rename_tab_input = tab.title.clone();
                    ui.open_dialog("rename_tab_modal");
                }
            }
            TabBarAction::OpenFolder => app.show_file_dialog(
                ui,
                DialogPurpose::OpenFolder,
                FileDialog::open_folder().title("打开目录"),
            ),
            TabBarAction::OpenWorkspace(path) => {
                if let Err(err) = app.open_workspace(path) {
                    app.status_message = Some(err);
                }
            }
            TabBarAction::NewRepeater => app.new_repeater_tab(),
            TabBarAction::NewWsRepeater => app.new_ws_repeater_tab(),
            TabBarAction::NewTerminal => app.open_terminal_tab(),
            TabBarAction::OpenHistory => app.open_history_tab(),
            TabBarAction::OpenProxy => app.open_proxy_tab(),
            TabBarAction::OpenPlugins => app.open_plugins_tab(),
            TabBarAction::OpenReleaseNotes => app.open_release_notes_tab(),
            TabBarAction::ToggleIntercept => app.toggle_intercept(),
            TabBarAction::ToggleSidebar => app.sidebar_visible = !app.sidebar_visible,
            TabBarAction::ToggleBottomTerminal => app.toggle_bottom_terminal(),
            TabBarAction::SetMarkdownMode(file_id, mode) => {
                if let Some(file) = app.files.get_mut(&file_id) {
                    file.md_mode = mode;
                    file.md_editing_block = None;
                    file.md_editing_draft.clear();
                }
            }
            TabBarAction::SetCsvMode(file_id, mode) => {
                if let Some(file) = app.files.get_mut(&file_id) {
                    file.csv_mode = mode;
                }
            }
        }
    }

    if let Some(rename_id) = app.rename_tab_id {
        let mut submit = false;
        let mut cancel = false;
        ui.dialog("rename_tab_modal")
            .title("重命名标签页")
            .children(|ui| {
                ui.column().w(300).gap(10).children(|ui| {
                    let input = ui
                        .text_input(&mut app.rename_tab_input)
                        .placeholder("输入标签页名称")
                        .w_fill()
                        .autofocus()
                        .aria_label("标签页名称输入")
                        .response();
                    if input.submitted() {
                        submit = true;
                    }
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("取消").small().ghost().clicked() {
                            cancel = true;
                        }
                        if ui.button("确认").small().primary().clicked() {
                            submit = true;
                        }
                    });
                });
            });

        if cancel {
            app.rename_tab_id = None;
            app.rename_tab_input.clear();
            ui.close_dialog("rename_tab_modal");
        } else if submit {
            let input_title = app.rename_tab_input.clone();
            if app.rename_tab(rename_id, &input_title) {
                app.rename_tab_id = None;
                app.rename_tab_input.clear();
                ui.close_dialog("rename_tab_modal");
            }
        } else if !ui.is_dialog_open("rename_tab_modal") {
            app.rename_tab_id = None;
            app.rename_tab_input.clear();
        }
    }
}

fn truncate_tab_label(label: &str, max_px: f32) -> std::borrow::Cow<'_, str> {
    let mut width = 0.0_f32;
    let mut cut_byte: Option<usize> = None;
    for (byte_idx, ch) in label.char_indices() {
        let cw = if ch.is_ascii() { 7.0 } else { 12.5 };
        if width + cw > max_px {
            cut_byte = Some(byte_idx);
            break;
        }
        width += cw;
    }
    match cut_byte {
        None => std::borrow::Cow::Borrowed(label),
        Some(idx) => {
            let mut prefix = &label[..idx];
            if let Some((last_idx, _)) = prefix.char_indices().next_back()
                && width > max_px - 8.0
            {
                prefix = &prefix[..last_idx];
            }
            let mut out = String::with_capacity(prefix.len() + 3);
            out.push_str(prefix.trim_end());
            out.push('…');
            std::borrow::Cow::Owned(out)
        }
    }
}

/// Renders Winc-style frameless window controls (`—`, `□`/`❐`, `×`) at the top-right of the
/// main card on Windows and Linux. On macOS, native traffic lights sit on the left instead.
#[cfg(target_os = "macos")]
fn show_window_controls(_ui: &mut Ui<'_>) {}

#[cfg(not(target_os = "macos"))]
fn show_window_controls(ui: &mut Ui<'_>) {
    let base = ui.theme();
    let focused = ui.window_focused();
    let base_ink = chrome_icon(base.is_dark());
    let icon_ink = if focused {
        base_ink
    } else {
        base_ink.mix(base.background, 0.35)
    };
    let maximized = ui.window_maximized();

    let mut control_theme = base;
    control_theme.foreground = icon_ink;

    ui.row().pl(4).gap(2).items_center().children(|ui| {
        ui.with_theme(control_theme, |ui| {
            let min_btn = ui
                .button("最小化")
                .icon(IconName::Minus)
                .icon_only()
                .small()
                .ghost()
                .tab_stop(false)
                .aria_label("最小化窗口")
                .tooltip("最小化");
            if min_btn.clicked() {
                ui.minimize_window();
            }

            let (max_icon, max_label, max_aria) = if maximized {
                (IconName::WindowRestore, "还原", "还原窗口")
            } else {
                (IconName::WindowMaximize, "最大化", "最大化窗口")
            };
            let max_btn = ui
                .button(max_label)
                .icon(max_icon)
                .icon_only()
                .small()
                .ghost()
                .tab_stop(false)
                .maximize_button()
                .aria_label(max_aria)
                .tooltip(max_label);
            if max_btn.clicked() {
                ui.set_window_maximized(!maximized);
            }
        });

        let close_hovered = ui.local("window_close_hovered", || false);
        let mut close_theme = base;
        close_theme.muted = base.danger;
        close_theme.foreground = if close_hovered {
            base.danger_foreground
        } else {
            icon_ink
        };
        let close_resp = ui.with_theme(close_theme, |ui| {
            ui.button("关闭")
                .icon(IconName::Close)
                .icon_only()
                .small()
                .ghost()
                .tab_stop(false)
                .aria_label("关闭窗口")
                .tooltip("关闭")
                .response()
        });
        ui.local_mut("window_close_hovered", || false, |h| {
            *h = close_resp.hovered();
        });
        if close_resp.clicked() {
            ui.request_close();
        }
    });
}

fn show_active_tab(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    app.sync_active_plugin_page_lifecycle(ui);
    let active = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .map(|t| (t.id, t.kind, t.title.clone()));

    let Some((tab_id, kind, title)) = active else {
        // Winc-aligned Welcome / Empty main pane: brand title + version, clickable "开始"
        // actions with dynamic keycaps, and clickable "最近" workspaces list.
        let mut launch: Option<TabBarAction> = None;
        let open_folder_key = cmd_shortcut_label(ui, Cmd::OpenFolder);
        let new_rep_key = cmd_shortcut_label(ui, Cmd::NewRepeater);
        let intercept_key = cmd_shortcut_label(ui, Cmd::ToggleIntercept);
        let new_term_key = cmd_shortcut_label(ui, Cmd::NewTerminal);
        let toggle_sb_key = cmd_shortcut_label(ui, Cmd::ToggleSidebar);
        let bottom_term_key = cmd_shortcut_label(ui, Cmd::ToggleBottomTerminal);

        ui.column().fill().center().p(24).children(|ui| {
            ui.column().w(360).gap(6).children(|ui| {
                ui.column().w_fill().pb(10).gap(2).children(|ui| {
                    ui.title("FloatSuite");
                    ui.row().items_center().gap(6).children(|ui| {
                        ui.text(format_args!("版本 {}", env!("CARGO_PKG_VERSION")))
                            .text_sm()
                            .muted();
                        if ui
                            .button("更新日志")
                            .ghost()
                            .small()
                            .aria_label("查看更新日志")
                            .tooltip("查看当前版本更新日志")
                            .clicked()
                        {
                            launch = Some(TabBarAction::OpenReleaseNotes);
                        }
                    });
                });

                ui.row().w_fill().pt(4).pb(2).children(|ui| {
                    ui.text("开始").text_sm().muted();
                });

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("打开文件夹")
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::OpenFolder);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{open_folder_key}"));
                });

                if app.workspace.is_some() {
                    ui.row().w_fill().items_center().children(|ui| {
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("打开 history.flow")
                                .ghost()
                                .icon(IconName::History)
                                .small()
                                .clicked()
                            {
                                launch = Some(TabBarAction::OpenHistory);
                            }
                        });
                        ui.spacer();
                        ui.text("单击侧栏文件").text_size(11.5).muted();
                    });
                }

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("新建 Request")
                            .ghost()
                            .icon(IconName::Send)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::NewRepeater);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{new_rep_key}"));
                });

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("切换 Proxy 拦截")
                            .ghost()
                            .icon(IconName::Zap)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::ToggleIntercept);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{intercept_key}"));
                });

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("新建终端")
                            .ghost()
                            .icon(IconName::Terminal)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::NewTerminal);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{new_term_key}"));
                });

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("显示或隐藏侧栏")
                            .ghost()
                            .icon(IconName::Sidebar)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::ToggleSidebar);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{toggle_sb_key}"));
                });

                ui.row().w_fill().items_center().children(|ui| {
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("底部终端抽屉")
                            .ghost()
                            .icon(IconName::PanelBottom)
                            .small()
                            .clicked()
                        {
                            launch = Some(TabBarAction::ToggleBottomTerminal);
                        }
                    });
                    ui.spacer();
                    ui.kbd(format_args!("{bottom_term_key}"));
                });

                if !app.recent_workspaces.is_empty() {
                    ui.row().w_fill().pt(14).pb(2).children(|ui| {
                        ui.text("最近").text_sm().muted();
                    });
                    for path in app.recent_workspaces.iter().take(6) {
                        let label = path_name_cow(path);
                        let parent_display = path
                            .parent()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default();
                        ui.key(path, |ui| {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button(format_args!("{label}"))
                                        .ghost()
                                        .icon(IconName::Folder)
                                        .small()
                                        .aria_label(format_args!("打开最近项目 {label}"))
                                        .tooltip(format_args!("{}", path.display()))
                                        .clicked()
                                    {
                                        launch = Some(TabBarAction::OpenWorkspace(path.clone()));
                                    }
                                });
                                if !parent_display.is_empty() {
                                    ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                        ui.text(format_args!("{parent_display}"))
                                            .text_sm()
                                            .muted()
                                            .truncate();
                                    });
                                }
                            });
                        });
                    }
                }
            });
        });

        if let Some(act) = launch {
            match act {
                TabBarAction::OpenFolder => app.show_file_dialog(
                    ui,
                    DialogPurpose::OpenFolder,
                    FileDialog::open_folder().title("打开目录"),
                ),
                TabBarAction::OpenWorkspace(path) => {
                    if let Err(err) = app.open_workspace(path) {
                        app.status_message = Some(err);
                    }
                }
                TabBarAction::NewRepeater => app.new_repeater_tab(),
            TabBarAction::NewWsRepeater => app.new_ws_repeater_tab(),
                TabBarAction::OpenHistory => app.open_history_tab(),
                TabBarAction::OpenProxy => app.open_proxy_tab(),
                TabBarAction::OpenPlugins => app.open_plugins_tab(),
                TabBarAction::OpenReleaseNotes => app.open_release_notes_tab(),
                TabBarAction::NewTerminal => app.open_terminal_tab(),
                TabBarAction::ToggleIntercept => app.toggle_intercept(),
                TabBarAction::ToggleSidebar => app.sidebar_visible = !app.sidebar_visible,
                TabBarAction::ToggleBottomTerminal => app.toggle_bottom_terminal(),
                TabBarAction::Activate(_)
                | TabBarAction::Reorder { .. }
                | TabBarAction::Close(_)
                | TabBarAction::CloseOthers(_)
                | TabBarAction::CloseUnpinned
                | TabBarAction::TogglePin(_)
                | TabBarAction::DemoteTerminalToPanel(_)
                | TabBarAction::PromptRename(_)
                | TabBarAction::SetMarkdownMode(_, _)
                | TabBarAction::SetCsvMode(_, _) => {}
            }
        }
        return;
    };

    match kind {
        TabKind::History => {
            history::show_history_view(app, ui);
        }
        TabKind::Proxy => {
            proxy::show_proxy_view(app, ui);
        }
        TabKind::BrowserConsole => {
            browser_console::show_browser_console_view(app, ui);
        }
        TabKind::Plugins => {
            plugins::show_plugins_view(app, ui);
        }
        TabKind::Settings => {
            settings::show_settings_tab(app, ui);
        }
        TabKind::ReleaseNotes => {
            let t = ui.theme();
            let mut clicked_href: Option<String> = None;
            ui.column().fill().bg(t.background).children(|ui| {
                ui.row()
                    .w_fill()
                    .h(38)
                    .px(20)
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::FileText).size(14).text_color(t.accent);
                        ui.text(format_args!(
                            "FloatSuite v{} · 更新日志",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .text_size(12.5);
                        ui.spacer();
                        ui.text("只读文档").text_size(11.0).muted();
                    });
                ui.row().w_fill().h(1).bg(t.border);
                let out = markdown_doc::show_readonly_markdown_preview(
                    &mut app.release_notes_doc,
                    &app.clipboard,
                    ui,
                );
                clicked_href = out.markdown_link;
            });
            if let Some(href) = clicked_href {
                let base = app.release_notes_doc.path.clone();
                app.open_markdown_link(&base, &href);
            }
        }
        TabKind::Repeater(rep_id) => {
            repeater::show_repeater_view(app, tab_id, rep_id, &title, ui);
        }
        TabKind::WsRepeater(ws_id) => {
            ws_repeater::show_ws_repeater_view(app, ws_id, ui);
        }
        TabKind::File(file_id) => {
            let has_rich_preview = app
                .files
                .get(&file_id)
                .is_some_and(|f| f.rich_preview.is_some());
            let show_csv_table = app
                .files
                .get(&file_id)
                .is_some_and(|f| f.is_csv_or_tsv() && f.csv_mode == CsvViewMode::Table);
            let is_config_toml = app
                .files
                .get(&file_id)
                .is_some_and(|f| app.is_config_toml_path(&f.path));
            if has_rich_preview {
                let mut rich_act: Option<rich_preview::RichPreviewAction> = None;
                if let Some(file) = app.files.get_mut(&file_id)
                    && let Some(prev) = file.rich_preview.as_mut()
                {
                    rich_act = rich_preview::show_rich_file_preview(&file.path, prev, ui);
                }
                if let Some(act) = rich_act {
                    match act {
                        rich_preview::RichPreviewAction::OpenInDefaultApp(p) => {
                            app.open_with_default_app(p);
                        }
                        rich_preview::RichPreviewAction::RevealInFileManager(p) => {
                            app.reveal_in_file_manager(p);
                        }
                        rich_preview::RichPreviewAction::CopyText { text, notice } => {
                            app.clipboard.write_text(ui, &text);
                            app.status_message = Some(notice);
                        }
                    }
                }
            } else if show_csv_table {
                if let Some(file) = app.files.get_mut(&file_id) {
                    rich_preview::show_csv_table_view(file, ui);
                }
            } else if is_config_toml {
                settings::show_standalone_config_toml_tab(app, tab_id, file_id, &title, ui);
            } else {
                let base_editor_actions =
                    app.plugin_actions_for_target(floatsuite_plugin::ActionTarget::Editor);
                let mut editor_plugin_actions =
                    std::borrow::Cow::Borrowed(base_editor_actions.as_ref());
                let http_file_kind = app.files.get(&file_id).map(|f| {
                    let ext_http = f
                        .path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("http"));
                    let ext_resp = f
                        .path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("resp"));
                    let is_req =
                        ext_http || file_editor::looks_like_http_request_text(&f.content);
                    let is_resp =
                        ext_resp || file_editor::looks_like_http_response_text(&f.content);
                    (is_req, is_resp)
                });
                if let Some((is_req, is_resp)) = http_file_kind
                    && (is_req || is_resp)
                {
                    let http_target = if is_req {
                        floatsuite_plugin::ActionTarget::HistoryRequest
                    } else {
                        floatsuite_plugin::ActionTarget::HistoryResponse
                    };
                    for act in app.plugin_actions_for_target(http_target).iter() {
                        if !editor_plugin_actions
                            .iter()
                            .any(|e| e.plugin_id == act.plugin_id && e.action_id == act.action_id)
                        {
                            editor_plugin_actions.to_mut().push(act.clone());
                        }
                    }
                }
                let mut dirty_update: Option<bool> = None;
                let mut want_save = false;
                let mut want_send_to_repeater = false;
                let mut editor_ai_act: Option<file_editor::AiContextAction> = None;
                let mut editor_plugin_act: Option<(
                    plugin_menu::PluginMenuInvocation,
                    Option<String>,
                    Option<std::ops::Range<usize>>,
                )> = None;
                let mut md_link: Option<(PathBuf, String)> = None;
                if let Some(file) = app.files.get_mut(&file_id) {
                    let out = file_editor::show_file_editor(
                        file,
                        &title,
                        &app.clipboard,
                        &editor_plugin_actions,
                        ui,
                    );
                    dirty_update = out.dirty_changed;
                    want_save = out.save_clicked;
                    want_send_to_repeater = out.send_to_repeater_clicked;
                    editor_ai_act = out.ai_action;
                    editor_plugin_act = out
                        .plugin_action
                        .map(|(inv, sel)| (inv, sel, out.plugin_selection_range));
                    if let Some(href) = out.markdown_link {
                        md_link = Some((file.path.clone(), href));
                    }
                }
                if let Some(dirty) = dirty_update {
                    app.set_tab_dirty(tab_id, dirty);
                }
                if want_save {
                    app.save_active_tab();
                }
                if want_send_to_repeater {
                    app.send_file_tab_to_repeater(file_id);
                }
                if let Some(ai_act) = editor_ai_act {
                    app.trigger_editor_ai_action(file_id, ai_act);
                }
                if let Some((src_path, href)) = md_link {
                    app.open_markdown_link(&src_path, &href);
                }
                if let Some((inv, selection, selection_range)) = editor_plugin_act {
                    app.trigger_editor_plugin_action(
                        tab_id,
                        file_id,
                        selection,
                        selection_range,
                        inv.plugin_id,
                        inv.plugin_name,
                        inv.action_id,
                        inv.action_title,
                    );
                }
            }
        }
        TabKind::Plugin(plugin_tab_id) => {
            plugin_page::show_plugin_bundle_tab(app, plugin_tab_id, &title, ui);
        }
        TabKind::Database(db_id) => {
            sqlite_viewer::show_sqlite_viewer(app, tab_id, db_id, &title, ui);
        }
        TabKind::SiteNode(site_tab_id) => {
            site::show_site_node_view(app, site_tab_id, ui);
        }
        TabKind::Terminal(term_id) => {
            let mut term_ev = terminal::TerminalPaneEvents::default();
            if let Some(term) = app.terminals.get_mut(&term_id) {
                term_ev = terminal::show_terminal_pane(term, &app.backend, &app.clipboard, ui);
            }
            if term_ev.focused {
                app.terminal_focused = true;
            }
            if term_ev.respawn && let Some(mut term) = app.terminals.remove(&term_id) {
                app.respawn_terminal(&mut term);
                app.terminals.insert(term_id, term);
            }
            if term_ev.new_terminal {
                app.open_terminal_tab();
            }
            if term_ev.close {
                app.close_tab(tab_id);
            }
        }
        TabKind::AiChat(_) => {
            if let Some(act) = ai_sidebar::show_ai_chat_tab(app, tab_id, &title, ui) {
                dispatch_ai_sidebar_action(app, ui, act);
            }
        }
    }
}

enum BottomTermAction {
    Activate(usize),
    CloseTab(usize),
    AddTab,
    PromoteToTab,
    ToggleMaximize,
    HidePanel,
}

fn show_bottom_terminal_card(
    app: &mut FloatSuiteApp,
    maximized: bool,
    left_pad: f32,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let tab_active_fill = active_tab_bg(is_dark);
    let active_idx = app.active_bottom_terminal;
    let mut header_act: Option<BottomTermAction> = None;
    let mut term_menu_open = false;
    let mut term_ev = terminal::TerminalPaneEvents::default();

    // Pre-collect tab header metadata to keep borrows clean.
    let term_tabs: Vec<(u64, String, bool)> = app
        .bottom_terminals
        .iter()
        .map(|term| {
            let exited = term.session.as_ref().is_none_or(|s| s.is_exited());
            (term.id, term.display_label().to_owned(), exited)
        })
        .collect();

    ui.column()
        .fill()
        .bg(t.background)
        .rounded(CARD_RADIUS)
        .shadow(3.0, 0.5, shadow)
        .when(is_dark, |c| c.border(1.0, border))
        .overflow_hidden()
        .children(|ui| {
            // Winc-style 36px floating terminal header: flat tabs (solid active pill + hairline
            // dividers, close slot only on active/hovered tab), '+' + overflow chevron, and panel
            // actions on the right. Header and terminal content share one flat card surface.
            ui.row()
                .w_fill()
                .h(36)
                .pl(left_pad)
                .pr(8)
                .gap(4)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    let mut term_overflow = ui.local("bterm_overflow", || false);
                    let (_, strip_resp) = ui
                        .scroll()
                        .w_fill()
                        .min_w(0)
                        .h(30)
                        .flex_row()
                        .scrollbar(Scrollbar::Never)
                        .children_with_response(|ui| {
                            ui.row().h_fill().gap(3).items_center().children(|ui| {
                                for (idx, (tid, label, exited)) in term_tabs.iter().enumerate() {
                                    let is_active = idx == active_idx;
                                    let prev_plain = idx
                                        .checked_sub(1)
                                        .is_some_and(|prev| prev != active_idx);
                                    if !is_active && prev_plain {
                                        let divider = if is_dark {
                                            Color::hex(0x3a4354)
                                        } else {
                                            Color::hex(0xd7dde8)
                                        };
                                        ui.canvas(1, 14).pointer_events_none().paint(|p| {
                                            p.rounded(Rect::new(0.0, 0.0, 1.0, 14.0), 0.5, divider);
                                        });
                                    }
                                    // Winc terminal tab mark: running is a muted dot, ended a warning dot.
                                    let dot_color = if *exited {
                                        t.warning
                                    } else {
                                        t.muted_foreground
                                    };
                                    ui.key(("bottom_term_tab", *tid), |ui| {
                                        let tab_hovered =
                                            ui.local(("bterm_pill_hover", *tid), || false);
                                        let tab_bg = if is_active {
                                            tab_active_fill
                                        } else if tab_hovered {
                                            t.muted
                                        } else {
                                            t.background.alpha(0.0)
                                        };
                                        let mut label_hovered = false;
                                        let mut trail_hovered = false;
                                        let (_, pill_resp) = ui
                                            .row()
                                            .h(26)
                                            .pl(7)
                                            .pr(3)
                                            .gap(2)
                                            .items_center()
                                            .rounded(8)
                                            .bg(tab_bg)
                                            .children_with_response(|ui| {
                                                ui.row().gap(3).items_center().children(|ui| {
                                                    ui.canvas(6, 6)
                                                        .pointer_events_none()
                                                        .paint(|p| {
                                                            p.rounded(
                                                                Rect::new(0.0, 0.0, 6.0, 6.0),
                                                                3.0,
                                                                dot_color,
                                                            );
                                                        });
                                                    let mut label_theme = ui.theme();
                                                    label_theme.font_size_sm = 13.0;
                                                    label_theme.control_height_sm = 22.0;
                                                    label_theme.spacing = 2.0;
                                                    label_theme.foreground = if *exited {
                                                        t.muted_foreground
                                                    } else if is_active {
                                                        t.foreground
                                                    } else {
                                                        chrome_icon(is_dark)
                                                    };
                                                    label_theme.muted =
                                                        t.background.alpha(0.0);
                                                    let btn_resp =
                                                        ui.with_theme(label_theme, |ui| {
                                                            ui.button(format_args!("{label}"))
                                                                .small()
                                                                .ghost()
                                                                .aria_label(format_args!(
                                                                    "底部终端标签 {label}"
                                                                ))
                                                                .response()
                                                        });
                                                    label_hovered = btn_resp.hovered();
                                                    if btn_resp.clicked() {
                                                        header_act = Some(
                                                            BottomTermAction::Activate(idx),
                                                        );
                                                    }
                                                });

                                                let mut close_theme = ui.theme();
                                                close_theme.foreground = chrome_icon(is_dark);
                                                close_theme.control_height_sm = 18.0;
                                                close_theme.font_size_sm = 10.0;
                                                close_theme.radius = 9.0;
                                                close_theme.muted = if is_dark {
                                                    Color::hex(0x3a4354)
                                                } else {
                                                    Color::hex(0xdce2ec)
                                                };
                                                if is_active || tab_hovered {
                                                    ui.with_theme(close_theme, |ui| {
                                                        let close_resp = ui
                                                            .button(format_args!(
                                                                "关闭终端 {label}"
                                                            ))
                                                            .icon(IconName::Close)
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label(format_args!(
                                                                "关闭终端标签 {label}"
                                                            ))
                                                            .tooltip(format_args!("关闭 {label}"))
                                                            .response();
                                                        trail_hovered = close_resp.hovered();
                                                        if close_resp.clicked() {
                                                            header_act = Some(
                                                                BottomTermAction::CloseTab(idx),
                                                            );
                                                        }
                                                    });
                                                } else {
                                                    ui.row().w(18).h(18).children(|_| {});
                                                }
                                            });
                                        ui.local_mut(("bterm_pill_hover", *tid), || false, |h| {
                                            *h = pill_resp.hovered()
                                                || label_hovered
                                                || trail_hovered;
                                        });
                                        if is_active {
                                            let revealed =
                                                ui.local("bterm_revealed", || None::<u64>);
                                            if revealed != Some(*tid) {
                                                ui.scroll_into_view(&pill_resp);
                                                ui.local_mut(
                                                    "bterm_revealed",
                                                    || None::<u64>,
                                                    |v| {
                                                        *v = Some(*tid);
                                                    },
                                                );
                                            }
                                        }
                                    });
                                }

                                // When tabs fit, Winc keeps '+' right after the last tab.
                                if !term_overflow {
                                    with_chrome_icons(ui, |ui| {
                                        if ui
                                            .button("新建底部终端")
                                            .icon(IconName::Plus)
                                            .icon_only()
                                            .small()
                                            .ghost()
                                            .aria_label("新建底部终端")
                                            .tooltip("新建终端会话")
                                            .clicked()
                                        {
                                            header_act = Some(BottomTermAction::AddTab);
                                        }
                                    });
                                }
                            });
                        });
                    if let Some(metrics) = ui.scroll_metrics(&strip_resp) {
                        term_overflow = if term_overflow {
                            metrics.extent > metrics.viewport + 62.0
                        } else {
                            metrics.max_offset() > 0.5
                        };
                    }
                    ui.local_mut("bterm_overflow", || false, |v| *v = term_overflow);

                    with_chrome_icons(ui, |ui| {
                        ui.row().gap(2).items_center().children(|ui| {
                            if term_overflow {
                                if ui
                                    .button("新建底部终端")
                                    .icon(IconName::Plus)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("新建底部终端")
                                    .tooltip("新建终端会话")
                                    .clicked()
                                {
                                    header_act = Some(BottomTermAction::AddTab);
                                }
                                let list_btn = ui
                                    .button("全部终端标签")
                                    .icon(IconName::ChevronDown)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("全部终端标签")
                                    .tooltip("全部终端标签")
                                    .response();
                                ui.dropdown_menu(&list_btn).children(|ui| {
                                    term_menu_open = true;
                                    for (idx, (_, label, _)) in term_tabs.iter().enumerate() {
                                        let marker = if idx == active_idx { "● " } else { "" };
                                        if ui
                                            .menu_item(format_args!("{marker}{label}"))
                                            .clicked()
                                        {
                                            header_act =
                                                Some(BottomTermAction::Activate(idx));
                                        }
                                    }
                                });
                            }

                            if !term_tabs.is_empty()
                                && ui
                                    .button("移至标签页")
                                    .icon(IconName::PanelBottomToEditor)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("移至主标签页")
                                    .tooltip("移至主标签栏")
                                    .clicked()
                            {
                                header_act = Some(BottomTermAction::PromoteToTab);
                            }

                            let (max_icon, max_tip) = if maximized {
                                (IconName::Shrink, "还原终端面板")
                            } else {
                                (IconName::Expand, "最大化终端面板")
                            };
                            if ui
                                .button(max_tip)
                                .icon(max_icon)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label(max_tip)
                                .tooltip(max_tip)
                                .clicked()
                            {
                                header_act = Some(BottomTermAction::ToggleMaximize);
                            }

                            if ui
                                .button("关闭底部终端")
                                .icon(IconName::CollapseDown)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("关闭底部终端")
                                .tooltip("隐藏终端面板")
                                .clicked()
                            {
                                header_act = Some(BottomTermAction::HidePanel);
                            }
                        });
                    });
                });

            if let Some(term) = app.bottom_terminals.get_mut(active_idx) {
                if !app.bottom_terminal_open {
                    term.pending_focus = false;
                }
                term_ev = terminal::show_terminal_pane(term, &app.backend, &app.clipboard, ui);
            } else {
                ui.column().fill().center().children(|ui| {
                    show_quiet_empty(ui, IconName::Terminal, "暂无活动终端会话");
                });
            }
        });

    if term_menu_open {
        app.preview_webview_obscured = true;
    }

    if term_ev.focused && app.bottom_terminal_open {
        app.terminal_focused = true;
    }
    if term_ev.respawn && active_idx < app.bottom_terminals.len() {
        let mut term = app.bottom_terminals.remove(active_idx);
        app.respawn_terminal(&mut term);
        app.bottom_terminals.insert(active_idx, term);
    }
    if term_ev.new_terminal {
        app.add_bottom_terminal();
    }
    if term_ev.close {
        app.close_bottom_terminal(active_idx);
    }

    if let Some(act) = header_act {
        match act {
            BottomTermAction::Activate(idx) => {
                if idx < app.bottom_terminals.len() {
                    app.active_bottom_terminal = idx;
                    if let Some(term) = app.bottom_terminals.get_mut(idx) {
                        term.pending_focus = true;
                    }
                }
            }
            BottomTermAction::CloseTab(idx) => app.request_close_bottom_terminal(idx),
            BottomTermAction::AddTab => app.add_bottom_terminal(),
            BottomTermAction::PromoteToTab => app.promote_bottom_terminal_to_tab(),
            BottomTermAction::ToggleMaximize => {
                app.bottom_terminal_maximized = !app.bottom_terminal_maximized;
                if let Some(term) = app.active_bottom_terminal_mut() {
                    term.pending_focus = true;
                }
            }
            BottomTermAction::HidePanel => {
                app.bottom_terminal_open = false;
                app.bottom_terminal_maximized = false;
                app.terminal_focused = false;
                for term in &mut app.bottom_terminals {
                    term.pending_focus = false;
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct StatusBreadcrumbCache {
    ws_root: Option<PathBuf>,
    file_path: PathBuf,
    lang_name: &'static str,
    breadcrumb: Option<Arc<str>>,
}

fn format_status_breadcrumb(root: &Path, file_path: &Path) -> Arc<str> {
    let root_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace");
    match file_path.strip_prefix(root) {
        Ok(rel) => {
            let mut out = String::with_capacity(root_name.len() + rel.as_os_str().len() + 16);
            out.push_str(root_name);
            for comp in rel.components() {
                if let std::path::Component::Normal(seg) = comp {
                    out.push_str("  ›  ");
                    out.push_str(&seg.to_string_lossy());
                }
            }
            Arc::from(out)
        }
        Err(_) => Arc::from(file_path.display().to_string()),
    }
}

enum StatusBarAction {
    OpenProxyTab,
    ToggleProxy,
    ToggleIntercept,
    ForwardAllIntercept,
    DropAllIntercept,
    CopyProxyAddr(String),
    CopyProxyCmd,
    OpenBrowserConsoleTab,
    LaunchDefaultBrowser,
    StartMoliConsole,
    DisconnectBrowserConsole,
    ToggleBrowserTunnel,
    SetBrowserTunnelTransport(floatsuite_core::browser_cdp::CdpHttpTransport),
    CopyBrowserTunnelAddr(String),
    CopyBrowserTunnelCurl(String),
    NewRepeaterTab,
    OpenPluginsTab,
    ReloadPlugins,
    QuickCodecPaste,
    QuickCodecSwap,
    QuickCodecClear,
    QuickCodecCopy(String),
    OpenSettings(SettingsSection),
    UpdatePrimaryAction,
    CancelUpdateDownload,
    OpenReleaseNotes,
    OpenUpdateReleasePage(String),
    ExportCa(CaExportFormat),
    OpenHistoryTab,
    RefreshHistory,
    ToggleTheme,
    ToggleBottomTerminal,
    NewBottomTerminal,
    NewMainTerminalTab,
    ToggleAiPanel,
    NewAiSession,
    ToggleNoticePanel,
    ToggleNoticeDnd,
    MarkAllNoticesRead,
    ClearAllNotices,
}

fn show_status_bar(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let outer_bg = shell_bg(is_dark);
    let mut action: Option<StatusBarAction> = None;
    let mut status_menu_open = false;
    let bottom_term_key = cmd_shortcut_label(ui, Cmd::ToggleBottomTerminal);
    let toggle_ai_key = cmd_shortcut_label(ui, Cmd::ToggleAiPanel);
    let open_settings_key = cmd_shortcut_label(ui, Cmd::OpenSettings);
    let new_repeater_key = cmd_shortcut_label(ui, Cmd::NewRepeater);

    let active_file_meta = app.active_tab_id.and_then(|tid| {
        let tab = app.tabs.iter().find(|tb| tb.id == tid)?;
        let TabKind::File(fid) = tab.kind else {
            return None;
        };
        let file = app.files.get(&fid)?;
        if file.load_failed {
            return None;
        }
        let show_editor_metrics = !(file.uses_visual_toml_editor()
            && file.toml_mode == crate::state::TomlEditMode::Visual);
        let ws_root_ref = app.workspace.as_ref().map(|ws| ws.root.as_path());
        let file_path = file.path.as_path();
        let (lang, breadcrumb) = ui.local_mut(
            "status_bar_breadcrumb_cache",
            StatusBreadcrumbCache::default,
            |cache| {
                if cache.ws_root.as_deref() != ws_root_ref
                    || cache.file_path.as_path() != file_path
                {
                    cache.ws_root = ws_root_ref.map(PathBuf::from);
                    cache.file_path.clear();
                    cache.file_path.push(file_path);
                    cache.lang_name = syntax::SyntaxLang::from_path(file_path).display_name();
                    cache.breadcrumb =
                        ws_root_ref.map(|root| format_status_breadcrumb(root, file_path));
                }
                (cache.lang_name, cache.breadcrumb.clone())
            },
        );
        let metrics = if show_editor_metrics {
            let (line, col) = file.cursor_line_col();
            let eol = file.line_ending_label();
            Some((line, col, eol, lang))
        } else {
            None
        };
        Some((metrics, breadcrumb))
    });

    // Dedicated compact footer theme: 22px `.small()` controls centered inside the 26px footer
    // leave 2px vertical breathing room so active pills never clip top/bottom.
    let mut footer_theme = t;
    footer_theme.foreground = chrome_icon(is_dark);
    footer_theme.control_height_sm = 22.0;
    footer_theme.font_size_sm = 11.5;
    footer_theme.radius = 5.0;

    let mut active_footer_theme = footer_theme;
    active_footer_theme.foreground = t.accent;

    let active_pill_bg = t.accent.alpha(if is_dark { 0.24 } else { 0.14 });
    let proxy_running = app.proxy.running;
    let intercept_on = app.proxy.intercept_enabled;
    let queue_len = app.proxy.queue.len();
    let queue_empty = queue_len == 0;
    let has_workspace = app.workspace.is_some();
    let bottom_open = app.bottom_terminal_open;
    let ai_visible = app.ai_panel_visible;
    let notice_panel_open = app.notices.panel_open;
    let notice_dnd = app.notices.do_not_disturb;
    let notice_unread = app.notices.unread_count();
    let notice_total = app.notices.items.len();

    let browser_connected = app.browser_console.connected;
    let browser_connecting = app.browser_console.connecting;
    let tunnel_running = app.browser_console.tunnel_running;
    let tunnel_starting = app.browser_console.tunnel_starting;
    let tunnel_transport = app.browser_console.tunnel_transport;
    let has_moli = app
        .browser
        .detected
        .iter()
        .any(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli);
    let enabled_upstream_count = app
        .proxy
        .rules
        .upstream_proxies
        .iter()
        .filter(|r| r.enabled)
        .count();
    let enabled_mr_count = app
        .proxy
        .rules
        .match_replace
        .iter()
        .filter(|r| r.enabled)
        .count();
    let enabled_plugins_count = app.plugins.list.iter().filter(|p| p.enabled).count();
    let error_plugins_count = app
        .plugins
        .list
        .iter()
        .filter(|p| matches!(p.status, floatsuite_plugin::PluginStatus::Error(_)))
        .count();
    let total_plugins_count = app.plugins.list.len();

    let (win_w, _) = ui.window_size();
    let compact_pills = win_w < 1140.0;
    let tight_gap = win_w < 1160.0;
    let show_rich_left_badges = win_w >= 1120.0;
    let show_secondary_editor_metrics = win_w >= 1220.0;
    let show_editor_lang = win_w >= 900.0;

    // Unified hover themes for status-dot pills: the outer pill row owns the single rounded
    // background & hover fill while the inner ghost button stays transparent on hover so the
    // dot + label behave as one seamless pill.
    let mut pill_btn_theme = footer_theme;
    pill_btn_theme.muted = t.background.alpha(0.0);
    let mut active_pill_btn_theme = active_footer_theme;
    active_pill_btn_theme.muted = t.background.alpha(0.0);
    let pill_hover_bg = t.muted;

    // Seamless Winc footer sitting directly on the outer shell tray (no harsh divider line)
    ui.row()
        .w_fill()
        .min_w(0)
        .h(26)
        .px(if win_w < 920.0 {
            6
        } else if tight_gap {
            8
        } else {
            12
        })
        .gap(if win_w < 920.0 {
            3
        } else if tight_gap {
            5
        } else if win_w < 1260.0 {
            6
        } else {
            8
        })
        .items_center()
        .overflow_hidden()
        .bg(outer_bg)
        .children(|ui| {
            let dot_color = if proxy_running {
                t.success
            } else {
                t.muted_foreground.alpha(0.6)
            };

            ui.with_theme(footer_theme, |ui| {
                let addr_label: &str = app
                    .proxy
                    .bound_addr
                    .as_deref()
                    .unwrap_or(app.proxy.listen_addr_input.as_str());
                let (proxy_btn, proxy_row_resp) = ui
                    .row()
                    .h(22)
                    .pl(6)
                    .pr(2)
                    .gap(2)
                    .items_center()
                    .rounded(5)
                    .hover(|s| s.bg(pill_hover_bg))
                    .children_with_response(|ui| {
                        ui.canvas(6, 6).pointer_events_none().paint(|p| {
                            p.rounded(cpui::Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, dot_color);
                        });
                        ui.with_theme(pill_btn_theme, |ui| {
                            ui.button(format_args!("Proxy {addr_label}"))
                                .ghost()
                                .small()
                                .aria_label("打开 Proxy 状态")
                                .response()
                        })
                    });
                if proxy_btn.clicked() || proxy_row_resp.clicked() {
                    action = Some(StatusBarAction::OpenProxyTab);
                }
                let mut show_proxy_menu = |ui: &mut Ui<'_>| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        let (toggle_label, toggle_icon) = if proxy_running {
                            ("停止代理", IconName::Pause)
                        } else {
                            ("启动代理", IconName::Play)
                        };
                        if ui.menu_item(toggle_label).icon(toggle_icon).clicked() {
                            action = Some(StatusBarAction::ToggleProxy);
                        }
                        let intercept_item = if intercept_on {
                            "关闭 Intercept"
                        } else {
                            "开启 Intercept"
                        };
                        if ui.menu_item(intercept_item).icon(IconName::Zap).clicked() {
                            action = Some(StatusBarAction::ToggleIntercept);
                        }
                        ui.menu_separator();
                        if ui.menu_item("复制代理地址").icon(IconName::Copy).clicked() {
                            action = Some(StatusBarAction::CopyProxyAddr(addr_label.to_owned()));
                        }
                        if ui
                            .menu_item("复制 HTTPS_PROXY 命令")
                            .icon(IconName::Terminal)
                            .clicked()
                        {
                            action = Some(StatusBarAction::CopyProxyCmd);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("打开 stream.proxy")
                            .icon(IconName::Zap)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenProxyTab);
                        }
                        if ui.menu_item("代理设置").icon(IconName::Settings).clicked() {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Proxy));
                        }
                    });
                };
                ui.context_menu(&proxy_btn).children(&mut show_proxy_menu);
                ui.context_menu(&proxy_row_resp)
                    .children(&mut show_proxy_menu);

                let intercept_dot = if intercept_on && queue_len > 0 {
                    t.warning
                } else if intercept_on {
                    t.accent
                } else {
                    t.muted_foreground.alpha(0.45)
                };
                let intercept_theme = if intercept_on {
                    active_pill_btn_theme
                } else {
                    pill_btn_theme
                };
                let intercept_hover_bg = if intercept_on {
                    t.accent.alpha(if is_dark { 0.30 } else { 0.18 })
                } else {
                    pill_hover_bg
                };
                let (intercept_btn, intercept_row_resp) = ui
                    .row()
                    .h(22)
                    .pl(6)
                    .pr(2)
                    .gap(2)
                    .items_center()
                    .rounded(5)
                    .when(intercept_on, |r| {
                        r.bg(t.accent.alpha(if is_dark { 0.22 } else { 0.12 }))
                    })
                    .hover(|s| s.bg(intercept_hover_bg))
                    .children_with_response(|ui| {
                        ui.canvas(6, 6).pointer_events_none().paint(|p| {
                            p.rounded(cpui::Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, intercept_dot);
                        });
                        ui.with_theme(intercept_theme, |ui| {
                            if intercept_on && queue_len > 0 {
                                ui.button(format_args!("Intercept ON ({queue_len})"))
                                    .ghost()
                                    .small()
                                    .aria_label("切换拦截状态")
                                    .response()
                            } else {
                                ui.button(if intercept_on {
                                    "Intercept ON"
                                } else {
                                    "Intercept OFF"
                                })
                                .ghost()
                                .small()
                                .aria_label("切换拦截状态")
                                .response()
                            }
                        })
                    });
                if intercept_btn.clicked() || intercept_row_resp.clicked() {
                    action = Some(StatusBarAction::ToggleIntercept);
                }
                let mut show_intercept_menu = |ui: &mut Ui<'_>| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        let toggle_label = if intercept_on {
                            "关闭拦截"
                        } else {
                            "开启拦截"
                        };
                        if ui.menu_item(toggle_label).icon(IconName::Zap).clicked() {
                            action = Some(StatusBarAction::ToggleIntercept);
                        }
                        if ui
                            .menu_item("全部放行")
                            .icon(IconName::ArrowRight)
                            .disabled(queue_empty)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ForwardAllIntercept);
                        }
                        if ui
                            .menu_item("全部丢弃")
                            .icon(IconName::Trash)
                            .disabled(queue_empty)
                            .clicked()
                        {
                            action = Some(StatusBarAction::DropAllIntercept);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("打开 stream.proxy")
                            .icon(IconName::Zap)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenProxyTab);
                        }
                    });
                };
                ui.context_menu(&intercept_btn)
                    .children(&mut show_intercept_menu);
                ui.context_menu(&intercept_row_resp)
                    .children(&mut show_intercept_menu);

                // Live Browser Console & Browser Tunnel status pill
                let tunnel_addr_display: &str = app
                    .browser_console
                    .tunnel_bound_addr
                    .as_deref()
                    .unwrap_or_else(|| {
                        let s = app.browser_console.tunnel_addr_input.trim();
                        if s.is_empty() { "127.0.0.1:8081" } else { s }
                    });
                let browser_engine_label: &str = if app.browser_console.engine_label.is_empty() {
                    "CDP"
                } else {
                    app.browser_console.engine_label.as_str()
                };
                let browser_target_title: &str = app
                    .browser_console
                    .selected_target()
                    .map(|tg| {
                        if !tg.title.trim().is_empty() {
                            tg.title.as_str()
                        } else if !tg.url.is_empty() {
                            tg.url.as_str()
                        } else {
                            "空白页"
                        }
                    })
                    .unwrap_or("空白页");
                let browser_dot = if browser_connected {
                    t.success
                } else if tunnel_running || browser_connecting || tunnel_starting {
                    t.warning
                } else {
                    t.muted_foreground.alpha(0.45)
                };
                let tunnel_port_tag: &str = match tunnel_addr_display.rfind(':') {
                    Some(idx) => &tunnel_addr_display[idx..],
                    None => tunnel_addr_display,
                };
                let browser_active = browser_connected || tunnel_running;
                let browser_theme = if browser_active {
                    active_pill_btn_theme
                } else {
                    pill_btn_theme
                };
                let browser_hover_bg = if browser_active {
                    t.success.alpha(if is_dark { 0.26 } else { 0.16 })
                } else {
                    pill_hover_bg
                };
                let (browser_btn, browser_row_resp) = ui
                    .row()
                    .h(22)
                    .pl(if compact_pills { 5 } else { 6 })
                    .pr(2)
                    .gap(if compact_pills { 1 } else { 2 })
                    .items_center()
                    .rounded(5)
                    .when(browser_active, |r| {
                        r.bg(t.success.alpha(if is_dark { 0.18 } else { 0.10 }))
                    })
                    .hover(|s| s.bg(browser_hover_bg))
                    .children_with_response(|ui| {
                        ui.canvas(6, 6).pointer_events_none().paint(|p| {
                            p.rounded(cpui::Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, browser_dot);
                        });
                        ui.with_theme(browser_theme, |ui| {
                            let btn = if tunnel_running && browser_connected {
                                ui.button(format_args!("Browser · {tunnel_port_tag}"))
                            } else if tunnel_running {
                                ui.button(format_args!("Tunnel {tunnel_port_tag}"))
                            } else if browser_connecting {
                                ui.button("Browser...")
                            } else {
                                ui.button("Browser")
                            };
                            let btn = btn
                                .icon(IconName::Globe)
                                .when(compact_pills, |b| b.icon_only())
                                .ghost()
                                .small()
                                .aria_label("Browser Console 状态");
                            match (browser_connected, tunnel_running) {
                                (true, true) => {
                                    let tr_name = match tunnel_transport {
                                        floatsuite_core::browser_cdp::CdpHttpTransport::Fetch => {
                                            "Fetch"
                                        }
                                        floatsuite_core::browser_cdp::CdpHttpTransport::Xhr => {
                                            "XHR"
                                        }
                                    };
                                    btn.tooltip(format_args!(
                                        "Browser Console 已连接（{browser_engine_label} · {browser_target_title}）· Browser Tunnel 运行于 {tunnel_addr_display}（{tr_name}）· 右键快捷操作"
                                    ))
                                    .response()
                                }
                                (true, false) => btn
                                    .tooltip(format_args!(
                                        "Browser Console 已连接（{browser_engine_label} · {browser_target_title}）· 点击打开，右键可启停隧道"
                                    ))
                                    .response(),
                                (false, true) => btn
                                    .tooltip(format_args!(
                                        "Browser Tunnel 已监听 {tunnel_addr_display}，但尚未连接浏览器 · 点击打开 console.browser"
                                    ))
                                    .response(),
                                (false, false) => btn
                                    .tooltip(
                                        "Browser Console 未连接 · 点击打开，右键可一键启动浏览器或隧道",
                                    )
                                    .response(),
                            }
                        })
                    });
                if browser_btn.clicked() || browser_row_resp.clicked() {
                    action = Some(StatusBarAction::OpenBrowserConsoleTab);
                }
                let mut show_browser_menu = |ui: &mut Ui<'_>| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("打开 console.browser")
                            .icon(IconName::Globe)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenBrowserConsoleTab);
                        }
                        if browser_connected {
                            if ui
                                .menu_item("断开浏览器连接")
                                .icon(IconName::Pause)
                                .clicked()
                            {
                                action = Some(StatusBarAction::DisconnectBrowserConsole);
                            }
                        } else {
                            if ui
                                .menu_item("一键启动默认浏览器")
                                .icon(IconName::Play)
                                .clicked()
                            {
                                action = Some(StatusBarAction::LaunchDefaultBrowser);
                            }
                            if has_moli
                                && ui
                                    .menu_item("启动 Moli 无头引擎")
                                    .icon(IconName::Terminal)
                                    .clicked()
                            {
                                action = Some(StatusBarAction::StartMoliConsole);
                            }
                        }
                        ui.menu_separator();
                        let tunnel_toggle_clicked = if tunnel_running || tunnel_starting {
                            ui.menu_item(format_args!("停止隧道 ({tunnel_port_tag})"))
                                .icon(IconName::Pause)
                                .clicked()
                        } else {
                            ui.menu_item(format_args!("启动 Browser Tunnel ({tunnel_port_tag})"))
                                .icon(IconName::Link)
                                .clicked()
                        };
                        if tunnel_toggle_clicked {
                            action = Some(StatusBarAction::ToggleBrowserTunnel);
                        }
                        let next_tr = match tunnel_transport {
                            floatsuite_core::browser_cdp::CdpHttpTransport::Fetch => {
                                floatsuite_core::browser_cdp::CdpHttpTransport::Xhr
                            }
                            floatsuite_core::browser_cdp::CdpHttpTransport::Xhr => {
                                floatsuite_core::browser_cdp::CdpHttpTransport::Fetch
                            }
                        };
                        let switch_tr_label = match next_tr {
                            floatsuite_core::browser_cdp::CdpHttpTransport::Xhr => {
                                "隧道引擎切换为 XHR"
                            }
                            floatsuite_core::browser_cdp::CdpHttpTransport::Fetch => {
                                "隧道引擎切换为 Fetch"
                            }
                        };
                        if ui
                            .menu_item(switch_tr_label)
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            action = Some(StatusBarAction::SetBrowserTunnelTransport(next_tr));
                        }
                        if ui
                            .menu_item(format_args!("复制隧道代理 http://{tunnel_addr_display}"))
                            .icon(IconName::Copy)
                            .clicked()
                        {
                            action = Some(StatusBarAction::CopyBrowserTunnelAddr(format!(
                                "http://{tunnel_addr_display}"
                            )));
                        }
                        if ui
                            .menu_item("复制隧道 curl 示例")
                            .icon(IconName::Terminal)
                            .clicked()
                        {
                            action = Some(StatusBarAction::CopyBrowserTunnelCurl(format!(
                                "curl -k -x http://{tunnel_addr_display} https://target.example.com/api"
                            )));
                        }
                        ui.menu_separator();
                        if ui.menu_item("浏览器设置").icon(IconName::Settings).clicked() {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Browser));
                        }
                    });
                };
                ui.context_menu(&browser_btn)
                    .children(&mut show_browser_menu);
                ui.context_menu(&browser_row_resp)
                    .children(&mut show_browser_menu);

                // Smart proxy-rules badge (only shown when upstream proxy or Match & Replace is active)
                if show_rich_left_badges && (enabled_upstream_count > 0 || enabled_mr_count > 0) {
                    let rule_btn = ui
                        .row()
                        .h(22)
                        .px(4)
                        .items_center()
                        .rounded(5)
                        .bg(t.warning.alpha(if is_dark { 0.18 } else { 0.12 }))
                        .children(|ui| {
                            let btn = match (enabled_upstream_count, enabled_mr_count) {
                                (u, 0) => ui.button(format_args!("上游代理 ({u})")),
                                (0, m) => ui.button(format_args!("替换规则 ({m})")),
                                (u, m) => ui.button(format_args!("上游 {u} · 替换 {m}")),
                            };
                            btn.icon(IconName::ExternalLink)
                                .ghost()
                                .small()
                                .aria_label("活跃代理规则状态")
                                .tooltip("当前已启用上游代理或 Match & Replace 规则，点击进入代理设置")
                                .response()
                        });
                    if rule_btn.clicked() {
                        action = Some(StatusBarAction::OpenSettings(SettingsSection::Proxy));
                    }
                }
            });

            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                if let Some(msg) = &app.status_message {
                    ui.text(format_args!("{msg}"))
                        .text_size(11.5)
                        .muted()
                        .truncate();
                } else if let Some((_, Some(ref crumb))) = active_file_meta {
                    ui.text(format_args!("{crumb}"))
                        .text_size(11.5)
                        .muted()
                        .truncate();
                }
            });

            if let Some((Some((line, col, eol, lang)), _)) = &active_file_meta {
                ui.row()
                    .gap(if show_secondary_editor_metrics { 10 } else { 6 })
                    .items_center()
                    .children(|ui| {
                        ui.text(format_args!("{line}:{col}"))
                            .text_size(11.5)
                            .muted()
                            .tabular_nums(true);
                        if show_secondary_editor_metrics {
                            ui.text(*eol).text_size(11.5).muted();
                            ui.text("UTF-8").text_size(11.5).muted();
                            ui.text("空格: 2").text_size(11.5).muted();
                        }
                        if show_editor_lang {
                            ui.text(*lang).text_size(11.5).muted();
                        }
                    });
            }

            ui.with_theme(footer_theme, |ui| {
                // Quick Codec (Base64 / URL / Hex / JWT / HTML / Unicode) popover tool
                let codec_has_text = !app.quick_codec.input.is_empty();
                let codec_theme = if codec_has_text {
                    active_footer_theme
                } else {
                    footer_theme
                };
                let codec_btn = ui
                    .row()
                    .h(22)
                    .items_center()
                    .rounded(5)
                    .when(codec_has_text, |r| r.bg(active_pill_bg))
                    .children(|ui| {
                        ui.with_theme(codec_theme, |ui| {
                            ui.button("编解码")
                                .icon(IconName::Code)
                                .when(compact_pills, |b| b.icon_only())
                                .ghost()
                                .small()
                                .aria_label("快捷编解码工具")
                                .tooltip("快捷编解码 / JWT 解析（Base64 · URL · Hex · JWT · HTML · Unicode）")
                                .response()
                        })
                    });
                ui.popover(&codec_btn)
                    .side(Side::Top)
                    .align(Align::End)
                    .children(|ui| {
                        status_menu_open = true;
                        ui.with_theme(t, |ui| {
                            use crate::views::quick_codec::{QuickCodecDir, QuickCodecMode};
                            ui.column().w(388).gap(9).children(|ui| {
                                ui.row().w_fill().items_center().gap(6).children(|ui| {
                                    ui.text("快捷编解码")
                                        .text_size(13)
                                        .font_semibold()
                                        .text_color(t.foreground);
                                    ui.spacer();
                                    if app.quick_codec.mode != QuickCodecMode::Jwt {
                                        let mut cur_dir = app.quick_codec.dir;
                                        if ui
                                            .segmented(&mut cur_dir)
                                            .small()
                                            .aria_label("切换编解码方向")
                                            .children(|g| {
                                                g.item(QuickCodecDir::Decode, "解码");
                                                g.item(QuickCodecDir::Encode, "编码");
                                            })
                                        {
                                            app.quick_codec.dir = cur_dir;
                                        }
                                    } else {
                                        ui.badge("JWT 拆解").tone(Tone::Accent);
                                    }
                                });

                                let mut cur_mode = app.quick_codec.mode;
                                if ui
                                    .segmented(&mut cur_mode)
                                    .small()
                                    .aria_label("选择编解码格式")
                                    .children(|g| {
                                        g.item(QuickCodecMode::Base64, "Base64");
                                        g.item(QuickCodecMode::Url, "URL");
                                        g.item(QuickCodecMode::Hex, "Hex");
                                        g.item(QuickCodecMode::Jwt, "JWT");
                                        g.item(QuickCodecMode::Html, "HTML");
                                        g.item(QuickCodecMode::Unicode, "Unicode");
                                    })
                                {
                                    app.quick_codec.mode = cur_mode;
                                }

                                ui.textarea(&mut app.quick_codec.input)
                                    .w_fill()
                                    .h(74)
                                    .placeholder(match app.quick_codec.mode {
                                        QuickCodecMode::Jwt => {
                                            "粘贴 JWT Token（支持带 Bearer 前缀）…"
                                        }
                                        _ => "输入或粘贴待转换文本…",
                                    })
                                    .aria_label("快捷编解码输入框");

                                let (out_ok, out_text) = match app.quick_codec.output() {
                                    Ok(s) => (true, s.to_owned()),
                                    Err(e) => (false, e.to_owned()),
                                };

                                ui.column()
                                    .w_fill()
                                    .rounded(6)
                                    .border(1, t.border)
                                    .p(8)
                                    .children(|ui| {
                                        ui.scroll()
                                            .w_fill()
                                            .max_h(150)
                                            .scrollbar(Scrollbar::Auto)
                                            .children(|ui| {
                                                if out_text.is_empty() {
                                                    ui.text("转换结果将实时显示在这里")
                                                        .text_size(11.5)
                                                        .text_color(t.muted_foreground);
                                                } else if out_ok {
                                                    ui.text(out_text.as_str())
                                                        .text_size(12)
                                                        .font(cpui::FontKind::Mono)
                                                        .text_color(t.foreground);
                                                } else {
                                                    ui.text(out_text.as_str())
                                                        .text_size(11.5)
                                                        .text_color(t.danger);
                                                }
                                            });
                                    });

                                ui.row().w_fill().items_center().gap(6).children(|ui| {
                                    if ui
                                        .button("粘贴")
                                        .icon(IconName::Clipboard)
                                        .ghost()
                                        .small()
                                        .aria_label("从剪贴板粘贴到编解码器")
                                        .clicked()
                                    {
                                        action = Some(StatusBarAction::QuickCodecPaste);
                                    }
                                    if app.quick_codec.mode != QuickCodecMode::Jwt
                                        && ui
                                            .button("互换")
                                            .icon(IconName::Refresh)
                                            .ghost()
                                            .small()
                                            .disabled(!out_ok || out_text.is_empty())
                                            .aria_label("互换输入输出")
                                            .clicked()
                                    {
                                        action = Some(StatusBarAction::QuickCodecSwap);
                                    }
                                    if ui
                                        .button("清空")
                                        .ghost()
                                        .small()
                                        .disabled(app.quick_codec.input.is_empty())
                                        .aria_label("清空编解码输入")
                                        .clicked()
                                    {
                                        action = Some(StatusBarAction::QuickCodecClear);
                                    }
                                    ui.spacer();
                                    if out_ok && !out_text.is_empty() {
                                        ui.text(format_args!("{} B", out_text.len()))
                                            .text_size(11)
                                            .tabular_nums(true)
                                            .text_color(t.muted_foreground);
                                    }
                                    if ui
                                        .button("复制结果")
                                        .icon(IconName::Copy)
                                        .primary()
                                        .small()
                                        .disabled(!out_ok || out_text.is_empty())
                                        .aria_label("复制编解码结果")
                                        .clicked()
                                    {
                                        action = Some(StatusBarAction::QuickCodecCopy(out_text));
                                    }
                                });
                            });
                        });
                    });

                // Quick New Repeater button (+ right-click quick-create menu)
                let new_rep_btn = ui
                    .button("新建请求")
                    .icon(IconName::Plus)
                    .icon_only()
                    .ghost()
                    .small()
                    .aria_label("快捷新建 Repeater")
                    .tooltip(format_args!("新建 Repeater 请求 ({new_repeater_key}) · 右键更多"))
                    .response();
                if new_rep_btn.clicked() {
                    action = Some(StatusBarAction::NewRepeaterTab);
                }
                ui.context_menu(&new_rep_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("新建 Repeater (.http)")
                            .icon(IconName::Send)
                            .clicked()
                        {
                            action = Some(StatusBarAction::NewRepeaterTab);
                        }
                        if ui
                            .menu_item("打开 console.browser")
                            .icon(IconName::Globe)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenBrowserConsoleTab);
                        }
                        if ui
                            .menu_item("新建主区终端")
                            .icon(IconName::Terminal)
                            .clicked()
                        {
                            action = Some(StatusBarAction::NewMainTerminalTab);
                        }
                    });
                });

                // Plugins status pill (count + error highlight + right-click hot reload)
                let plugin_btn = ui
                    .row()
                    .h(22)
                    .items_center()
                    .rounded(5)
                    .when(error_plugins_count > 0, |r| {
                        r.bg(t.danger.alpha(if is_dark { 0.20 } else { 0.12 }))
                    })
                    .tabular_nums(true)
                    .children(|ui| {
                        if error_plugins_count > 0 {
                            ui.button(format_args!("{enabled_plugins_count} !"))
                                .icon(IconName::Plug)
                                .when(compact_pills, |b| b.icon_only())
                                .ghost()
                                .small()
                                .aria_label("插件状态")
                                .tooltip(format_args!(
                                    "插件：{enabled_plugins_count}/{total_plugins_count} 已启用 · {error_plugins_count} 个加载失败（点击查看，右键热重载）"
                                ))
                                .response()
                        } else {
                            ui.button(format_args!("{enabled_plugins_count}"))
                                .icon(IconName::Plug)
                                .when(compact_pills, |b| b.icon_only())
                                .ghost()
                                .small()
                                .aria_label("插件状态")
                                .tooltip(format_args!(
                                    "插件：{enabled_plugins_count}/{total_plugins_count} 已启用（点击管理，右键热重载）"
                                ))
                                .response()
                        }
                    });
                if plugin_btn.clicked() {
                    action = Some(StatusBarAction::OpenPluginsTab);
                }
                ui.context_menu(&plugin_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("打开插件管理")
                            .icon(IconName::Plug)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenPluginsTab);
                        }
                        if ui
                            .menu_item("热重载工作区插件")
                            .icon(IconName::Refresh)
                            .disabled(!has_workspace)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ReloadPlugins);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("插件运行时设置")
                            .icon(IconName::Settings)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Plugins));
                        }
                    });
                });

                // Winc-style unobtrusive app update pill: completely hidden until a newer version
                // is discovered, then advances in place: 更新 vX.Y.Z -> 下载中 xx% -> 重启以更新.
                // Uses matching semantic foreground colors + zero per-frame String allocations.
                match &app.updater.status {
                    crate::state::AppUpdateStatus::Available(rel) => {
                        let ver = rel.version.as_str();
                        let html_url = rel.html_url.as_str();
                        let can_self = app.updater.delivery.can_self_replace();
                        let hover_bg = t.accent.alpha(if is_dark { 0.30 } else { 0.20 });
                        let up_btn = ui
                            .row()
                            .h(22)
                            .items_center()
                            .rounded(5)
                            .bg(t.accent.alpha(if is_dark { 0.22 } else { 0.13 }))
                            .hover(|s| s.bg(hover_bg))
                            .children(|ui| {
                                ui.with_theme(active_pill_btn_theme, |ui| {
                                    let btn = if compact_pills {
                                        ui.button("更新")
                                    } else {
                                        ui.button(format_args!("更新 v{ver}"))
                                    };
                                    let btn = btn
                                        .icon(IconName::Download)
                                        .ghost()
                                        .small()
                                        .aria_label("状态栏更新按钮");
                                    if can_self {
                                        btn.tooltip(format_args!(
                                            "发现新版本 FloatSuite v{ver}，点击开始下载并校验更新"
                                        ))
                                        .response()
                                    } else {
                                        btn.tooltip(format_args!(
                                            "发现新版本 FloatSuite v{ver}，点击打开 GitHub Releases 下载页"
                                        ))
                                        .response()
                                    }
                                })
                            });
                        if up_btn.clicked() {
                            action = Some(StatusBarAction::UpdatePrimaryAction);
                        }
                        ui.context_menu(&up_btn).children(|ui| {
                            status_menu_open = true;
                            ui.with_theme(t, |ui| {
                                let primary_clicked = if can_self {
                                    ui.menu_item(format_args!("下载并更新至 v{ver}"))
                                        .icon(IconName::Download)
                                        .clicked()
                                } else {
                                    ui.menu_item(format_args!("打开 v{ver} 下载页"))
                                        .icon(IconName::Download)
                                        .clicked()
                                };
                                if primary_clicked {
                                    action = Some(StatusBarAction::UpdatePrimaryAction);
                                }
                                if ui
                                    .menu_item("在浏览器打开 Release 页面")
                                    .icon(IconName::ExternalLink)
                                    .clicked()
                                {
                                    action = Some(StatusBarAction::OpenUpdateReleasePage(
                                        html_url.to_owned(),
                                    ));
                                }
                                ui.menu_separator();
                                if ui.menu_item("关于与更新设置").icon(IconName::Settings).clicked() {
                                    action =
                                        Some(StatusBarAction::OpenSettings(SettingsSection::Updates));
                                }
                            });
                        });
                    }
                    crate::state::AppUpdateStatus::Downloading { release, stage, .. } => {
                        let ver = release.version.as_str();
                        let pct = app.updater.download_percent();
                        let hover_bg = t.accent.alpha(if is_dark { 0.26 } else { 0.18 });
                        let up_btn = ui
                            .row()
                            .h(22)
                            .items_center()
                            .rounded(5)
                            .bg(t.accent.alpha(if is_dark { 0.18 } else { 0.10 }))
                            .hover(|s| s.bg(hover_bg))
                            .tabular_nums(true)
                            .children(|ui| {
                                ui.with_theme(active_pill_btn_theme, |ui| {
                                    let btn = match (compact_pills, pct) {
                                        (true, Some(p)) => ui.button(format_args!("{p}%")),
                                        (true, None) => ui.button("下载中"),
                                        (false, Some(p)) => ui.button(format_args!("下载中 {p}%")),
                                        (false, None) => ui.button("下载中..."),
                                    };
                                    btn.icon(IconName::Download)
                                        .ghost()
                                        .small()
                                        .aria_label("状态栏更新按钮")
                                        .tooltip(format_args!(
                                            "正在更新至 v{ver}：{stage}（点击查看详情，右键可取消）"
                                        ))
                                        .response()
                                })
                            });
                        if up_btn.clicked() {
                            action = Some(StatusBarAction::UpdatePrimaryAction);
                        }
                        ui.context_menu(&up_btn).children(|ui| {
                            status_menu_open = true;
                            ui.with_theme(t, |ui| {
                                if ui.menu_item("查看下载详情").icon(IconName::Settings).clicked() {
                                    action =
                                        Some(StatusBarAction::OpenSettings(SettingsSection::Updates));
                                }
                                if ui.menu_item("取消下载").icon(IconName::Close).clicked() {
                                    action = Some(StatusBarAction::CancelUpdateDownload);
                                }
                            });
                        });
                    }
                    crate::state::AppUpdateStatus::ReadyToRestart { release, .. } => {
                        let ver = release.version.as_str();
                        let mut success_pill_theme = active_pill_btn_theme;
                        success_pill_theme.foreground = t.success;
                        let hover_bg = t.success.alpha(if is_dark { 0.32 } else { 0.22 });
                        let up_btn = ui
                            .row()
                            .h(22)
                            .items_center()
                            .rounded(5)
                            .bg(t.success.alpha(if is_dark { 0.24 } else { 0.15 }))
                            .hover(|s| s.bg(hover_bg))
                            .children(|ui| {
                                ui.with_theme(success_pill_theme, |ui| {
                                    let btn = if compact_pills {
                                        ui.button("重启")
                                    } else {
                                        ui.button("重启以更新")
                                    };
                                    btn.icon(IconName::Refresh)
                                        .ghost()
                                        .small()
                                        .aria_label("状态栏更新按钮")
                                        .tooltip(format_args!(
                                            "FloatSuite v{ver} 已通过 SHA-256 校验，点击重启以应用更新"
                                        ))
                                        .response()
                                })
                            });
                        if up_btn.clicked() {
                            action = Some(StatusBarAction::UpdatePrimaryAction);
                        }
                        ui.context_menu(&up_btn).children(|ui| {
                            status_menu_open = true;
                            ui.with_theme(t, |ui| {
                                if ui
                                    .menu_item(format_args!("立即重启应用 v{ver}"))
                                    .icon(IconName::Refresh)
                                    .clicked()
                                {
                                    action = Some(StatusBarAction::UpdatePrimaryAction);
                                }
                                if ui.menu_item("关于与更新设置").icon(IconName::Settings).clicked() {
                                    action =
                                        Some(StatusBarAction::OpenSettings(SettingsSection::Updates));
                                }
                            });
                        });
                    }
                    crate::state::AppUpdateStatus::Failed { release, error, .. } => {
                        let ver = release.version.as_str();
                        let mut danger_pill_theme = active_pill_btn_theme;
                        danger_pill_theme.foreground = t.danger;
                        let hover_bg = t.danger.alpha(if is_dark { 0.30 } else { 0.20 });
                        let up_btn = ui
                            .row()
                            .h(22)
                            .items_center()
                            .rounded(5)
                            .bg(t.danger.alpha(if is_dark { 0.22 } else { 0.13 }))
                            .hover(|s| s.bg(hover_bg))
                            .children(|ui| {
                                ui.with_theme(danger_pill_theme, |ui| {
                                    let btn = if compact_pills {
                                        ui.button("重试")
                                    } else {
                                        ui.button("更新失败 · 重试")
                                    };
                                    btn.icon(IconName::Refresh)
                                        .ghost()
                                        .small()
                                        .aria_label("状态栏更新按钮")
                                        .tooltip(format_args!(
                                            "更新至 v{ver} 失败：{error}（点击重试）"
                                        ))
                                        .response()
                                })
                            });
                        if up_btn.clicked() {
                            action = Some(StatusBarAction::UpdatePrimaryAction);
                        }
                        ui.context_menu(&up_btn).children(|ui| {
                            status_menu_open = true;
                            ui.with_theme(t, |ui| {
                                if ui.menu_item("重试更新").icon(IconName::Refresh).clicked() {
                                    action = Some(StatusBarAction::UpdatePrimaryAction);
                                }
                                if ui.menu_item("关于与更新设置").icon(IconName::Settings).clicked() {
                                    action =
                                        Some(StatusBarAction::OpenSettings(SettingsSection::Updates));
                                }
                            });
                        });
                    }
                    crate::state::AppUpdateStatus::Idle
                    | crate::state::AppUpdateStatus::Checking { .. }
                    | crate::state::AppUpdateStatus::UpToDate
                    | crate::state::AppUpdateStatus::CheckFailed(_) => {}
                }

                let ca_btn = ui
                    .button("CA 证书")
                    .icon(IconName::Shield)
                    .when(compact_pills, |b| b.icon_only().tooltip("导出 CA 证书"))
                    .ghost()
                    .small()
                    .aria_label("导出 CA 证书")
                    .response();
                if ca_btn.clicked() {
                    action = Some(StatusBarAction::ExportCa(CaExportFormat::Pem));
                }
                ui.context_menu(&ca_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("导出 PEM 证书")
                            .icon(IconName::Shield)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ExportCa(CaExportFormat::Pem));
                        }
                        if ui
                            .menu_item("导出 DER 证书")
                            .icon(IconName::Shield)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ExportCa(CaExportFormat::Der));
                        }
                    });
                });

                let history_btn = ui
                    .row()
                    .h(22)
                    .items_center()
                    .tabular_nums(true)
                    .children(|ui| {
                        ui.button(format_args!("{} 条", app.history.total_count))
                            .ghost()
                            .small()
                            .aria_label("历史流量统计")
                            .tooltip("打开 history.flow")
                            .response()
                    });
                if history_btn.clicked() {
                    action = Some(StatusBarAction::OpenHistoryTab);
                }
                ui.context_menu(&history_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("打开 history.flow")
                            .icon(IconName::History)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenHistoryTab);
                        }
                        if ui.menu_item("刷新历史").icon(IconName::Refresh).clicked() {
                            action = Some(StatusBarAction::RefreshHistory);
                        }
                    });
                });

                let (theme_icon, theme_tip) = match app.theme_mode {
                    ThemeMode::Light => (IconName::Moon, "切换为深色主题"),
                    ThemeMode::Dark => (IconName::Sun, "切换为浅色主题"),
                };
                let theme_btn = ui
                    .button("切换主题")
                    .icon(theme_icon)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("切换主题")
                    .tooltip(theme_tip);
                if theme_btn.clicked() {
                    action = Some(StatusBarAction::ToggleTheme);
                }

                let term_theme = if bottom_open {
                    active_footer_theme
                } else {
                    footer_theme
                };
                let term_btn = ui
                    .row()
                    .h(22)
                    .items_center()
                    .rounded(5)
                    .when(bottom_open, |r| r.bg(active_pill_bg))
                    .children(|ui| {
                        ui.with_theme(term_theme, |ui| {
                            ui.button("切换底部终端")
                                .icon(IconName::Terminal)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("切换底部终端")
                                .tooltip(format_args!("切换底部终端 ({bottom_term_key})"))
                                .response()
                        })
                    });
                if term_btn.clicked() {
                    action = Some(StatusBarAction::ToggleBottomTerminal);
                }
                ui.context_menu(&term_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        let toggle_label = if bottom_open {
                            "隐藏终端面板"
                        } else {
                            "显示终端面板"
                        };
                        if ui
                            .menu_item(toggle_label)
                            .icon(IconName::PanelBottom)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ToggleBottomTerminal);
                        }
                        if ui
                            .menu_item("新建终端标签页")
                            .icon(IconName::Plus)
                            .clicked()
                        {
                            action = Some(StatusBarAction::NewBottomTerminal);
                        }
                        if ui
                            .menu_item("在主标签栏新建终端")
                            .icon(IconName::Terminal)
                            .clicked()
                        {
                            action = Some(StatusBarAction::NewMainTerminalTab);
                        }
                    });
                });

                let ai_busy = app.has_any_ai_busy();
                let ai_theme = if ai_visible || ai_busy {
                    active_footer_theme
                } else {
                    footer_theme
                };
                let ai_btn = ui
                    .row()
                    .h(22)
                    .px(if ai_busy && !ai_visible { 4 } else { 0 })
                    .gap(3)
                    .items_center()
                    .rounded(5)
                    .when(ai_visible || ai_busy, |r| r.bg(active_pill_bg))
                    .children(|ui| {
                        if ai_busy && !ai_visible {
                            ui.canvas(5, 5).pointer_events_none().paint(|p| {
                                p.rounded(cpui::Rect::new(0.0, 0.0, 5.0, 5.0), 2.5, t.accent);
                            });
                        }
                        ui.with_theme(ai_theme, |ui| {
                            let btn = ui
                                .button("切换 AI 面板")
                                .icon(IconName::MessageSquare)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("切换 AI 面板");
                            if ai_busy {
                                btn.tooltip(format_args!(
                                    "AI 助手 · Agent 正在后台运行 ({toggle_ai_key})"
                                ))
                                .response()
                            } else {
                                btn.tooltip(format_args!("AI 助手 ({toggle_ai_key})"))
                                    .response()
                            }
                        })
                    });
                if ai_btn.clicked() {
                    action = Some(StatusBarAction::ToggleAiPanel);
                }
                ui.context_menu(&ai_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        let toggle_label = if ai_visible {
                            "隐藏 AI 面板"
                        } else {
                            "显示 AI 面板"
                        };
                        if ui
                            .menu_item(toggle_label)
                            .icon(IconName::MessageSquare)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ToggleAiPanel);
                        }
                        if ui
                            .menu_item("新建 AI 会话")
                            .icon(IconName::Plus)
                            .disabled(!has_workspace)
                            .clicked()
                        {
                            action = Some(StatusBarAction::NewAiSession);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("打开 AI 设置")
                            .icon(IconName::Settings)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Ai));
                        }
                    });
                });

                let settings_active = app
                    .active_tab_id
                    .and_then(|id| app.tabs.iter().find(|tb| tb.id == id))
                    .is_some_and(|tb| tb.kind == TabKind::Settings);
                let settings_theme = if settings_active {
                    active_footer_theme
                } else {
                    footer_theme
                };
                let settings_btn = ui
                    .row()
                    .h(22)
                    .items_center()
                    .rounded(5)
                    .when(settings_active, |r| r.bg(active_pill_bg))
                    .children(|ui| {
                        ui.with_theme(settings_theme, |ui| {
                            ui.button("设置")
                                .icon(IconName::Settings)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("设置")
                                .tooltip(format_args!("工作台与 AI 设置 ({open_settings_key})"))
                                .response()
                        })
                    });
                if settings_btn.clicked() {
                    action = Some(StatusBarAction::OpenSettings(app.settings_section));
                }
                ui.context_menu(&settings_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        if ui
                            .menu_item("AI 助手设置")
                            .icon(IconName::MessageSquare)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Ai));
                        }
                        if ui
                            .menu_item("代理与 TLS 设置")
                            .icon(IconName::Zap)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Proxy));
                        }
                        if ui
                            .menu_item("浏览器设置")
                            .icon(IconName::Globe)
                            .clicked()
                        {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Browser));
                        }
                        if ui
                            .menu_item("工作台与快捷键")
                            .icon(IconName::Settings)
                            .clicked()
                        {
                            action =
                                Some(StatusBarAction::OpenSettings(SettingsSection::Workbench));
                        }
                        if ui.menu_item("插件管理").icon(IconName::Plug).clicked() {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Plugins));
                        }
                        ui.menu_separator();
                        if ui.menu_item("关于与更新").icon(IconName::Refresh).clicked() {
                            action = Some(StatusBarAction::OpenSettings(SettingsSection::Updates));
                        }
                        if ui.menu_item("查看更新日志").icon(IconName::FileText).clicked() {
                            action = Some(StatusBarAction::OpenReleaseNotes);
                        }
                    });
                });

                let notice_theme = if notice_panel_open {
                    active_footer_theme
                } else {
                    footer_theme
                };
                let notice_icon = if notice_dnd {
                    IconName::BellOff
                } else {
                    IconName::Bell
                };
                let highest_tone = app
                    .notices
                    .highest_unread_tone()
                    .unwrap_or(NoticeTone::Info);
                let badge_bg = match highest_tone {
                    NoticeTone::Danger => t.danger,
                    NoticeTone::Warning => t.warning,
                    NoticeTone::Success => t.success,
                    NoticeTone::Info | NoticeTone::Neutral => t.accent,
                };
                let (notice_btn, notice_row_resp) = ui
                    .row()
                    .h(22)
                    .px(if notice_unread > 0 { 4 } else { 0 })
                    .gap(4)
                    .items_center()
                    .rounded(5)
                    .when(notice_panel_open, |r| r.bg(active_pill_bg))
                    .when(!notice_panel_open && notice_unread > 0, |r| {
                        r.hover(|s| s.bg(t.muted))
                    })
                    .children_with_response(|ui| {
                        let btn = ui.with_theme(notice_theme, |ui| {
                            let builder = ui
                                .button("通知中心")
                                .icon(notice_icon)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("通知中心");
                            if notice_dnd {
                                builder
                                    .tooltip(format_args!(
                                        "通知中心（免打扰已开启 · {notice_unread} 条未读 / 共 {notice_total} 条）"
                                    ))
                                    .response()
                            } else if notice_unread > 0 {
                                builder
                                    .tooltip(format_args!(
                                        "通知中心（{notice_unread} 条未读 / 共 {notice_total} 条）"
                                    ))
                                    .response()
                            } else {
                                builder
                                    .tooltip(format_args!("通知中心（共 {notice_total} 条）"))
                                    .response()
                            }
                        });
                        if notice_unread > 0 {
                            ui.row()
                                .h(15)
                                .min_w(16)
                                .px(4)
                                .center()
                                .rounded_full()
                                .bg(badge_bg)
                                .children(|ui| {
                                    if notice_unread > 99 {
                                        ui.text("99+")
                                            .text_size(10.0)
                                            .tabular_nums(true)
                                            .text_color(t.accent_foreground);
                                    } else {
                                        ui.text(format_args!("{notice_unread}"))
                                            .text_size(10.0)
                                            .tabular_nums(true)
                                            .text_color(t.accent_foreground);
                                    }
                                });
                        }
                        btn
                    });
                if notice_btn.clicked() || notice_row_resp.clicked() {
                    action = Some(StatusBarAction::ToggleNoticePanel);
                }
                ui.context_menu(&notice_btn).children(|ui| {
                    status_menu_open = true;
                    ui.with_theme(t, |ui| {
                        let toggle_label = if notice_panel_open {
                            "关闭通知中心"
                        } else {
                            "打开通知中心"
                        };
                        if ui.menu_item(toggle_label).icon(IconName::Bell).clicked() {
                            action = Some(StatusBarAction::ToggleNoticePanel);
                        }
                        let (dnd_label, dnd_icon) = if notice_dnd {
                            ("关闭免打扰", IconName::Bell)
                        } else {
                            ("开启免打扰", IconName::BellOff)
                        };
                        if ui.menu_item(dnd_label).icon(dnd_icon).clicked() {
                            action = Some(StatusBarAction::ToggleNoticeDnd);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("全部标为已读")
                            .icon(IconName::Check)
                            .disabled(notice_unread == 0)
                            .clicked()
                        {
                            action = Some(StatusBarAction::MarkAllNoticesRead);
                        }
                        if ui
                            .menu_item("清空通知")
                            .icon(IconName::Trash)
                            .disabled(notice_total == 0)
                            .clicked()
                        {
                            action = Some(StatusBarAction::ClearAllNotices);
                        }
                    });
                });
            });
        });

    if status_menu_open {
        app.preview_webview_obscured = true;
    }

    if let Some(act) = action {
        match act {
            StatusBarAction::OpenProxyTab => app.open_proxy_tab(),
            StatusBarAction::ToggleProxy => app.toggle_proxy(),
            StatusBarAction::ToggleIntercept => app.toggle_intercept(),
            StatusBarAction::ForwardAllIntercept => app.forward_all_intercept(),
            StatusBarAction::DropAllIntercept => app.drop_all_intercept(),
            StatusBarAction::CopyProxyAddr(addr) => {
                app.clipboard.write_text(ui, &addr);
                app.status_message = Some(format!("已复制代理地址: {addr}"));
            }
            StatusBarAction::CopyProxyCmd => {
                let cmd = app.proxy.proxy_cmd_display.clone();
                app.clipboard.write_text(ui, &cmd);
                app.status_message = Some("已复制代理环境变量命令到剪贴板".to_owned());
            }
            StatusBarAction::OpenBrowserConsoleTab => app.open_browser_console_tab(),
            StatusBarAction::LaunchDefaultBrowser => {
                app.open_browser_console_tab();
                if let Err(err) = app.launch_gui_browser_with_proxy(None, None, true) {
                    app.browser_console.last_error = Some(err.clone());
                    app.status_message = Some(err);
                }
            }
            StatusBarAction::StartMoliConsole => {
                app.open_browser_console_tab();
                app.browser_console_start_moli();
            }
            StatusBarAction::DisconnectBrowserConsole => app.browser_console_disconnect(),
            StatusBarAction::ToggleBrowserTunnel => app.browser_console_toggle_tunnel(),
            StatusBarAction::SetBrowserTunnelTransport(tr) => {
                app.browser_console_set_tunnel_transport(tr);
                app.status_message = Some(format!(
                    "Browser Tunnel 默认引擎已切换为 {}",
                    match tr {
                        floatsuite_core::browser_cdp::CdpHttpTransport::Fetch => "Fetch",
                        floatsuite_core::browser_cdp::CdpHttpTransport::Xhr => "XHR",
                    }
                ));
            }
            StatusBarAction::CopyBrowserTunnelAddr(addr) => {
                app.clipboard.write_text(ui, &addr);
                app.status_message = Some(format!("已复制隧道代理地址: {addr}"));
            }
            StatusBarAction::CopyBrowserTunnelCurl(cmd) => {
                app.clipboard.write_text(ui, &cmd);
                app.status_message = Some("已复制 Browser Tunnel curl 示例命令".to_owned());
            }
            StatusBarAction::NewRepeaterTab => app.new_repeater_tab(),
            StatusBarAction::OpenPluginsTab => app.open_plugins_tab(),
            StatusBarAction::ReloadPlugins => {
                app.reload_plugins();
                app.status_message = Some("已触发工作区插件热重载".to_owned());
            }
            StatusBarAction::QuickCodecPaste => {
                if let Some(txt) = app.clipboard.read_text(ui) {
                    app.quick_codec.input = txt;
                }
            }
            StatusBarAction::QuickCodecSwap => app.quick_codec.swap_with_output(),
            StatusBarAction::QuickCodecClear => app.quick_codec.clear(),
            StatusBarAction::QuickCodecCopy(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制编解码结果到剪贴板".to_owned());
            }
            StatusBarAction::OpenSettings(section) => app.open_settings_tab(section),
            StatusBarAction::UpdatePrimaryAction => app.trigger_status_bar_update_action(),
            StatusBarAction::CancelUpdateDownload => app.cancel_update_download(),
            StatusBarAction::OpenReleaseNotes => app.open_release_notes_tab(),
            StatusBarAction::OpenUpdateReleasePage(url) => app.open_external_url(&url),
            StatusBarAction::ExportCa(format) => {
                app.pending_ca_export_format = Some(format);
                let dialog = match format {
                    CaExportFormat::Pem => FileDialog::save_file()
                        .title("导出 Root CA 证书 (PEM)")
                        .file_name("floatsuite-ca.crt")
                        .filter("PEM Certificate", &["crt", "pem"]),
                    CaExportFormat::Der => FileDialog::save_file()
                        .title("导出 Root CA 证书 (DER)")
                        .file_name("floatsuite-ca.der")
                        .filter("DER Certificate", &["der", "cer"]),
                };
                app.show_file_dialog(ui, DialogPurpose::ExportCa, dialog);
            }
            StatusBarAction::OpenHistoryTab => app.open_history_tab(),
            StatusBarAction::RefreshHistory => {
                app.refresh_history_query();
                app.backend.refresh_history_count();
            }
            StatusBarAction::ToggleTheme => {
                let next = match app.theme_mode {
                    ThemeMode::Light => ThemeMode::Dark,
                    ThemeMode::Dark => ThemeMode::Light,
                };
                settings::apply_theme_mode(app, next, ui);
            }
            StatusBarAction::ToggleBottomTerminal => app.toggle_bottom_terminal(),
            StatusBarAction::NewBottomTerminal => app.add_bottom_terminal(),
            StatusBarAction::NewMainTerminalTab => app.open_terminal_tab(),
            StatusBarAction::ToggleAiPanel => app.toggle_ai_panel(),
            StatusBarAction::NewAiSession => {
                app.ai_panel_visible = true;
                app.new_ai_session();
            }
            StatusBarAction::ToggleNoticePanel => app.toggle_notice_panel(),
            StatusBarAction::ToggleNoticeDnd => {
                app.notices.do_not_disturb = !app.notices.do_not_disturb;
            }
            StatusBarAction::MarkAllNoticesRead => app.mark_all_notices_read(),
            StatusBarAction::ClearAllNotices => app.clear_all_notices(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::chrome_from_traffic_lights;
    use crate::macos_titlebar::TrafficLightMetrics;

    #[test]
    fn macos_chrome_aligns_top_bar_center_and_sidebar_icon_to_winc() {
        let chrome = chrome_from_traffic_lights(TrafficLightMetrics {
            right_x: 79.0,
            center_y: 24.5,
        });
        assert!((chrome.height - 39.0).abs() < 0.01);
        // SHELL_PAD (5.0) + left_pad (85.0) + 28pt button icon inset (6.0) = 96.0pt (matches Winc)
        assert!((chrome.left_pad - 85.0).abs() < 0.01);
    }
}
