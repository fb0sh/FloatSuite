//! Winc-style bottom-right Notice Center:
//! - Status-bar bell button with live unread badge count
//! - Floating bottom-right interactive popup stack (auto-hide with hover pause + sticky option)
//! - Expandable Notice Center history popover with read/clear/DND controls and interactive plugin buttons

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cpui::{Color, CursorIcon, IconName, Key, Rect, Ui};
use floatsuite_plugin::PluginUiButtonVariant;

use crate::state::{
    FloatSuiteApp, MAX_VISIBLE_NOTICE_POPUPS, NoticeItem, NoticeTone,
};
use crate::views::{card_border, card_shadow, with_chrome_icons};

/// Minimum gap before re-extending a hovered popup's 3s expiry timer (prevents spawning a
/// new Tokio timer task on every mouse-move/convergence pass).
const NOTICE_HOVER_REFRESH_THRESHOLD: Duration = Duration::from_millis(2_500);

enum NoticeUiAction {
    ClosePanel,
    ToggleDnd,
    MarkAllRead,
    ClearAll,
    MarkRead(u64),
    ClickNotice(u64),
    DismissPopup(u64),
    RemoveItem(u64),
    HoverPopup(u64),
    TriggerAction { notice_id: u64, action_index: usize },
}

fn tone_color(tone: NoticeTone, ui: &Ui<'_>) -> Color {
    let t = ui.theme();
    match tone {
        NoticeTone::Info => t.accent,
        NoticeTone::Success => t.success,
        NoticeTone::Warning => t.warning,
        NoticeTone::Danger => t.danger,
        NoticeTone::Neutral => t.muted_foreground,
    }
}

fn tone_icon(tone: NoticeTone) -> IconName {
    match tone {
        NoticeTone::Info | NoticeTone::Neutral => IconName::Info,
        NoticeTone::Success => IconName::Check,
        NoticeTone::Warning => IconName::Warning,
        NoticeTone::Danger => IconName::Alert,
    }
}

/// Renders the compact bell + unread badge count trigger in the bottom-right status bar.
pub fn show_status_bar_notice_button(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let unread = app.notices.unread_count();
    let total = app.notices.items.len();
    let panel_open = app.notices.panel_open;
    let dnd = app.notices.do_not_disturb;
    let highest_tone = app.notices.highest_unread_tone().unwrap_or(NoticeTone::Info);

    let icon = if dnd {
        IconName::BellOff
    } else {
        IconName::Bell
    };
    let badge_bg = match highest_tone {
        NoticeTone::Danger => t.danger,
        NoticeTone::Warning => t.warning,
        NoticeTone::Success => t.success,
        NoticeTone::Info | NoticeTone::Neutral => t.accent,
    };

    let mut toggle_clicked = false;
    let mut active_theme = t;
    if panel_open {
        active_theme.foreground = t.accent;
    }
    let (_, row_resp) = ui
        .row()
        .when(unread > 0, |r| r.pr(5).gap(3))
        .items_center()
        .rounded(5)
        .when(panel_open, |r| {
            r.bg(t.accent.alpha(if is_dark { 0.24 } else { 0.14 }))
        })
        .children_with_response(|ui| {
            ui.with_theme(active_theme, |ui| {
                let builder = ui
                    .button("通知中心")
                    .icon(icon)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("通知中心");
                let btn = if dnd {
                    builder.tooltip(format_args!(
                        "通知中心（免打扰已开启 · {unread} 条未读 / 共 {total} 条）"
                    ))
                } else if unread > 0 {
                    builder.tooltip(format_args!(
                        "通知中心（{unread} 条未读 / 共 {total} 条）"
                    ))
                } else {
                    builder.tooltip(format_args!("通知中心（共 {total} 条）"))
                };
                if btn.clicked() {
                    toggle_clicked = true;
                }
            });
            if unread > 0 {
                ui.row()
                    .h(15)
                    .min_w(16)
                    .px(4)
                    .center()
                    .rounded_full()
                    .bg(badge_bg)
                    .children(|ui| {
                        if unread > 99 {
                            ui.text("99+")
                                .text_size(10.0)
                                .tabular_nums(true)
                                .text_color(t.accent_foreground);
                        } else {
                            ui.text(format_args!("{unread}"))
                                .text_size(10.0)
                                .tabular_nums(true)
                                .text_color(t.accent_foreground);
                        }
                    });
            }
        });

    if toggle_clicked || row_resp.clicked() {
        app.toggle_notice_panel();
    }
}

/// Renders the bottom-right floating Notice Center panel (when open) or floating interactive
/// popup stack (when closed and not muted). Must be called inside the root workbench container.
pub fn show_notice_overlay(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    // Prune stale plugin-sourced notices when workspace switches or trust is revoked.
    let current_ws = app.workspace.as_ref().map(|ws| ws.root.as_path());
    let current_trusted = app.workspace_trusted;
    let mut should_prune_plugin_notices = false;
    ui.local_mut(
        "notice_ws_guard",
        || (current_ws.map(PathBuf::from), current_trusted),
        |prev| {
            if prev.0.as_deref() != current_ws || (prev.1 && !current_trusted) {
                should_prune_plugin_notices = true;
            }
            if prev.0.as_deref() != current_ws {
                prev.0 = current_ws.map(PathBuf::from);
            }
            prev.1 = current_trusted;
        },
    );
    if should_prune_plugin_notices {
        app.notices
            .items
            .retain(|n| n.source_plugin_id.is_none());
    }

    app.expire_notice_popups();

    let now = Instant::now();
    let (win_w, win_h) = ui.window_size();
    let is_dark = ui.theme().is_dark();
    let mut ui_action: Option<NoticeUiAction> = None;

    if app.notices.panel_open {
        if ui.take_key(Key::Escape) {
            app.notices.panel_open = false;
            return;
        }
        let panel_w = (win_w - 20.0).clamp(260.0, 388.0);
        let panel_max_h = (win_h - 48.0).clamp(120.0, 468.0);
        let unread = app.notices.unread_count();
        let dnd = app.notices.do_not_disturb;
        render_notice_panel(
            &app.notices.items,
            unread,
            dnd,
            panel_w,
            panel_max_h,
            is_dark,
            ui,
            &mut ui_action,
        );
    } else if !app.notices.do_not_disturb {
        let popups: Vec<&NoticeItem> = app
            .notices
            .items
            .iter()
            .filter(|n| n.popup_visible)
            .take(MAX_VISIBLE_NOTICE_POPUPS)
            .collect();
        if !popups.is_empty() {
            let popup_w = (win_w - 20.0).clamp(240.0, 344.0);
            render_floating_popup_stack(&popups, popup_w, is_dark, now, ui, &mut ui_action);
        }
    }

    if let Some(act) = ui_action {
        match act {
            NoticeUiAction::ClosePanel => app.notices.panel_open = false,
            NoticeUiAction::ToggleDnd => {
                app.notices.do_not_disturb = !app.notices.do_not_disturb;
            }
            NoticeUiAction::MarkAllRead => app.mark_all_notices_read(),
            NoticeUiAction::ClearAll => app.clear_all_notices(),
            NoticeUiAction::MarkRead(id) => app.mark_notice_read(id),
            NoticeUiAction::ClickNotice(id) => app.click_notice(id),
            NoticeUiAction::DismissPopup(id) => app.dismiss_notice_popup(id),
            NoticeUiAction::RemoveItem(id) => app.remove_notice(id),
            NoticeUiAction::HoverPopup(id) => app.extend_notice_popup_hover(id),
            NoticeUiAction::TriggerAction {
                notice_id,
                action_index,
            } => {
                app.trigger_notice_action(notice_id, action_index);
            }
        }
    }
}

fn render_floating_popup_stack(
    popups: &[&NoticeItem],
    popup_w: f32,
    is_dark: bool,
    now: Instant,
    ui: &mut Ui<'_>,
    action: &mut Option<NoticeUiAction>,
) {
    let t = ui.theme();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);

    ui.column()
        .absolute()
        .right(10)
        .bottom(34)
        .w(popup_w)
        .gap(8)
        .children(|ui| {
            // Render oldest of the visible slice on top, newest closest to the status bar bell.
            let popup_hover_bg = if is_dark {
                t.muted.alpha(0.55)
            } else {
                t.muted.alpha(0.65)
            };
            for &item in popups.iter().rev() {
                let accent = tone_color(item.tone, ui);
                let id = item.id;
                let clickable = item.on_click.is_some();
                ui.key(("notice_popup", id), |ui| {
                    let (_, resp) = ui
                        .row()
                        .w_fill()
                        .bg(t.background)
                        .when(clickable, |r| r.hover(|s| s.bg(popup_hover_bg)))
                        .rounded(10)
                        .border(1.0, border)
                        .shadow(12.0, 3.0, shadow)
                        .overflow_hidden()
                        .children_with_response(|ui| {
                            // Subtle 3px severity accent stripe on the left edge
                            ui.canvas(3, cpui::Sizing::FILL)
                                .pointer_events_none()
                                .paint(move |p| {
                                    p.rect(Rect::new(0.0, 0.0, 3.0, 400.0), accent);
                                });

                            ui.column().w_fill().min_w(0).p(10).gap(6).children(|ui| {
                                render_notice_card_content(item, true, is_dark, ui, action);
                            });
                        });
                    if clickable && resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if resp.clicked() && clickable && action.is_none() {
                        *action = Some(NoticeUiAction::ClickNotice(id));
                    } else {
                        let needs_hover_extend = item
                            .popup_expires_at
                            .is_none_or(|cur| cur < now + NOTICE_HOVER_REFRESH_THRESHOLD);
                        if resp.hovered() && !item.sticky && needs_hover_extend && action.is_none()
                        {
                            *action = Some(NoticeUiAction::HoverPopup(id));
                        }
                    }
                });
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn render_notice_panel(
    items: &VecDeque<NoticeItem>,
    unread: usize,
    dnd: bool,
    panel_w: f32,
    panel_max_h: f32,
    is_dark: bool,
    ui: &mut Ui<'_>,
    action: &mut Option<NoticeUiAction>,
) {
    let t = ui.theme();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let unread_row_bg = t.accent.alpha(if is_dark { 0.10 } else { 0.05 });
    let scroll_max_h = (panel_max_h - 58.0).clamp(80.0, 410.0);

    // Transparent full-window outside-click backdrop sits behind the panel so clicking anywhere
    // outside dismisses the Notice Center without leaking the click into lower workbench panes.
    let backdrop = ui.column().absolute().inset(0).children(|ui| {
        ui.canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
            .track_pointer()
            .aria_label("关闭通知中心遮罩")
            .paint(|_| {})
    });
    if backdrop.clicked() {
        *action = Some(NoticeUiAction::ClosePanel);
    }

    ui.column()
        .absolute()
        .right(10)
        .bottom(34)
        .w(panel_w)
        .max_h(panel_max_h)
        .bg(t.background)
        .rounded(12)
        .border(1.0, border)
        .shadow(18.0, 5.0, shadow)
        .overflow_hidden()
        .children(|ui| {
            // Header bar (directly on card background per Winc no-grey-bar rule)
            ui.row()
                .w_fill()
                .h(38)
                .px(12)
                .gap(6)
                .bg(t.background)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::Bell).size(14).text_color(t.foreground);
                    ui.text("通知").text_size(13.0);
                    if unread > 0 {
                        ui.row()
                            .h(18)
                            .px(6)
                            .center()
                            .rounded_full()
                            .bg(t.accent.alpha(if is_dark { 0.24 } else { 0.13 }))
                            .children(|ui| {
                                ui.text(format_args!("{unread} 未读"))
                                    .text_size(10.5)
                                    .tabular_nums(true)
                                    .text_color(t.accent);
                            });
                    }
                    ui.spacer();
                    with_chrome_icons(ui, |ui| {
                        ui.row().gap(2).items_center().children(|ui| {
                            let dnd_btn = ui
                                .button("免打扰")
                                .icon(if dnd {
                                    IconName::BellOff
                                } else {
                                    IconName::Bell
                                })
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("切换免打扰")
                                .tooltip(if dnd {
                                    "免打扰已开启（点击恢复右下角弹窗）"
                                } else {
                                    "开启免打扰（静默右下角弹窗，仍记录历史）"
                                });
                            if dnd_btn.clicked() {
                                *action = Some(NoticeUiAction::ToggleDnd);
                            }

                            if unread > 0
                                && ui
                                    .button("全部已读")
                                    .small()
                                    .ghost()
                                    .aria_label("全部标记已读")
                                    .clicked()
                            {
                                *action = Some(NoticeUiAction::MarkAllRead);
                            }

                            if !items.is_empty()
                                && ui
                                    .button("清空")
                                    .small()
                                    .ghost()
                                    .aria_label("清空全部通知")
                                    .clicked()
                            {
                                *action = Some(NoticeUiAction::ClearAll);
                            }

                            if ui
                                .button("关闭通知中心")
                                .icon(IconName::Close)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("关闭通知中心")
                                .tooltip("关闭通知中心")
                                .clicked()
                            {
                                *action = Some(NoticeUiAction::ClosePanel);
                            }
                        });
                    });
                });

            ui.separator();

            if items.is_empty() {
                ui.column()
                    .w_fill()
                    .py(36)
                    .px(20)
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Bell)
                            .size(22)
                            .text_color(t.muted_foreground);
                        ui.text("暂无通知").text_sm().muted();
                        ui.text("插件告警、扫描进度与系统重要提示会汇总在这里")
                            .text_size(11.5)
                            .muted();
                    });
            } else {
                let row_hover_bg = if is_dark {
                    t.muted.alpha(0.55)
                } else {
                    t.muted.alpha(0.70)
                };
                ui.scroll().w_fill().max_h(scroll_max_h).children(|ui| {
                    ui.column().w_fill().min_w(0).children(|ui| {
                        for (idx, item) in items.iter().enumerate() {
                            if idx > 0 {
                                ui.separator();
                            }
                            let id = item.id;
                            let is_unread = item.unread;
                            let clickable = item.on_click.is_some();
                            ui.key(("notice_row", id), |ui| {
                                let (_, row_resp) = ui
                                    .column()
                                    .w_fill()
                                    .min_w(0)
                                    .px(12)
                                    .py(10)
                                    .gap(6)
                                    .when(is_unread, |c| c.bg(unread_row_bg))
                                    .when(clickable, |c| c.hover(|s| s.bg(row_hover_bg)))
                                    .children_with_response(|ui| {
                                        render_notice_card_content(
                                            item, false, is_dark, ui, action,
                                        );
                                    });
                                if clickable && row_resp.hovered() {
                                    ui.set_cursor(CursorIcon::Pointer);
                                }
                                if row_resp.clicked() && action.is_none() {
                                    if clickable {
                                        *action = Some(NoticeUiAction::ClickNotice(id));
                                    } else if is_unread {
                                        *action = Some(NoticeUiAction::MarkRead(id));
                                    }
                                }
                            });
                        }
                    });
                });
            }
        });
}

fn render_notice_card_content(
    item: &NoticeItem,
    is_popup: bool,
    is_dark: bool,
    ui: &mut Ui<'_>,
    action: &mut Option<NoticeUiAction>,
) {
    let accent = tone_color(item.tone, ui);
    let icon = tone_icon(item.tone);
    let id = item.id;

    // Header row: [unread dot?] + tone icon + title + optional badge + source/time + close button
    ui.row()
        .w_fill()
        .min_w(0)
        .gap(6)
        .items_center()
        .children(|ui| {
            if !is_popup && item.unread {
                ui.canvas(6, 6).pointer_events_none().paint(move |p| {
                    p.rounded(Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, accent);
                });
            }
            ui.icon(icon).size(13).text_color(accent);
            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                ui.text(format_args!("{}", item.title))
                    .text_size(12.5)
                    .truncate();
            });

            if let Some(badge) = item.badge.as_deref() {
                ui.row()
                    .h(16)
                    .px(5)
                    .center()
                    .rounded_full()
                    .bg(accent.alpha(if is_dark { 0.24 } else { 0.14 }))
                    .children(|ui| {
                        ui.text(format_args!("{badge}"))
                            .text_size(10.0)
                            .tabular_nums(true)
                            .text_color(accent);
                    });
            }

            if !item.source_label.is_empty() && item.source_label != item.title {
                ui.row().max_w(100).min_w(0).overflow_hidden().children(|ui| {
                    ui.text(format_args!("{}", item.source_label))
                        .text_size(10.5)
                        .muted()
                        .truncate();
                });
            }
            if !is_popup && !item.timestamp_label.is_empty() {
                ui.text(format_args!("{}", item.timestamp_label))
                    .text_size(10.5)
                    .tabular_nums(true)
                    .muted();
            }

            if item.on_click.is_some() {
                let chevron_color = ui.theme().muted_foreground.alpha(0.75);
                ui.icon(IconName::ChevronRight)
                    .size(11)
                    .text_color(chevron_color);
            }

            with_chrome_icons(ui, |ui| {
                let btn = ui
                    .button("关闭")
                    .icon(IconName::Close)
                    .icon_only()
                    .small()
                    .ghost()
                    .tooltip(if is_popup { "收起弹窗" } else { "移除通知" });
                let clicked = if is_popup {
                    btn.aria_label(format_args!("关闭通知弹窗 {id}")).clicked()
                } else {
                    btn.aria_label(format_args!("移除通知 {id}")).clicked()
                };
                if clicked {
                    *action = Some(if is_popup {
                        NoticeUiAction::DismissPopup(id)
                    } else {
                        NoticeUiAction::RemoveItem(id)
                    });
                }
            });
        });

    // Body text
    if !item.message.is_empty() {
        let txt = ui.text(format_args!("{}", item.message)).text_size(12.0).muted();
        if is_popup {
            txt.line_clamp(3);
        }
    }

    // Optional progress bar
    if let Some(ratio) = item.progress {
        let pct = (ratio.clamp(0.0, 1.0) * 100.0).round() as u32;
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.row().w_fill().children(|ui| {
                ui.progress(Some(ratio.clamp(0.0, 1.0)));
            });
            ui.text(format_args!("{pct}%"))
                .text_size(10.5)
                .tabular_nums(true)
                .muted();
        });
    }

    // Optional interactive action buttons
    if !item.actions.is_empty() {
        ui.row().w_fill().gap(6).pt(2).items_center().children(|ui| {
            for (idx, act) in item.actions.iter().enumerate() {
                let btn = ui.button(act.label.as_str()).small();
                let resp = match act.variant {
                    PluginUiButtonVariant::Primary => btn.primary(),
                    PluginUiButtonVariant::Outline => btn.outline(),
                    PluginUiButtonVariant::Ghost => btn.ghost(),
                    PluginUiButtonVariant::Danger => btn.danger(),
                };
                if resp.clicked() {
                    *action = Some(NoticeUiAction::TriggerAction {
                        notice_id: id,
                        action_index: idx,
                    });
                }
            }
        });
    }
}
