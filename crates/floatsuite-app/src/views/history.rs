//! History view: filter toolbar, virtualized traffic table, context menu, and split inspector.

use std::collections::BTreeSet;
use std::time::Duration;

use cpui::{Align, IconName, TableColumn, Theme, Tone, Ui};
use floatsuite_core::storage::HistorySummary;
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::state::{
    FloatSuiteApp, HistoryMode, PayloadViewMode, TimeHmsMs, WsDirectionFilter, WsFramePayloadMode,
    format_history_url,
};
use crate::views::file_editor::{
    AiContextAction, show_ai_context_submenu, show_http_pane_canvas_with_menu,
};
use crate::views::plugin_menu::show_plugin_menu_items;
use crate::views::proxy::{DownstreamMenuSnapshot, show_downstream_forward_menu};
use crate::views::response_render::{
    RenderContextMenu, RenderViewAction, RenderViewConfig, show_rendered_response,
};
use crate::views::sse_view::{SseStreamStatus, SseViewAction, show_sse_inspector};
use crate::views::{
    responsive_split_bounds, show_quiet_empty, status_tone, with_chrome_icons,
    with_toolbar_controls,
};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);
const NOTE_SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

type HistoryRowsFingerprint = (usize, usize, Option<i64>, Option<i64>, Option<i64>);
type HistorySelectedIdsFingerprint = (usize, Option<i64>, Option<i64>, u64);

#[derive(Default)]
struct HistorySelectedRowsCache {
    valid: bool,
    rows_fp: HistoryRowsFingerprint,
    sel_fp: HistorySelectedIdsFingerprint,
    selected_rows: BTreeSet<usize>,
}

fn history_rows_fingerprint(rows: &[HistorySummary]) -> HistoryRowsFingerprint {
    let len = rows.len();
    (
        rows.as_ptr() as usize,
        len,
        rows.first().map(|r| r.id),
        rows.get(len / 2).map(|r| r.id),
        rows.last().map(|r| r.id),
    )
}

fn history_selected_ids_fingerprint(
    selected_ids: &BTreeSet<i64>,
) -> HistorySelectedIdsFingerprint {
    let len = selected_ids.len();
    let first = selected_ids.first().copied();
    let last = selected_ids.last().copied();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (len as u64);
    let mix = |acc: &mut u64, v: i64| {
        *acc ^= v as u64;
        *acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
    };
    if len <= 64 {
        for &id in selected_ids {
            mix(&mut h, id);
        }
    } else {
        for &id in selected_ids.iter().take(4) {
            mix(&mut h, id);
        }
        for &id in selected_ids.iter().rev().take(4) {
            mix(&mut h, id);
        }
    }
    (len, first, last, h)
}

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
    SendToBrowserConsole(i64),
    ForwardToDownstream(i64, Option<String>),
    CaptureToSite(Vec<i64>),
    CopyCurl(i64),
    CopyUrlById(i64),
    DeleteRows(Vec<i64>),
    OpenClearDialog,
    ClearAllConfirmed,
    CopyInspectorReq,
    CopyInspectorResp,
    CopyText(String, std::borrow::Cow<'static, str>),
    OpenInBrowser,
    ToggleExternalResources(bool),
    AiAction {
        row_id: i64,
        ai: AiContextAction,
    },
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
    let mut search_due_fired = false;
    let mut req_view_changed = false;
    let mut resp_view_changed = false;
    let history_plugin_actions = app.plugin_actions_for_target(ActionTarget::History);
    let history_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryRequest);
    let history_resp_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryResponse);
    let downstream_menu = app.proxy.downstream_menu_snapshot();

    // Fire debounced search query once its virtual deadline elapses (tracked in its own flag so
    // a row/button click on the same frame never drops the pending search).
    if let Some(due) = app.history.search_due_at {
        let now = ui.elapsed();
        if now >= due {
            app.history.search_due_at = None;
            search_due_fired = true;
        } else {
            ui.request_repaint_after(due - now);
        }
    }

    // Flush debounced inline History note edits to SQLite once the quiet window elapses.
    if let Some((_, _, due)) = app.history.pending_note_save {
        let now = ui.elapsed();
        if now >= due {
            app.flush_pending_history_note(false);
        } else {
            ui.request_repaint_after(due - now);
        }
    }

    let columns = [
        TableColumn::new("#").w(54).align(Align::End).resizable(),
        TableColumn::new("Host:Port").w(200).resizable(),
        TableColumn::new("Method").w(76).resizable(),
        TableColumn::new("Path").w_fill().resizable(),
        TableColumn::new("Status").w(68).align(Align::End).resizable(),
        TableColumn::new("Length").w(82).align(Align::End).resizable(),
        TableColumn::new("MIME").w(130).resizable(),
        TableColumn::new("Time").w(74).align(Align::End).resizable(),
        TableColumn::new("Note").w(160).resizable(),
    ];

    let ws_count = app.history.ws_total_count;
    if app.history.mode == HistoryMode::WebSocket {
        show_ws_history_view(app, ws_count, ui);
        return;
    }

    let mut switched_to_ws = false;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc-style filter toolbar on pure card background
        let filter_bar_w = ui.available_width();
        ui.flow()
            .w_fill()
            .px(10)
            .py(6)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                with_toolbar_controls(ui, |ui| {
                    ui.row().gap(2).items_center().children(|ui| {
                        if ui
                            .button("HTTP")
                            .small()
                            .outline()
                            .aria_label("切换到 HTTP 历史")
                            .clicked()
                        {
                            app.history.mode = HistoryMode::Http;
                        }
                        let ws_clicked = if ws_count > 0 {
                            ui.button(format_args!("WebSocket ({ws_count})"))
                                .small()
                                .ghost()
                                .aria_label("切换到 WebSocket 历史")
                                .clicked()
                        } else {
                            ui.button("WebSocket")
                                .small()
                                .ghost()
                                .aria_label("切换到 WebSocket 历史")
                                .clicked()
                        };
                        if ws_clicked {
                            app.history.mode = HistoryMode::WebSocket;
                            switched_to_ws = true;
                        }
                    });
                });

                let search = ui
                    .text_input(&mut app.history.filter.search)
                    .placeholder("搜索 Host:Port / Path / 状态码 / 备注...")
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

                let spacer_thresh = if app.history.rows.len() != app.history.total_count {
                    940.0
                } else {
                    880.0
                };
                if filter_bar_w >= spacer_thresh {
                    ui.spacer();
                }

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
                        .and_then(|id| app.history.row_index_for_id(id));
                    let rows_fp = history_rows_fingerprint(&app.history.rows);
                    let mut sel_fp = history_selected_ids_fingerprint(&app.history.selected_ids);
                    let mut selected_rows = ui.local_mut(
                        "history_selected_rows_cache",
                        HistorySelectedRowsCache::default,
                        |cache| {
                            let hit =
                                cache.valid && cache.rows_fp == rows_fp && cache.sel_fp == sel_fp;
                            cache.valid = false;
                            let mut set = std::mem::take(&mut cache.selected_rows);
                            if !hit {
                                set.clear();
                                set.extend(
                                    app.history
                                        .selected_ids
                                        .iter()
                                        .filter_map(|&id| app.history.row_index_for_id(id)),
                                );
                            }
                            set
                        },
                    );
                    let selected_ids_ref = &app.history.selected_ids;

                    let rows_ref = &app.history.rows;
                    let col_widths = &mut app.history.table_column_widths;
                    let mut row_menu_open = false;
                    let table_resp = ui
                        .table(&columns, row_count)
                        .row_height(26)
                        .h_fill()
                        .column_widths(col_widths)
                        .selected(&mut selected_row)
                        .selection(&mut selected_rows)
                        .show(|row, i| {
                            let item = &rows_ref[i];
                            let row_id = item.id;
                            let resp = row.response();
                            row.text(format_args!("{}", item.id)).tabular_nums(true).muted();
                            row.text(HostPortDisplay(&item.host, item.port))
                                .mono()
                                .truncate();
                            row.text(format_args!("{}", item.method)).mono();
                            row.cell(|ui| {
                                ui.row()
                                    .w_fill()
                                    .h_fill()
                                    .min_w(0)
                                    .overflow_hidden()
                                    .gap(4)
                                    .items_center()
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .h_fill()
                                            .min_w(0)
                                            .items_center()
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(format_args!("{}", item.path))
                                                    .mono()
                                                    .truncate();
                                            });
                                        for tag in &item.tags {
                                            ui.badge(format_args!("{tag}")).tone(Tone::Warning);
                                        }
                                    });
                                render_row_context_menu(
                                    ui,
                                    &resp,
                                    row_id,
                                    selected_ids_ref,
                                    &history_plugin_actions,
                                    &downstream_menu,
                                    &mut action,
                                    &mut row_menu_open,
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
                            row.cell(|ui| {
                                if !item.note.is_empty() {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(item.note.as_str())
                                                .text_size(11.5)
                                                .muted()
                                                .truncate()
                                                .tooltip(item.note.as_str());
                                        });
                                }
                            });
                        });
                    if row_menu_open {
                        app.preview_webview_obscured = true;
                    }

                    if table_resp.changed() {
                        app.history.selected_ids = selected_rows
                            .iter()
                            .filter_map(|&idx| app.history.rows.get(idx).map(|r| r.id))
                            .collect();
                        sel_fp = history_selected_ids_fingerprint(&app.history.selected_ids);
                        if let Some(idx) = selected_row
                            && let Some(summary) = app.history.rows.get(idx)
                        {
                            action = Some(HistoryAction::SelectRow(summary.id));
                        }
                    }
                    ui.local_mut(
                        "history_selected_rows_cache",
                        HistorySelectedRowsCache::default,
                        |cache| {
                            cache.rows_fp = rows_fp;
                            cache.sel_fp = sel_fp;
                            cache.selected_rows = selected_rows;
                            cache.valid = true;
                        },
                    );
                }
            })
            .second(|ui| {
                show_inspector(
                    app,
                    ui,
                    &history_req_plugin_actions,
                    &history_resp_plugin_actions,
                    &downstream_menu,
                    &mut action,
                    &mut req_view_changed,
                    &mut resp_view_changed,
                );
            });
        app.history.split_size = split_h;
    });

    // Clear history confirmation modal
    if ui.is_dialog_open("clear_history") {
        app.preview_webview_obscured = true;
    }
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

    if switched_to_ws {
        app.refresh_ws_history();
        return;
    }

    if req_view_changed || resp_view_changed {
        app.sync_history_inspector();
    }

    if search_due_fired
        && !matches!(
            action,
            Some(HistoryAction::RefreshNow | HistoryAction::ResetFilters)
        )
    {
        app.refresh_history_query();
    }

    if let Some(act) = action {
        match act {
            HistoryAction::RefreshNow => app.refresh_history_query(),
            HistoryAction::ResetFilters => app.reset_history_filters(),
            HistoryAction::SelectRow(id) => app.select_history_row(id),
            HistoryAction::SendToRepeater(id) => app.send_history_to_repeater(id),
            HistoryAction::SendToBrowserConsole(id) => app.send_history_to_browser_console(id),
            HistoryAction::ForwardToDownstream(id, ds) => {
                app.forward_history_item_to_downstream(id, ds.as_deref());
            }
            HistoryAction::CaptureToSite(ids) => app.capture_history_ids_to_site(ids),
            HistoryAction::CopyCurl(id) => app.copy_history_curl(id, ui),
            HistoryAction::CopyUrlById(id) => {
                if let Some(summary) = app.history.rows.iter().find(|r| r.id == id) {
                    let url = format_history_url(summary);
                    app.clipboard.write_text(ui, &url);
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
                let text = app.history_response_copy_text();
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制 Response 报文".to_owned());
            }
            HistoryAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.into_owned());
            }
            HistoryAction::OpenInBrowser => {
                app.open_history_response_in_browser();
            }
            HistoryAction::ToggleExternalResources(allow) => {
                app.preview_allow_external = allow;
            }
            HistoryAction::AiAction { row_id, ai } => {
                app.trigger_history_ai_action(row_id, ai);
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

fn render_history_packet_actions(
    ui: &mut Ui<'_>,
    row_id: i64,
    capture_targets: &[i64],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<HistoryAction>,
) {
    if ui
        .menu_item("保存为 Request")
        .icon(IconName::Send)
        .clicked()
    {
        *action = Some(HistoryAction::SendToRepeater(row_id));
    }
    if ui
        .menu_item("发送到 console.browser")
        .icon(IconName::FileCode)
        .clicked()
    {
        *action = Some(HistoryAction::SendToBrowserConsole(row_id));
    }
    if let Some(ds) = show_downstream_forward_menu(ui, downstreams) {
        *action = Some(HistoryAction::ForwardToDownstream(row_id, ds));
    }
    let site_clicked = if capture_targets.len() > 1 {
        ui.menu_item(format_args!("收录到 Site ({} 条)", capture_targets.len()))
            .icon(IconName::Globe)
            .clicked()
    } else {
        ui.menu_item("收录到 Site").icon(IconName::Globe).clicked()
    };
    if site_clicked {
        *action = Some(HistoryAction::CaptureToSite(capture_targets.to_vec()));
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
}

#[allow(clippy::too_many_arguments)]
fn render_row_context_menu(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    row_id: i64,
    selected_ids: &BTreeSet<i64>,
    plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<HistoryAction>,
    menu_open: &mut bool,
) {
    ui.context_menu(resp).children(|ui| {
        *menu_open = true;
        let delete_targets: Vec<i64> = if selected_ids.len() > 1 && selected_ids.contains(&row_id) {
            selected_ids.iter().copied().collect()
        } else {
            vec![row_id]
        };
        render_history_packet_actions(ui, row_id, &delete_targets, downstreams, action);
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
        if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
            *action = Some(HistoryAction::AiAction { row_id, ai });
        }
        ui.menu_separator();
        let delete_clicked = if delete_targets.len() > 1 {
            ui.menu_item(format_args!("删除 ({} 条)", delete_targets.len()))
                .icon(IconName::Trash)
                .danger()
                .clicked()
        } else {
            ui.menu_item("删除").icon(IconName::Trash).danger().clicked()
        };
        if delete_clicked {
            *action = Some(HistoryAction::DeleteRows(delete_targets));
        }
    });
}

/// Zero-allocation `Display` wrapper for formatting byte sizes in table/header cells.
struct ByteSizeDisplay(usize);

impl std::fmt::Display for ByteSizeDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 >= 1024 * 1024 {
            write!(f, "{:.1} MiB", self.0 as f64 / (1024.0 * 1024.0))
        } else if self.0 >= 1024 {
            write!(f, "{:.1} KiB", self.0 as f64 / 1024.0)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}

/// Zero-allocation `Display` wrapper for formatting `host:port` (bracketing IPv6 literals).
struct HostPortDisplay<'a>(&'a str, u16);

impl std::fmt::Display for HostPortDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.contains(':') && !(self.0.starts_with('[') && self.0.ends_with(']')) {
            write!(f, "[{}]:{}", self.0, self.1)
        } else {
            write!(f, "{}:{}", self.0, self.1)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_inspector(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    req_plugin_actions: &[ResolvedPluginMenuAction],
    resp_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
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
    let req_bytes = detail.request_raw.len();
    let resp_bytes = detail.response_raw.len();
    let native_webview_available = app.preview_webview.is_available(ui);
    let allow_external = app.preview_allow_external;
    let mut webview_slot = None;
    let mut note_edited_text: Option<String> = None;

    let clipboard = &app.clipboard;
    let history = &mut app.history;
    let avail_w = ui.available_width();
    let (mut split_w, min_pane, max_first) =
        responsive_split_bounds(avail_w, history.inspector_split_ratio);
    let before_w = split_w;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        let note_bar_w = ui.available_width();
        let note_w = if note_bar_w < 460.0 { 200.0 } else { 320.0 };
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(10)
            .py(4)
            .gap_x(8)
            .gap_y(4)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                ui.text("Note").text_size(11.5).muted();
                if let Some(detail_mut) = history.selected_detail.as_mut() {
                    if ui
                        .text_input(&mut detail_mut.summary.note)
                        .placeholder("添加 Note 备注…（插件可通过 floatsuite.history.setNote 读写）")
                        .small()
                        .w(note_w)
                        .aria_label("History 报文 Note 备注")
                        .changed()
                    {
                        note_edited_text = Some(detail_mut.summary.note.clone());
                    }
                    for tag in &detail_mut.summary.tags {
                        ui.badge(format_args!("{tag}")).tone(Tone::Warning);
                    }
                }
            });
        ui.separator();

        // Flush borderless proportional 50/50 split matching Repeater (`Request` left | `Response` right)
        ui.resizable(&mut split_w)
            .min(min_pane)
            .max(max_first)
            .min_rest(min_pane)
            .first(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    let req_w = ui.available_width();
                    let mut render_req_hdr = |ui: &mut Ui<'_>, use_spacer: bool| {
                        ui.text("Request").text_size(12.0);
                        if req_w >= 340.0 {
                            ui.text(ByteSizeDisplay(req_bytes))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                        }
                        if use_spacer {
                            ui.spacer();
                        }
                        with_chrome_icons(ui, |ui| {
                            let send_btn = ui
                                .button("保存为 Request")
                                .icon(IconName::Send)
                                .small()
                                .ghost()
                                .aria_label("保存为 Request")
                                .tooltip("将此请求保存为 Request");
                            let clicked = if req_w < 420.0 {
                                send_btn.icon_only().clicked()
                            } else {
                                send_btn.clicked()
                            };
                            if clicked {
                                *action = Some(HistoryAction::SendToRepeater(selected_id));
                            }
                        });
                        if ui
                            .segmented(&mut history.req_view)
                            .small()
                            .aria_label("Request 视图模式")
                            .children(|g| {
                                g.item(PayloadViewMode::Raw, "Raw");
                                g.item(PayloadViewMode::Pretty, "Pretty");
                            })
                        {
                            *req_view_changed = true;
                        }
                        with_chrome_icons(ui, |ui| {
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
                    };
                    if req_w >= 300.0 {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(32)
                            .px(10)
                            .gap(6)
                            .items_center()
                            .overflow_hidden()
                            .bg(t.background)
                            .children(|ui| render_req_hdr(ui, true));
                    } else {
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .min_h(32)
                            .px(10)
                            .py(4)
                            .gap_x(6)
                            .gap_y(4)
                            .items_center()
                            .bg(t.background)
                            .children(|ui| render_req_hdr(ui, false));
                    }
                    ui.separator();

                    if let Some(notice) = &history.req_inspector_notice {
                        ui.row().w_fill().px(10).pt(8).children(|ui| {
                            ui.alert(format_args!("{notice}")).warning();
                        });
                    }
                    let out = show_http_pane_canvas_with_menu(
                        &mut history.req_canvas,
                        &mut history.req_inspector_text,
                        "Request 报文",
                        true,
                        "复制 Request",
                        None,
                        ActionTarget::HistoryRequest,
                        req_plugin_actions,
                        clipboard,
                        ui,
                        |ui| {
                            ui.menu_separator();
                            render_history_packet_actions(
                                ui,
                                selected_id,
                                &[selected_id],
                                downstreams,
                                action,
                            );
                        },
                    );
                    if out.send_to_repeater_clicked {
                        *action = Some(HistoryAction::SendToRepeater(selected_id));
                    }
                    if let Some(ai) = out.ai_action {
                        *action = Some(HistoryAction::AiAction {
                            row_id: selected_id,
                            ai,
                        });
                    }
                    if let Some((inv, selection)) = out.plugin_action {
                        *action = Some(HistoryAction::RunPluginAction {
                            row_id: selected_id,
                            target: ActionTarget::HistoryRequest,
                            selection,
                            plugin_id: inv.plugin_id,
                            plugin_name: inv.plugin_name,
                            action_id: inv.action_id,
                            action_title: inv.action_title,
                        });
                    }
                });
            })
            .second(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    let resp_w = ui.available_width();
                    let mut render_resp_hdr = |ui: &mut Ui<'_>, use_spacer: bool| {
                        ui.text("Response").text_size(12.0);
                        if status_code > 0 {
                            ui.badge(format_args!("{status_code}"))
                                .tone(status_tone(status_code));
                            if resp_w >= 435.0 {
                                ui.text(format_args!(
                                    "{duration_ms}ms · {}",
                                    ByteSizeDisplay(resp_bytes)
                                ))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                            }
                        }
                        if use_spacer {
                            ui.spacer();
                        }
                        let show_sse_tab =
                            history.selected_response_is_sse()
                                || history.resp_view == PayloadViewMode::Sse;
                        if ui
                            .segmented(&mut history.resp_view)
                            .small()
                            .aria_label("Response 视图模式")
                            .children(|g| {
                                if show_sse_tab {
                                    g.item(PayloadViewMode::Sse, "SSE");
                                }
                                g.item(PayloadViewMode::Raw, "Raw");
                                g.item(PayloadViewMode::Pretty, "Pretty");
                                g.item(PayloadViewMode::Render, "Render");
                            })
                        {
                            *resp_view_changed = true;
                        }
                        with_chrome_icons(ui, |ui| {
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
                    };
                    if resp_w >= 300.0 {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(32)
                            .px(10)
                            .gap(6)
                            .items_center()
                            .overflow_hidden()
                            .bg(t.background)
                            .children(|ui| render_resp_hdr(ui, true));
                    } else {
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .min_h(32)
                            .px(10)
                            .py(4)
                            .gap_x(6)
                            .gap_y(4)
                            .items_center()
                            .bg(t.background)
                            .children(|ui| render_resp_hdr(ui, false));
                    }
                    ui.separator();

                    let mut render_menu_open = false;
                    if history.resp_view == PayloadViewMode::Sse {
                        if let Some(SseViewAction::CopyText(text, msg)) = show_sse_inspector(
                            0x5353_4548_u64 ^ (selected_id as u64),
                            &history.resp_sse_events,
                            SseStreamStatus::Completed,
                            false,
                            &mut history.resp_sse_ui,
                            ui,
                        ) {
                            *action = Some(HistoryAction::CopyText(
                                text,
                                std::borrow::Cow::Owned(msg),
                            ));
                        }
                    } else if history.resp_view == PayloadViewMode::Render {
                        if let Some(rendered) = history.resp_rendered.as_ref() {
                            let outcome = show_rendered_response(
                                rendered,
                                RenderViewConfig {
                                    base_url: (!history.selected_url_display.is_empty())
                                        .then_some(history.selected_url_display.as_str()),
                                    allow_external,
                                    native_webview_available,
                                    content_key_salt: 0x4849_5354_u64 ^ (selected_id as u64),
                                    context_menu: Some(RenderContextMenu {
                                        send_to_repeater_label: "保存为 Request",
                                        plugin_target: ActionTarget::HistoryResponse,
                                        plugin_actions: resp_plugin_actions,
                                    }),
                                },
                                ui,
                            );
                            webview_slot = outcome.webview_slot;
                            render_menu_open = outcome.menu_open;
                            if let Some(ev) = outcome.action {
                                match ev {
                                    RenderViewAction::OpenInBrowser => {
                                        *action = Some(HistoryAction::OpenInBrowser);
                                    }
                                    RenderViewAction::CopyText(text, msg) => {
                                        *action = Some(HistoryAction::CopyText(
                                            text,
                                            std::borrow::Cow::Borrowed(msg),
                                        ));
                                    }
                                    RenderViewAction::ToggleExternalResources(allow) => {
                                        *action =
                                            Some(HistoryAction::ToggleExternalResources(allow));
                                    }
                                    RenderViewAction::SendToRepeater => {
                                        *action = Some(HistoryAction::SendToRepeater(selected_id));
                                    }
                                    RenderViewAction::AiAction(ai) => {
                                        *action = Some(HistoryAction::AiAction {
                                            row_id: selected_id,
                                            ai,
                                        });
                                    }
                                    RenderViewAction::RunPluginAction(inv) => {
                                        *action = Some(HistoryAction::RunPluginAction {
                                            row_id: selected_id,
                                            target: ActionTarget::HistoryResponse,
                                            selection: None,
                                            plugin_id: inv.plugin_id,
                                            plugin_name: inv.plugin_name,
                                            action_id: inv.action_id,
                                            action_title: inv.action_title,
                                        });
                                    }
                                }
                            }
                        } else {
                            ui.column().fill().center().children(|ui| {
                                show_quiet_empty(ui, IconName::Eye, "正在准备渲染预览…");
                            });
                        }
                    } else {
                        if let Some(notice) = &history.resp_inspector_notice {
                            ui.row().w_fill().px(10).pt(8).children(|ui| {
                                ui.alert(format_args!("{notice}")).warning();
                            });
                        }
                        let out = show_http_pane_canvas_with_menu(
                            &mut history.resp_canvas,
                            &mut history.resp_inspector_text,
                            "Response 报文",
                            true,
                            "复制 Response",
                            None,
                            ActionTarget::HistoryResponse,
                            resp_plugin_actions,
                            clipboard,
                            ui,
                            |ui| {
                                ui.menu_separator();
                                render_history_packet_actions(
                                    ui,
                                    selected_id,
                                    &[selected_id],
                                    downstreams,
                                    action,
                                );
                            },
                        );
                        if out.send_to_repeater_clicked {
                            *action = Some(HistoryAction::SendToRepeater(selected_id));
                        }
                        if let Some(ai) = out.ai_action {
                            *action = Some(HistoryAction::AiAction {
                                row_id: selected_id,
                                ai,
                            });
                        }
                        if let Some((inv, selection)) = out.plugin_action {
                            *action = Some(HistoryAction::RunPluginAction {
                                row_id: selected_id,
                                target: ActionTarget::HistoryResponse,
                                selection,
                                plugin_id: inv.plugin_id,
                                plugin_name: inv.plugin_name,
                                action_id: inv.action_id,
                                action_title: inv.action_title,
                            });
                        }
                    }
                    if render_menu_open {
                        // Signal below after borrowing `app.history` ends.
                        webview_slot = None;
                    }
                });
            });
    });

    if let Some(new_note) = note_edited_text {
        if let Some(idx) = history.row_index_for_id(selected_id)
            && let Some(row) = history.rows.get_mut(idx)
        {
            row.note = new_note.clone();
        }
        history.pending_note_save = Some((selected_id, new_note, ui.elapsed() + NOTE_SAVE_DEBOUNCE));
        ui.request_repaint_after(NOTE_SAVE_DEBOUNCE);
    }

    if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
        history.inspector_split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
    }
    if webview_slot.is_some() {
        app.preview_webview_slot = webview_slot;
    }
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

enum WsHistoryAction {
    Refresh,
    Select(i64),
    SendToWsRepeater(i64),
    Delete(i64),
    OpenClearDialog,
    ClearAllConfirmed,
    CopyText(String, &'static str),
}

fn show_ws_history_view(app: &mut FloatSuiteApp, ws_count: usize, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut act: Option<WsHistoryAction> = None;
    let mut ws_search_due_fired = false;

    if let Some(due) = app.history.ws_search_due_at {
        let now = ui.elapsed();
        if now >= due {
            app.history.ws_search_due_at = None;
            ws_search_due_fired = true;
        } else {
            ui.request_repaint_after(due - now);
        }
    }

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .bg(t.background)
        .children(|ui| {
            // Top toolbar on pure card background (no gray bar)
            ui.flow()
                .w_fill()
                .px(10)
                .py(6)
                .gap(6)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    with_toolbar_controls(ui, |ui| {
                        ui.row().gap(2).items_center().children(|ui| {
                            if ui
                                .button("HTTP")
                                .small()
                                .ghost()
                                .aria_label("切换到 HTTP 历史")
                                .clicked()
                            {
                                app.history.mode = HistoryMode::Http;
                            }
                            let ws_clicked = if ws_count > 0 {
                                ui.button(format_args!("WebSocket ({ws_count})"))
                                    .small()
                                    .outline()
                                    .aria_label("切换到 WebSocket 历史")
                                    .clicked()
                            } else {
                                ui.button("WebSocket")
                                    .small()
                                    .outline()
                                    .aria_label("切换到 WebSocket 历史")
                                    .clicked()
                            };
                            if ws_clicked {
                                app.history.mode = HistoryMode::WebSocket;
                            }
                        });

                        let search_resp = ui
                            .text_input(&mut app.history.ws_filter.search)
                            .placeholder("搜索 WS Host / Path / 载荷…")
                            .icon(IconName::Search)
                            .small()
                            .w(210)
                            .aria_label("搜索 WebSocket 历史")
                            .response();
                        if search_resp.submitted() {
                            app.history.ws_search_due_at = None;
                            act = Some(WsHistoryAction::Refresh);
                        } else if search_resp.changed() {
                            app.history.ws_search_due_at = Some(ui.elapsed() + SEARCH_DEBOUNCE);
                            ui.request_repaint_after(SEARCH_DEBOUNCE);
                        }

                        if ui
                            .segmented(&mut app.history.ws_dir_filter)
                            .small()
                            .aria_label("WebSocket 历史方向筛选")
                            .children(|g| {
                                g.item(WsDirectionFilter::All, "全部");
                                g.item(WsDirectionFilter::ClientToServer, "↑ C→S");
                                g.item(WsDirectionFilter::ServerToClient, "↓ S→C");
                            })
                        {
                            act = Some(WsHistoryAction::Refresh);
                        }

                        ui.text(format_args!("{} 条帧", app.history.ws_rows.len()))
                            .text_size(11.5)
                            .muted()
                            .tabular_nums(true);

                        if ui
                            .button("刷新")
                            .icon(IconName::Refresh)
                            .small()
                            .ghost()
                            .clicked()
                        {
                            act = Some(WsHistoryAction::Refresh);
                        }
                        if ui
                            .button("新建 .ws")
                            .icon(IconName::Plus)
                            .small()
                            .outline()
                            .clicked()
                        {
                            app.new_ws_repeater_tab();
                        }
                        if (app.history.ws_total_count > 0 || !app.history.ws_rows.is_empty())
                            && ui
                                .button("清空 WS")
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .clicked()
                        {
                            act = Some(WsHistoryAction::OpenClearDialog);
                        }
                    });
                });
            ui.separator();

            let mut split_h = app.history.ws_split_size;
            ui.resizable(&mut split_h)
                .vertical()
                .size_second()
                .min(150)
                .max(480)
                .min_rest(140)
                .first(|ui| {
                    let row_count = app.history.ws_rows.len();
                    if row_count == 0 {
                        ui.column()
                            .fill()
                            .center()
                            .bg(t.background)
                            .gap(8)
                            .p(16)
                            .children(|ui| {
                                show_quiet_empty(
                                    ui,
                                    IconName::Globe,
                                    "暂无 WebSocket 帧历史：开启代理捕获 ws:// / wss:// 流量后将自动记录每一帧",
                                );
                            });
                        return;
                    }

                    let cols = [
                        TableColumn::new("#").w(52).align(Align::End).resizable(),
                        TableColumn::new("时间").w(108).resizable(),
                        TableColumn::new("连接").w(54).align(Align::End).resizable(),
                        TableColumn::new("方向").w(66).resizable(),
                        TableColumn::new("Host:Port").w(170).resizable(),
                        TableColumn::new("Path").w(140).resizable(),
                        TableColumn::new("类型").w(64).resizable(),
                        TableColumn::new("长度").w(68).align(Align::End).resizable(),
                        TableColumn::new("载荷预览").w_fill().resizable(),
                    ];
                    let rows_ref = &app.history.ws_rows;
                    let mut sel_row = app
                        .history
                        .ws_selected_id
                        .and_then(|id| rows_ref.iter().position(|r| r.id == id));
                    let ws_col_widths = &mut app.history.ws_table_column_widths;

                    let tbl_resp = ui
                        .table(&cols, row_count)
                        .row_height(26)
                        .column_widths(ws_col_widths)
                        .selected(&mut sel_row)
                        .h_fill()
                        .show(|row, i| {
                            let item = &rows_ref[i];
                            let row_id = item.id;
                            let resp = row.response();
                            row.text(format_args!("{}", item.id))
                                .mono()
                                .muted()
                                .tabular_nums(true);
                            row.text(TimeHmsMs(item.timestamp_ms))
                                .mono()
                                .muted()
                                .tabular_nums(true);
                            row.text(format_args!("#{}", item.connection_id))
                                .mono()
                                .muted()
                                .tabular_nums(true);
                            let (dir_lbl, dir_col) = match item.direction {
                                floatsuite_core::ws_wire::WsDirection::ClientToServer => {
                                    ("↑ C→S", t.accent)
                                }
                                floatsuite_core::ws_wire::WsDirection::ServerToClient => {
                                    ("↓ S→C", t.success)
                                }
                            };
                            row.cell(|ui| {
                                ui.text(dir_lbl)
                                    .mono()
                                    .text_size(11.5)
                                    .text_color(dir_col);
                            });
                            row.text(HostPortDisplay(&item.host, item.port))
                                .mono()
                                .truncate();
                            row.text(item.path.as_str()).mono().truncate();
                            row.text(item.opcode.label()).mono().muted();
                            row.text(format_args!("{}B", item.payload_len))
                                .mono()
                                .muted()
                                .tabular_nums(true);
                            row.cell(|ui| {
                                ui.row()
                                    .w_fill()
                                    .h_fill()
                                    .min_w(0)
                                    .gap(4)
                                    .items_center()
                                    .overflow_hidden()
                                    .children(|ui| {
                                        if item.edited {
                                            ui.badge("已改").tone(Tone::Warning);
                                        }
                                        if item.dropped {
                                            ui.badge("已丢弃").tone(Tone::Danger);
                                        }
                                        ui.row()
                                            .w_fill()
                                            .h_fill()
                                            .min_w(0)
                                            .items_center()
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(item.preview.as_str())
                                                    .mono()
                                                    .text_size(11.5)
                                                    .truncate();
                                            });
                                    });
                                ui.context_menu(&resp).children(|ui| {
                                    if ui.menu_item("发送到 WS Repeater").clicked() {
                                        act = Some(WsHistoryAction::SendToWsRepeater(row_id));
                                    }
                                    if ui.menu_item("复制预览文本").clicked() {
                                        act = Some(WsHistoryAction::CopyText(
                                            item.preview.clone(),
                                            "已复制 WS 帧预览",
                                        ));
                                    }
                                    ui.menu_separator();
                                    if ui.menu_item("删除此帧").clicked() {
                                        act = Some(WsHistoryAction::Delete(row_id));
                                    }
                                });
                            });
                        });

                    if tbl_resp.changed()
                        && let Some(r) = sel_row
                        && let Some(item) = rows_ref.get(r)
                    {
                        act = Some(WsHistoryAction::Select(item.id));
                    }
                })
                .second(|ui| {
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .bg(t.background)
                        .children(|ui| {
                            if app.history.ws_selected_detail.is_none() {
                                ui.column().fill().center().children(|ui| {
                                    show_quiet_empty(
                                        ui,
                                        IconName::Eye,
                                        "点击上方任意 WebSocket 帧查看完整载荷与握手信息",
                                    );
                                });
                                return;
                            }

                            let mut copy_clicked = false;
                            let mut send_ws_id: Option<i64> = None;
                            let insp_w = ui.available_width();
                            let meta = app.history.ws_selected_detail.as_ref().map(|d| {
                                (
                                    d.summary.id,
                                    d.summary.direction,
                                    d.summary.opcode,
                                    d.summary.payload_len,
                                    d.connection.id,
                                    d.connection.port,
                                )
                            });
                            if let Some((msg_id, direction, opcode, payload_len, conn_id, port)) =
                                meta
                            {
                                let mut render_header = |ui: &mut Ui<'_>, use_spacer: bool| {
                                    let dir_tone = match direction {
                                        floatsuite_core::ws_wire::WsDirection::ClientToServer => {
                                            Tone::Accent
                                        }
                                        floatsuite_core::ws_wire::WsDirection::ServerToClient => {
                                            Tone::Success
                                        }
                                    };
                                    ui.badge(direction.short_label()).tone(dir_tone);
                                    ui.badge(opcode.label()).tone(Tone::Neutral);
                                    if let Some(d) = app.history.ws_selected_detail.as_ref() {
                                        ui.row()
                                            .when(use_spacer, |r| r.w_fill())
                                            .min_w(0)
                                            .items_center()
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(format_args!(
                                                    "{}://{}{} · Conn #{conn_id} · {payload_len}B",
                                                    d.connection.scheme,
                                                    HostPortDisplay(&d.connection.host, port),
                                                    d.connection.path,
                                                ))
                                                .mono()
                                                .text_size(11.5)
                                                .muted()
                                                .truncate();
                                            });
                                    }
                                    ui.segmented(&mut app.history.ws_inspector_mode)
                                        .small()
                                        .aria_label("WS 历史载荷视图")
                                        .children(|g| {
                                            g.item(WsFramePayloadMode::Pretty, "Pretty");
                                            g.item(WsFramePayloadMode::Text, "Text");
                                            g.item(WsFramePayloadMode::Hex, "Hex");
                                        });
                                    if ui
                                        .button("发送到 WS Repeater")
                                        .icon(IconName::Send)
                                        .small()
                                        .primary()
                                        .clicked()
                                    {
                                        send_ws_id = Some(msg_id);
                                    }
                                    if ui
                                        .button("复制")
                                        .icon(IconName::Copy)
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        copy_clicked = true;
                                    }
                                };
                                if insp_w >= 580.0 {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .h(34)
                                        .px(10)
                                        .gap(8)
                                        .items_center()
                                        .overflow_hidden()
                                        .bg(t.background)
                                        .children(|ui| render_header(ui, true));
                                } else {
                                    ui.flow()
                                        .w_fill()
                                        .min_w(0)
                                        .min_h(34)
                                        .px(10)
                                        .py(4)
                                        .gap_x(6)
                                        .gap_y(4)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| render_header(ui, false));
                                }
                                ui.separator();
                            }

                            if let Some(id) = send_ws_id {
                                act = Some(WsHistoryAction::SendToWsRepeater(id));
                            }
                            if let Some((_, formatted)) = app.history.ensure_ws_inspector_text() {
                                if copy_clicked {
                                    act = Some(WsHistoryAction::CopyText(
                                        formatted.to_owned(),
                                        "已复制 WS 帧载荷",
                                    ));
                                }
                                ui.scroll().fill().children(|ui| {
                                    ui.column().w_fill().p(10).children(|ui| {
                                        ui.text(formatted).mono().text_size(12.0);
                                    });
                                });
                            }
                        });
                });
            app.history.ws_split_size = split_h;
        });

    if ui.is_dialog_open("clear_ws_history") {
        app.preview_webview_obscured = true;
    }
    let confirmed_clear_ws = ui
        .alert_dialog("clear_ws_history", "清空 WebSocket 历史？")
        .description("此操作将永久删除当前工作区中的所有 WebSocket 帧历史记录，且无法撤销。")
        .cancel("取消")
        .confirm("确认清空")
        .danger()
        .confirmed();
    if confirmed_clear_ws {
        act = Some(WsHistoryAction::ClearAllConfirmed);
    }

    if ws_search_due_fired && !matches!(act, Some(WsHistoryAction::Refresh)) {
        app.refresh_ws_history();
    }

    if let Some(a) = act {
        match a {
            WsHistoryAction::Refresh => app.refresh_ws_history(),
            WsHistoryAction::Select(id) => app.select_ws_history_row(id),
            WsHistoryAction::SendToWsRepeater(id) => app.request_send_ws_history_to_repeater(id),
            WsHistoryAction::Delete(id) => app.delete_ws_history_row(id),
            WsHistoryAction::OpenClearDialog => ui.open_dialog("clear_ws_history"),
            WsHistoryAction::ClearAllConfirmed => app.clear_ws_history(),
            WsHistoryAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_ids_fingerprint_tracks_small_and_large_mutations() {
        let mut small = BTreeSet::from([1_i64, 2, 3]);
        let fp1 = history_selected_ids_fingerprint(&small);
        assert_eq!(fp1, history_selected_ids_fingerprint(&small));

        // Same len, same first/last, middle element replaced (<= 64 exact hash).
        small.remove(&2);
        small.insert(20);
        let fp2 = history_selected_ids_fingerprint(&small);
        assert_ne!(fp1, fp2);

        // Large selection (> 64): O(1) bounded sample detects add/remove.
        let mut large: BTreeSet<i64> = (1..=200).collect();
        let fp_large1 = history_selected_ids_fingerprint(&large);
        large.remove(&100);
        let fp_large2 = history_selected_ids_fingerprint(&large);
        assert_ne!(fp_large1, fp_large2);
    }
}
