//! Repeater view: target controls, send/cancel/save, session history stepper, and split editor.

use cpui::{Color, IconName, Ui};
use floatsuite_plugin::ActionTarget;

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::state::{FloatSuiteApp, PayloadViewMode};
use crate::views::plugin_menu::{
    PluginMenuInvocation, show_plugin_menu_items, textarea_selection_text,
};
use crate::views::{show_quiet_empty, status_tone, with_chrome_icons, with_toolbar_controls};

const SCHEME_OPTIONS: [(&str, &str); 2] = [("https", "https"), ("http", "http")];

fn format_response_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

enum RepeaterAction {
    Send,
    Cancel,
    Save,
    StepPrev,
    StepNext,
    CopyText(String),
    RunPluginAction {
        target: ActionTarget,
        selection: Option<String>,
        inv: PluginMenuInvocation,
    },
}

/// Renders a single `.http` Repeater tab view.
pub fn show_repeater_view(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    rep_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let pane_hdr_bg = if is_dark {
        Color::hex(0x1e232d)
    } else {
        Color::hex(0xf8f9fb)
    };
    let mut action: Option<RepeaterAction> = None;
    let mut dirty_update: Option<bool> = None;
    let repeater_plugin_actions = app.plugin_actions_for_target(ActionTarget::Repeater);
    let repeater_resp_plugin_actions =
        app.plugin_actions_for_target(ActionTarget::RepeaterResponse);

    let Some(rep) = app.repeaters.get_mut(&rep_id) else {
        ui.column().fill().center().children(|ui| {
            ui.empty(format_args!("未找到 Repeater 标签页: {title}"));
        });
        return;
    };

    let sending = rep.sending;
    let parse_failed = rep.parse_failed;
    let inline_editable = rep.is_inline_editable();
    let hist_len = rep.history.len();
    let hist_idx = rep.history_index;
    let active_meta = hist_idx.and_then(|idx| rep.history.get(idx)).map(|item| {
        (
            item.status_code,
            item.duration_ms,
            item.response_len,
            item.raw_response.is_some(),
        )
    });
    let can_prev = hist_idx.is_some_and(|i| i > 0);
    let can_next = hist_idx.is_some_and(|i| i + 1 < hist_len);
    let mut edited = false;
    let mut target_edited = false;
    let mut view_changed = false;

    let send_key = cmd_shortcut_label(ui, Cmd::SendRepeater);
    let save_key = cmd_shortcut_label(ui, Cmd::SaveActiveTab);

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc-style target & action toolbar
        ui.row()
            .w_fill()
            .min_w(0)
            .h(38)
            .px(12)
            .gap(6)
            .items_center()
            .overflow_hidden()
            .bg(t.background)
            .children(|ui| {
                // Compact grouped target address bar: scheme + host : port
                ui.row().gap(4).items_center().children(|ui| {
                    let mut scheme_val = if rep.scheme.eq_ignore_ascii_case("http") {
                        "http"
                    } else {
                        "https"
                    };
                    if ui
                        .select(&mut scheme_val, &SCHEME_OPTIONS)
                        .small()
                        .w(72)
                        .aria_label("目标 Scheme")
                        .changed()
                    {
                        rep.scheme = scheme_val.to_owned();
                        edited = true;
                        target_edited = true;
                    }

                    if ui
                        .text_input(&mut rep.host)
                        .placeholder("api.example.com")
                        .mono()
                        .small()
                        .w(176)
                        .aria_label("目标 Host")
                        .changed()
                    {
                        edited = true;
                        target_edited = true;
                    }

                    ui.text(":").text_sm().muted();

                    let port_placeholder = if scheme_val == "http" { "80" } else { "443" };
                    if ui
                        .text_input(&mut rep.port)
                        .placeholder(port_placeholder)
                        .mono()
                        .small()
                        .w(54)
                        .aria_label("目标 Port")
                        .changed()
                    {
                        edited = true;
                        target_edited = true;
                    }
                });

                if sending {
                    if ui
                        .button("取消")
                        .icon(IconName::Close)
                        .small()
                        .outline()
                        .clicked()
                    {
                        action = Some(RepeaterAction::Cancel);
                    }
                } else if ui
                    .button("发送")
                    .icon(IconName::Send)
                    .small()
                    .primary()
                    .disabled(parse_failed)
                    .tooltip(format_args!("发送请求 ({send_key})"))
                    .clicked()
                {
                    action = Some(RepeaterAction::Send);
                }

                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("保存")
                        .icon(IconName::Save)
                        .icon_only()
                        .small()
                        .ghost()
                        .disabled(parse_failed)
                        .aria_label("保存")
                        .tooltip(format_args!("保存 ({save_key})"))
                        .clicked()
                    {
                        action = Some(RepeaterAction::Save);
                    }
                });

                if !repeater_plugin_actions.is_empty() {
                    let plugin_btn = ui
                        .button("插件")
                        .icon(IconName::Plug)
                        .small()
                        .ghost()
                        .aria_label("Repeater 插件动作")
                        .response();
                    ui.dropdown_menu(&plugin_btn).children(|ui| {
                        if let Some(inv) = show_plugin_menu_items(
                            ui,
                            ActionTarget::Repeater,
                            &repeater_plugin_actions,
                            false,
                            false,
                        ) {
                            action = Some(RepeaterAction::RunPluginAction {
                                target: ActionTarget::Repeater,
                                selection: None,
                                inv,
                            });
                        }
                    });
                }

                ui.spacer();

                // Session history stepper — shown only once responses exist to keep idle view quiet
                if hist_len > 0 {
                    ui.row().gap(2).items_center().children(|ui| {
                        if ui
                            .button("上一条响应")
                            .icon(IconName::ChevronLeft)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_prev)
                            .aria_label("上一条响应")
                            .tooltip("上一条响应")
                            .clicked()
                        {
                            action = Some(RepeaterAction::StepPrev);
                        }
                        if let Some(idx) = hist_idx {
                            ui.text(format_args!("{} / {hist_len}", idx + 1))
                                .text_size(11.5)
                                .muted()
                                .tabular_nums(true);
                        }
                        if ui
                            .button("下一条响应")
                            .icon(IconName::ChevronRight)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_next)
                            .aria_label("下一条响应")
                            .tooltip("下一条响应")
                            .clicked()
                        {
                            action = Some(RepeaterAction::StepNext);
                        }
                    });
                }
            });

        ui.separator();

        if (parse_failed || !rep.error_is_send)
            && let Some(err) = &rep.error
        {
            ui.row().w_fill().px(12).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        // Resizable 50/50 split: symmetrical flush Request editor (left) | Response viewer (right)
        let mut split_w = rep.split_size;
        ui.resizable(&mut split_w)
            .min(220)
            .max(960)
            .min_rest(220)
            .first(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(32)
                        .px(10)
                        .gap(6)
                        .items_center()
                        .overflow_hidden()
                        .bg(pane_hdr_bg)
                        .children(|ui| {
                            ui.text("Request").text_size(12.0);
                            if rep.dirty {
                                ui.badge("未保存").warning();
                            }
                            ui.spacer();
                            with_toolbar_controls(ui, |ui| {
                                if ui
                                    .checkbox(&mut rep.auto_content_length, "Auto CL")
                                    .aria_label("Repeater Auto Content-Length")
                                    .changed()
                                {
                                    edited = true;
                                }
                            });
                        });
                    ui.separator();

                    if inline_editable {
                        ui.column().fill().min_w(0).p(8).children(|ui| {
                            let resp = ui
                                .textarea(&mut rep.raw_editor)
                                .unframed()
                                .mono()
                                .no_wrap()
                                .w_fill()
                                .h_fill()
                                .aria_label("Repeater 请求报文")
                                .response();
                            if resp.changed() {
                                edited = true;
                            }
                            let sel = textarea_selection_text(ui, &resp, &rep.raw_editor);
                            let raw_copy = rep.raw_editor.clone();
                            ui.context_menu(&resp).children(|ui| {
                                if let Some(s) = sel.as_ref() {
                                    if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                                        action = Some(RepeaterAction::CopyText(s.clone()));
                                    }
                                } else if ui
                                    .menu_item("复制请求报文")
                                    .icon(IconName::Copy)
                                    .clicked()
                                {
                                    action = Some(RepeaterAction::CopyText(raw_copy.clone()));
                                }
                                if let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    ActionTarget::Repeater,
                                    &repeater_plugin_actions,
                                    sel.is_some(),
                                    true,
                                ) {
                                    action = Some(RepeaterAction::RunPluginAction {
                                        target: ActionTarget::Repeater,
                                        selection: sel.clone(),
                                        inv,
                                    });
                                }
                            });
                        });
                    } else {
                        ui.column().fill().min_w(0).p(8).gap(6).children(|ui| {
                            let alert_title = match &rep.body {
                                floatsuite_core::http_wire::RequestBody::RawBytes(_) => {
                                    "不可变二进制 Body"
                                }
                                floatsuite_core::http_wire::RequestBody::Utf8(_) => {
                                    "不可变超大 Body"
                                }
                            };
                            let notice = rep
                                .body_preview_notice
                                .as_deref()
                                .unwrap_or("不可变原始 Body — 仅允许编辑请求头");
                            ui.alert(format_args!("{notice}")).title(alert_title).warning();
                            ui.text("请求头（可编辑）").text_size(11.5).muted();
                            let resp = ui
                                .textarea(&mut rep.head_text)
                                .unframed()
                                .mono()
                                .no_wrap()
                                .w_fill()
                                .h_fill()
                                .aria_label("Repeater 请求头")
                                .response();
                            if resp.changed() {
                                edited = true;
                            }
                            let sel = textarea_selection_text(ui, &resp, &rep.head_text);
                            let head_copy = rep.head_text.clone();
                            ui.context_menu(&resp).children(|ui| {
                                if let Some(s) = sel.as_ref() {
                                    if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                                        action = Some(RepeaterAction::CopyText(s.clone()));
                                    }
                                } else if ui.menu_item("复制请求头").icon(IconName::Copy).clicked()
                                {
                                    action = Some(RepeaterAction::CopyText(head_copy.clone()));
                                }
                                if let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    ActionTarget::Repeater,
                                    &repeater_plugin_actions,
                                    sel.is_some(),
                                    true,
                                ) {
                                    action = Some(RepeaterAction::RunPluginAction {
                                        target: ActionTarget::Repeater,
                                        selection: sel.clone(),
                                        inv,
                                    });
                                }
                            });
                            ui.separator();
                            ui.text("原始 Body 预览（只读）").text_size(11.5).muted();
                            ui.textarea(&mut rep.body_preview_text)
                                .unframed()
                                .mono()
                                .no_wrap()
                                .read_only()
                                .w_fill()
                                .h(140)
                                .aria_label("Repeater 只读原始 Body 预览");
                        });
                    }
                });
            })
            .second(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(32)
                        .px(10)
                        .gap(6)
                        .items_center()
                        .overflow_hidden()
                        .bg(pane_hdr_bg)
                        .children(|ui| {
                            ui.text("Response").text_size(12.0);
                            if let Some((status_code, duration_ms, response_len, _)) = active_meta
                                && status_code > 0
                            {
                                ui.badge(format_args!("{status_code}"))
                                    .tone(status_tone(status_code));
                                ui.text(format_args!(
                                    "{duration_ms}ms · {}",
                                    format_response_bytes(response_len)
                                ))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                            }
                            ui.spacer();
                            if ui
                                .segmented(&mut rep.view_mode)
                                .small()
                                .aria_label("Repeater 响应视图模式")
                                .children(|g| {
                                    g.item(PayloadViewMode::Raw, "Raw");
                                    g.item(PayloadViewMode::Pretty, "Pretty");
                                    g.item(PayloadViewMode::Headers, "Headers");
                                })
                            {
                                view_changed = true;
                            }
                        });
                    ui.separator();

                    if sending {
                        ui.column().fill().center().gap(8).children(|ui| {
                            ui.spinner();
                            ui.text("正在发送请求…").text_sm().muted();
                        });
                    } else if rep.error_is_send
                        && let Some(err) = &rep.error
                        && !parse_failed
                    {
                        ui.column().w_fill().p(12).children(|ui| {
                            ui.alert(format_args!("请求失败: {err}")).danger();
                        });
                    } else if active_meta.is_some_and(|m| m.3) {
                        ui.column().fill().min_w(0).p(8).gap(6).children(|ui| {
                            if let Some(notice) = &rep.resp_view_notice {
                                ui.alert(format_args!("{notice}"))
                                    .title("响应体安全预览")
                                    .warning();
                            }
                            let resp_box = ui
                                .textarea(&mut rep.resp_view_text)
                                .unframed()
                                .mono()
                                .no_wrap()
                                .read_only()
                                .w_fill()
                                .h_fill()
                                .aria_label("Repeater 响应报文")
                                .response();
                            let resp_sel =
                                textarea_selection_text(ui, &resp_box, &rep.resp_view_text);
                            let resp_copy = rep.resp_view_text.clone();
                            ui.context_menu(&resp_box).children(|ui| {
                                if let Some(s) = resp_sel.as_ref() {
                                    if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                                        action = Some(RepeaterAction::CopyText(s.clone()));
                                    }
                                } else if ui
                                    .menu_item("复制响应报文")
                                    .icon(IconName::Copy)
                                    .clicked()
                                {
                                    action = Some(RepeaterAction::CopyText(resp_copy.clone()));
                                }
                                if let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    ActionTarget::RepeaterResponse,
                                    &repeater_resp_plugin_actions,
                                    resp_sel.is_some(),
                                    true,
                                ) {
                                    action = Some(RepeaterAction::RunPluginAction {
                                        target: ActionTarget::RepeaterResponse,
                                        selection: resp_sel.clone(),
                                        inv,
                                    });
                                }
                            });
                        });
                    } else {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(
                                ui,
                                IconName::Send,
                                format_args!("点击「发送」或按 {send_key} 重放请求"),
                            );
                        });
                    }
                });
            });
        rep.split_size = split_w;
    });

    if target_edited && !rep.parse_failed && !rep.error_is_send && rep.validated_target().is_ok() {
        rep.error = None;
    }
    if edited && !rep.parse_failed {
        let now_dirty = rep.compute_dirty();
        rep.dirty = now_dirty;
        dirty_update = Some(now_dirty);
    }
    if view_changed {
        rep.sync_response_view();
    }
    if let Some(act) = &action {
        match act {
            RepeaterAction::StepPrev => rep.step_history(-1),
            RepeaterAction::StepNext => rep.step_history(1),
            RepeaterAction::Send
            | RepeaterAction::Cancel
            | RepeaterAction::Save
            | RepeaterAction::CopyText(_)
            | RepeaterAction::RunPluginAction { .. } => {}
        }
    }

    if let Some(dirty) = dirty_update {
        app.set_tab_dirty(tab_id, dirty);
    }
    if let Some(act) = action {
        match act {
            RepeaterAction::Send => app.send_repeater_tab(rep_id),
            RepeaterAction::Cancel => app.cancel_repeater_tab(rep_id),
            RepeaterAction::Save => {
                app.active_tab_id = Some(tab_id);
                app.save_active_tab();
            }
            RepeaterAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            RepeaterAction::RunPluginAction {
                target,
                selection,
                inv,
            } => app.trigger_repeater_plugin_action(
                tab_id,
                rep_id,
                target,
                selection,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
            RepeaterAction::StepPrev | RepeaterAction::StepNext => {}
        }
    }
}
