//! History view: filter toolbar, virtualized traffic table, context menu, and split inspector.

use std::collections::BTreeSet;
use std::time::Duration;

use cpui::{Align, IconName, TableColumn, Theme, Tone, Ui};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::state::{FloatSuiteApp, PayloadViewMode, format_history_url};
use crate::views::plugin_menu::{show_plugin_menu_items, textarea_selection_text};
use crate::views::{show_quiet_empty, status_tone, with_chrome_icons, with_toolbar_controls};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

const METHOD_OPTIONS: [(&str, &str); 8] = [
    ("ALL", "全部方法"),
    ("GET", "GET"),
    ("POST", "POST"),
    ("PUT", "PUT"),
    ("DELETE", "DELETE"),
    ("PATCH", "PATCH"),
    ("HEAD", "HEAD"),
    ("OPTIONS", "OPTIONS"),
];

const STATUS_OPTIONS: [(&str, &str); 5] = [
    ("ALL", "全部状态"),
    ("2xx", "2xx"),
    ("3xx", "3xx"),
    ("4xx", "4xx"),
    ("5xx", "5xx"),
];

enum HistoryAction {
    RefreshNow,
    ResetFilters,
    SelectRow(i64),
    SendToRepeater(i64),
    CopyCurl(i64),
    CopyUrlById(i64),
    CopySelectedUrl,
    DeleteRows(Vec<i64>),
    OpenClearDialog,
    ClearAllConfirmed,
    CopyInspectorReq,
    CopyInspectorResp,
    CopyText(String),
    RunPluginAction {
        row_id: i64,
        target: ActionTarget,
        selection: Option<String>,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
    },
}

/// Renders the History tab view.
pub fn show_history_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut action: Option<HistoryAction> = None;
    let mut req_view_changed = false;
    let mut resp_view_changed = false;
    let history_plugin_actions = app.plugin_actions_for_target(ActionTarget::History);
    let history_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryRequest);
    let history_resp_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryResponse);

    // Fire debounced search query once its virtual deadline elapses.
    if let Some(due) = app.history.search_due_at {
        let now = ui.elapsed();
        if now >= due {
            app.history.search_due_at = None;
            action = Some(HistoryAction::RefreshNow);
        } else {
            ui.request_repaint_after(due - now);
        }
    }

    let columns = [
        TableColumn::new("#").w(54).align(Align::End),
        TableColumn::new("Host").w(180),
        TableColumn::new("Method").w(76),
        TableColumn::new("Path").w_fill(),
        TableColumn::new("Status").w(68).align(Align::End),
        TableColumn::new("Length").w(82).align(Align::End),
        TableColumn::new("MIME").w(130),
        TableColumn::new("Time").w(74).align(Align::End),
    ];

    ui.column().fill().bg(t.background).children(|ui| {
        // Slim Winc-style filter toolbar on pure card background
        ui.flow()
            .w_fill()
            .px(10)
            .py(6)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                let search = ui
                    .text_input(&mut app.history.filter.search)
                    .placeholder("搜索 Host / Path / Method / 状态码...")
                    .icon(IconName::Search)
                    .small()
                    .w(220)
                    .aria_label("搜索历史")
                    .response();
                if search.submitted() {
                    app.history.search_due_at = None;
                    action = Some(HistoryAction::RefreshNow);
                } else if search.changed() {
                    app.history.search_due_at = Some(ui.elapsed() + SEARCH_DEBOUNCE);
                    ui.request_repaint_after(SEARCH_DEBOUNCE);
                }

                with_toolbar_controls(ui, |ui| {
                    if ui
                        .checkbox(&mut app.history.filter.search_payload, "搜索报文内容")
                        .changed()
                    {
                        action = Some(HistoryAction::RefreshNow);
                    }
                });

                let mut method_val = app.history.method_filter.as_str();
                if ui
                    .select(&mut method_val, &METHOD_OPTIONS)
                    .small()
                    .w(104)
                    .aria_label("Method 筛选")
                    .changed()
                {
                    app.history.method_filter = method_val.to_owned();
                    action = Some(HistoryAction::RefreshNow);
                }

                let mut status_val = app.history.status_filter.as_str();
                if ui
                    .select(&mut status_val, &STATUS_OPTIONS)
                    .small()
                    .w(100)
                    .aria_label("Status 筛选")
                    .changed()
                {
                    app.history.status_filter = status_val.to_owned();
                    action = Some(HistoryAction::RefreshNow);
                }

                with_toolbar_controls(ui, |ui| {
                    if ui
                        .checkbox(&mut app.history.filter.hide_static, "隐藏静态资源")
                        .changed()
                    {
                        action = Some(HistoryAction::RefreshNow);
                    }
                });

                ui.spacer();

                if app.history.rows.len() != app.history.total_count {
                    ui.text(format_args!(
                        "显示 {} / {} 条",
                        app.history.rows.len(),
                        app.history.total_count
                    ))
                    .text_sm()
                    .muted()
                    .tabular_nums(true);
                }

                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("清空历史")
                        .icon(IconName::Trash)
                        .small()
                        .ghost()
                        .disabled(app.history.total_count == 0 && app.history.rows.is_empty())
                        .clicked()
                    {
                        action = Some(HistoryAction::OpenClearDialog);
                    }
                });
            });

        ui.separator();

        if let Some(err) = &app.history.last_error {
            ui.row().w_fill().px(12).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        // Split pane: virtualized table on top, dual Request/Response inspector below
        let mut split_h = app.history.split_size;
        ui.resizable(&mut split_h)
            .vertical()
            .size_second()
            .min(150)
            .max(520)
            .min_rest(140)
            .first(|ui| {
                let row_count = app.history.rows.len();
                if row_count == 0 {
                    ui.column()
                        .fill()
                        .center()
                        .bg(t.background)
                        .gap(10)
                        .p(16)
                        .children(|ui| {
                            if app.history.total_count == 0 {
                                show_quiet_empty(
                                    ui,
                                    IconName::History,
                                    "暂无抓包记录，启动 Proxy 捕获流量后将显示在这里",
                                );
                            } else {
                                show_quiet_empty(ui, IconName::Search, "暂无匹配的抓包记录");
                                if ui.button("重置筛选").small().outline().clicked() {
                                    action = Some(HistoryAction::ResetFilters);
                                }
                            }
                        });
                } else {
                    let mut selected_row = app
                        .history
                        .selected_id
                        .and_then(|id| app.history.rows.iter().position(|r| r.id == id));
                    let mut selected_rows: BTreeSet<usize> = app
                        .history
                        .rows
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| app.history.selected_ids.contains(&r.id))
                        .map(|(idx, _)| idx)
                        .collect();
                    let selected_ids_snapshot = app.history.selected_ids.clone();

                    let rows_ref = &app.history.rows;
                    let table_resp = ui
                        .table(&columns, row_count)
                        .row_height(26)
                        .h_fill()
                        .selected(&mut selected_row)
                        .selection(&mut selected_rows)
                        .show(|row, i| {
                            let item = &rows_ref[i];
                            let row_id = item.id;
                            let resp = row.response();
                            row.text(format_args!("{}", item.id)).tabular_nums(true).muted();
                            row.text(format_args!("{}", item.host)).truncate();
                            row.text(format_args!("{}", item.method)).mono();
                            row.cell(|ui| {
                                ui.row().w_fill().gap(4).items_center().children(|ui| {
                                    ui.text(format_args!("{}", item.path)).mono().truncate();
                                    for tag in &item.tags {
                                        ui.badge(format_args!("{tag}")).tone(Tone::Warning);
                                    }
                                });
                                render_row_context_menu(
                                    ui,
                                    &resp,
                                    row_id,
                                    &selected_ids_snapshot,
                                    &history_plugin_actions,
                                    &mut action,
                                );
                            });
                            row.text(format_args!("{}", item.status_code))
                                .tabular_nums(true)
                                .text_color(status_color(item.status_code, &t));
                            row.text(format_args!("{}", item.response_len))
                                .tabular_nums(true)
                                .muted();
                            row.text(format_args!("{}", item.mime_type)).truncate().muted();
                            row.text(format_args!("{}ms", item.duration_ms))
                                .tabular_nums(true)
                                .muted();
                        });

                    if table_resp.changed() {
                        app.history.selected_ids = selected_rows
                            .iter()
                            .filter_map(|&idx| app.history.rows.get(idx).map(|r| r.id))
                            .collect();
                        if let Some(idx) = selected_row
                            && let Some(summary) = app.history.rows.get(idx)
                        {
                            action = Some(HistoryAction::SelectRow(summary.id));
                        }
                    }
                }
            })
            .second(|ui| {
                show_inspector(
                    app,
                    ui,
                    &history_req_plugin_actions,
                    &history_resp_plugin_actions,
                    &mut action,
                    &mut req_view_changed,
                    &mut resp_view_changed,
                );
            });
        app.history.split_size = split_h;
    });

    // Clear history confirmation modal
    let confirmed_clear = ui
        .alert_dialog("clear_history", "清空历史记录？")
        .description("此操作将永久删除当前工作区中的所有抓包记录，且无法撤销。")
        .cancel("取消")
        .confirm("确认清空")
        .danger()
        .confirmed();
    if confirmed_clear {
        action = Some(HistoryAction::ClearAllConfirmed);
    }

    if req_view_changed || resp_view_changed {
        app.sync_history_inspector();
    }

    if let Some(act) = action {
        match act {
            HistoryAction::RefreshNow => app.refresh_history_query(),
            HistoryAction::ResetFilters => app.reset_history_filters(),
            HistoryAction::SelectRow(id) => app.select_history_row(id),
            HistoryAction::SendToRepeater(id) => app.send_history_to_repeater(id),
            HistoryAction::CopyCurl(id) => app.copy_history_curl(id, ui),
            HistoryAction::CopyUrlById(id) => {
                if let Some(summary) = app.history.rows.iter().find(|r| r.id == id) {
                    let url = format_history_url(summary);
                    app.clipboard.write_text(ui, &url);
                    app.status_message = Some("已复制 URL".to_owned());
                }
            }
            HistoryAction::CopySelectedUrl => {
                if !app.history.selected_url_display.is_empty() {
                    app.clipboard
                        .write_text(ui, &app.history.selected_url_display);
                    app.status_message = Some("已复制 URL".to_owned());
                }
            }
            HistoryAction::DeleteRows(ids) => app.delete_history_rows(&ids),
            HistoryAction::OpenClearDialog => ui.open_dialog("clear_history"),
            HistoryAction::ClearAllConfirmed => app.clear_all_history(),
            HistoryAction::CopyInspectorReq => {
                app.clipboard
                    .write_text(ui, &app.history.req_inspector_text);
                app.status_message = Some("已复制 Request 报文".to_owned());
            }
            HistoryAction::CopyInspectorResp => {
                app.clipboard
                    .write_text(ui, &app.history.resp_inspector_text);
                app.status_message = Some("已复制 Response 报文".to_owned());
            }
            HistoryAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            HistoryAction::RunPluginAction {
                row_id,
                target,
                selection,
                plugin_id,
                plugin_name,
                action_id,
                action_title,
            } => {
                app.trigger_history_plugin_action(
                    row_id,
                    target,
                    selection,
                    plugin_id,
                    plugin_name,
                    action_id,
                    action_title,
                );
            }
        }
    }
}

fn render_row_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    row_id: i64,
    selected_ids: &BTreeSet<i64>,
    plugin_actions: &[ResolvedPluginMenuAction],
    action: &mut Option<HistoryAction>,
) {
    let delete_targets: Vec<i64> = if selected_ids.len() > 1 && selected_ids.contains(&row_id) {
        selected_ids.iter().copied().collect()
    } else {
        vec![row_id]
    };
    let delete_label = if delete_targets.len() > 1 {
        format!("删除 ({} 条)", delete_targets.len())
    } else {
        "删除".to_owned()
    };
    ui.context_menu(resp).children(|ui| {
        if ui
            .menu_item("发送到 Repeater")
            .icon(IconName::Send)
            .clicked()
        {
            *action = Some(HistoryAction::SendToRepeater(row_id));
        }
        if ui
            .menu_item("复制为 curl")
            .icon(IconName::Copy)
            .clicked()
        {
            *action = Some(HistoryAction::CopyCurl(row_id));
        }
        if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
            *action = Some(HistoryAction::CopyUrlById(row_id));
        }
        if let Some(inv) = show_plugin_menu_items(ui, ActionTarget::History, plugin_actions, false, true)
        {
            *action = Some(HistoryAction::RunPluginAction {
                row_id,
                target: ActionTarget::History,
                selection: None,
                plugin_id: inv.plugin_id,
                plugin_name: inv.plugin_name,
                action_id: inv.action_id,
                action_title: inv.action_title,
            });
        }
        ui.menu_separator();
        if ui
            .menu_item(delete_label)
            .icon(IconName::Trash)
            .danger()
            .clicked()
        {
            *action = Some(HistoryAction::DeleteRows(delete_targets));
        }
    });
}

fn show_inspector(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    req_plugin_actions: &[ResolvedPluginMenuAction],
    resp_plugin_actions: &[ResolvedPluginMenuAction],
    action: &mut Option<HistoryAction>,
    req_view_changed: &mut bool,
    resp_view_changed: &mut bool,
) {
    let t = ui.theme();
    let Some(detail) = app.history.selected_detail.as_ref() else {
        ui.column().fill().center().bg(t.background).children(|ui| {
            if app.history.selected_id.is_some() {
                ui.text("正在加载报文...").text_sm().muted();
            } else {
                show_quiet_empty(
                    ui,
                    IconName::FileText,
                    "选择一条流量记录以检视 Request / Response",
                );
            }
        });
        return;
    };

    let selected_id = detail.summary.id;
    let status_code = detail.summary.status_code;
    let duration_ms = detail.summary.duration_ms;
    let tags = detail.summary.tags.clone();
    let note = detail.summary.note.clone();
    let req_bytes = detail.request_raw.len();
    let resp_bytes = detail.response_raw.len();

    ui.column().fill().bg(t.surface).children(|ui| {
        // Inspector top action bar (quiet Winc surface strip)
        ui.row()
            .w_fill()
            .h(32)
            .px(10)
            .gap(6)
            .items_center()
            .bg(t.surface)
            .children(|ui| {
                ui.text(format_args!("#{selected_id}"))
                    .text_size(11.5)
                    .muted()
                    .tabular_nums(true);
                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                    let method = app
                        .history
                        .selected_detail
                        .as_ref()
                        .map(|d| d.summary.method.as_str())
                        .unwrap_or("");
                    let url = app.history.selected_url_display.as_str();
                    ui.text(format_args!("{method} {url}"))
                        .text_sm()
                        .mono()
                        .truncate();
                });
                ui.badge(format_args!("{status_code}"))
                    .tone(status_tone(status_code));
                ui.text(format_args!("{duration_ms}ms"))
                    .text_size(11.5)
                    .muted()
                    .tabular_nums(true);
                if ui
                    .button("发送到 Repeater")
                    .icon(IconName::Send)
                    .small()
                    .outline()
                    .clicked()
                {
                    *action = Some(HistoryAction::SendToRepeater(selected_id));
                }
                if ui
                    .button("复制为 curl")
                    .icon(IconName::Copy)
                    .small()
                    .ghost()
                    .clicked()
                {
                    *action = Some(HistoryAction::CopyCurl(selected_id));
                }
                if ui
                    .button("复制 URL")
                    .small()
                    .ghost()
                    .clicked()
                {
                    *action = Some(HistoryAction::CopySelectedUrl);
                }
                if ui
                    .button("删除")
                    .icon(IconName::Trash)
                    .small()
                    .ghost()
                    .clicked()
                {
                    *action = Some(HistoryAction::DeleteRows(vec![selected_id]));
                }
            });

        ui.separator();

        if !tags.is_empty() || !note.is_empty() {
            ui.row()
                .w_fill()
                .px(10)
                .py(4)
                .gap(6)
                .items_center()
                .bg(t.surface)
                .children(|ui| {
                    for tag in &tags {
                        ui.badge(format_args!("{tag}")).tone(Tone::Warning);
                    }
                    if !note.is_empty() {
                        ui.text(format_args!("{note}")).text_size(11.5).muted().truncate();
                    }
                });
            ui.separator();
        }

        // Dual side-by-side Request / Response editors
        ui.row().w_fill().h_fill().gap(1).bg(t.border).children(|ui| {
            // Left: Request
            ui.column().w_fill().h_fill().bg(t.background).p(8).gap(6).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("Request").text_sm();
                    ui.text(format_args!("{req_bytes} B"))
                        .text_sm()
                        .muted()
                        .tabular_nums(true);
                    ui.spacer();
                    if ui
                        .segmented(&mut app.history.req_view)
                        .small()
                        .aria_label("Request 视图模式")
                        .children(|g| {
                            g.item(PayloadViewMode::Raw, "Raw");
                            g.item(PayloadViewMode::Pretty, "Pretty");
                        })
                    {
                        *req_view_changed = true;
                    }
                    if ui
                        .button("复制")
                        .icon(IconName::Copy)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("复制 Request")
                        .tooltip("复制 Request")
                        .clicked()
                    {
                        *action = Some(HistoryAction::CopyInspectorReq);
                    }
                });
                if let Some(notice) = &app.history.req_inspector_notice {
                    ui.alert(format_args!("{notice}")).warning();
                }
                let req_resp = ui
                    .textarea(&mut app.history.req_inspector_text)
                    .mono()
                    .no_wrap()
                    .read_only()
                    .w_fill()
                    .h_fill()
                    .aria_label("Request 报文")
                    .response();
                let req_sel =
                    textarea_selection_text(ui, &req_resp, &app.history.req_inspector_text);
                ui.context_menu(&req_resp).children(|ui| {
                    if let Some(sel) = req_sel.as_ref() {
                        if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                            *action = Some(HistoryAction::CopyText(sel.clone()));
                        }
                    } else if ui.menu_item("复制 Request").icon(IconName::Copy).clicked() {
                        *action = Some(HistoryAction::CopyInspectorReq);
                    }
                    if let Some(inv) = show_plugin_menu_items(
                        ui,
                        ActionTarget::HistoryRequest,
                        req_plugin_actions,
                        req_sel.is_some(),
                        true,
                    ) {
                        *action = Some(HistoryAction::RunPluginAction {
                            row_id: selected_id,
                            target: ActionTarget::HistoryRequest,
                            selection: req_sel.clone(),
                            plugin_id: inv.plugin_id,
                            plugin_name: inv.plugin_name,
                            action_id: inv.action_id,
                            action_title: inv.action_title,
                        });
                    }
                });
            });

            // Right: Response
            ui.column().w_fill().h_fill().bg(t.background).p(8).gap(6).children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text("Response").text_sm();
                    ui.text(format_args!("{resp_bytes} B"))
                        .text_sm()
                        .muted()
                        .tabular_nums(true);
                    ui.spacer();
                    if ui
                        .segmented(&mut app.history.resp_view)
                        .small()
                        .aria_label("Response 视图模式")
                        .children(|g| {
                            g.item(PayloadViewMode::Raw, "Raw");
                            g.item(PayloadViewMode::Pretty, "Pretty");
                        })
                    {
                        *resp_view_changed = true;
                    }
                    if ui
                        .button("复制")
                        .icon(IconName::Copy)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("复制 Response")
                        .tooltip("复制 Response")
                        .clicked()
                    {
                        *action = Some(HistoryAction::CopyInspectorResp);
                    }
                });
                if let Some(notice) = &app.history.resp_inspector_notice {
                    ui.alert(format_args!("{notice}")).warning();
                }
                let resp_resp = ui
                    .textarea(&mut app.history.resp_inspector_text)
                    .mono()
                    .no_wrap()
                    .read_only()
                    .w_fill()
                    .h_fill()
                    .aria_label("Response 报文")
                    .response();
                let resp_sel =
                    textarea_selection_text(ui, &resp_resp, &app.history.resp_inspector_text);
                ui.context_menu(&resp_resp).children(|ui| {
                    if let Some(sel) = resp_sel.as_ref() {
                        if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                            *action = Some(HistoryAction::CopyText(sel.clone()));
                        }
                    } else if ui.menu_item("复制 Response").icon(IconName::Copy).clicked() {
                        *action = Some(HistoryAction::CopyInspectorResp);
                    }
                    if let Some(inv) = show_plugin_menu_items(
                        ui,
                        ActionTarget::HistoryResponse,
                        resp_plugin_actions,
                        resp_sel.is_some(),
                        true,
                    ) {
                        *action = Some(HistoryAction::RunPluginAction {
                            row_id: selected_id,
                            target: ActionTarget::HistoryResponse,
                            selection: resp_sel.clone(),
                            plugin_id: inv.plugin_id,
                            plugin_name: inv.plugin_name,
                            action_id: inv.action_id,
                            action_title: inv.action_title,
                        });
                    }
                });
            });
        });
    });
}

fn status_color(code: u16, t: &Theme) -> cpui::Color {
    if (200..300).contains(&code) {
        t.success
    } else if (300..400).contains(&code) {
        t.accent
    } else if (400..500).contains(&code) {
        t.warning
    } else if code >= 500 {
        t.danger
    } else {
        t.muted_foreground
    }
}
