//! Burp-style `stream.proxy` view: live Intercept queue table, right-click actions
//! (Forward / Drop / Send to Repeater / Copy cURL), and resizable Request editor.

use cpui::{Color, FileDialog, IconName, Ui};
use floatsuite_core::http_wire::RequestBody;
use floatsuite_core::workspace::render_stream_proxy_content;
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};
use floatsuite_proxy::InterceptedRequest;

use crate::file_dialog::DialogPurpose;
use crate::state::{CaExportFormat, FloatSuiteApp, ProxyRequestViewMode};
use crate::views::plugin_menu::{
    PluginMenuInvocation, show_plugin_menu_items, textarea_selection_text,
};

enum QueueRowAction {
    Select(u64),
    Forward(u64),
    Drop(u64),
    SendToRepeater(u64),
    CopyCurl(u64),
    CopyText(String),
    RunPluginAction {
        req_id: u64,
        target: ActionTarget,
        selection: Option<String>,
        inv: PluginMenuInvocation,
    },
    ForwardAll,
    DropAll,
}

/// Renders the Burp-style `stream.proxy` Intercept view.
pub fn show_proxy_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let mut toggle_proxy = false;
    let mut toggle_intercept = false;
    let mut forward_selected = false;
    let mut drop_selected = false;
    let mut forward_all = false;
    let mut drop_all = false;
    let mut send_to_repeater = false;
    let mut export_ca = false;
    let mut copy_proxy_cmd = false;
    let mut config_changed = false;
    let mut row_action: Option<QueueRowAction> = None;

    app.proxy.sync_proxy_cmd_display();
    let proxy_row_plugin_actions = app.plugin_actions_for_target(ActionTarget::Proxy);
    let proxy_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::ProxyRequest);
    let running = app.proxy.running;
    let queue_len = app.proxy.queue.len();
    let queue_empty = queue_len == 0;
    let selected_id = app.proxy.selected_request().map(|r| r.id);
    let mut intercept_on = app.proxy.intercept_enabled;
    let saved_listen_addr = app
        .workspace
        .as_ref()
        .map(|_| app.effective_config().listen_addr);

    let row_selected_bg = if is_dark {
        Color::hex(0x24314a)
    } else {
        Color::hex(0xe8effc)
    };
    let table_header_bg = if is_dark {
        Color::hex(0x1f242e)
    } else {
        Color::hex(0xf7f8fa)
    };

    ui.column().fill().bg(t.background).children(|ui| {
        // 1) Burp-style single-line top action bar: Intercept toggle, Forward/Drop, Repeater, listener
        ui.row()
            .w_fill()
            .h(38)
            .px(10)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                crate::views::with_toolbar_controls(ui, |ui| {
                    ui.row()
                        .px(6)
                        .py(2)
                        .gap(5)
                        .items_center()
                        .rounded(6)
                        .when(app.proxy.intercept_enabled, |r| {
                            r.bg(t.accent.alpha(if is_dark { 0.24 } else { 0.14 }))
                        })
                        .children(|ui| {
                            if ui
                                .switch(
                                    &mut intercept_on,
                                    if app.proxy.intercept_enabled {
                                        "Intercept on"
                                    } else {
                                        "Intercept off"
                                    },
                                )
                                .aria_label("Proxy Intercept 开关")
                                .changed()
                            {
                                toggle_intercept = true;
                            }
                        });
                });

                if ui
                    .button("Forward")
                    .icon(IconName::ArrowRight)
                    .small()
                    .primary()
                    .disabled(queue_empty)
                    .clicked()
                {
                    forward_selected = true;
                }
                if ui
                    .button("Drop")
                    .icon(IconName::Close)
                    .small()
                    .outline()
                    .disabled(queue_empty)
                    .clicked()
                {
                    drop_selected = true;
                }
                if ui
                    .button("Forward All")
                    .small()
                    .ghost()
                    .disabled(queue_empty)
                    .clicked()
                {
                    forward_all = true;
                }
                if ui
                    .button("Drop All")
                    .small()
                    .ghost()
                    .disabled(queue_empty)
                    .clicked()
                {
                    drop_all = true;
                }
                if ui
                    .button("发送到 Repeater")
                    .icon(IconName::Send)
                    .small()
                    .ghost()
                    .disabled(queue_empty)
                    .clicked()
                {
                    send_to_repeater = true;
                }

                ui.spacer();

                let addr_input = ui
                    .text_input(&mut app.proxy.listen_addr_input)
                    .placeholder("127.0.0.1:8080")
                    .mono()
                    .small()
                    .w(128)
                    .aria_label("监听地址")
                    .response();
                if (addr_input.submitted() || addr_input.lost_focus())
                    && saved_listen_addr
                        .is_some_and(|saved| saved != app.proxy.listen_addr_input.trim())
                {
                    config_changed = true;
                }

                let toggle_label = if running { "停止代理" } else { "启动代理" };
                let toggle_btn = if running {
                    ui.button(toggle_label).icon(IconName::Pause).small().outline()
                } else {
                    ui.button(toggle_label).icon(IconName::Play).small().primary()
                };
                if toggle_btn.clicked() {
                    toggle_proxy = true;
                }

                if ui
                    .button("导出 CA 证书")
                    .icon(IconName::Shield)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("Proxy 导出 CA 证书")
                    .tooltip("导出 Root CA 证书 (PEM)")
                    .clicked()
                {
                    export_ca = true;
                }
            });

        ui.separator();

        if let Some(err) = &app.proxy.last_error {
            ui.row().w_fill().px(12).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        // 2) Burp-style vertical split: Intercept Queue Table (top) + Request Editor (bottom)
        let mut split = app.proxy.queue_split_size;
        ui.resizable(&mut split)
            .vertical()
            .min(130)
            .max(520)
            .min_rest(160)
            .first(|ui| {
                ui.column().fill().bg(t.background).children(|ui| {
                    // Table header row matching Burp Intercept table
                    ui.row()
                        .w_fill()
                        .h(26)
                        .px(10)
                        .gap(8)
                        .items_center()
                        .bg(table_header_bg)
                        .children(|ui| {
                            ui.row().w(78).children(|ui| {
                                ui.text("Time").text_size(11.5).muted();
                            });
                            ui.row().w(54).children(|ui| {
                                ui.text("Type").text_size(11.5).muted();
                            });
                            ui.row().w(84).children(|ui| {
                                ui.text("Direction").text_size(11.5).muted();
                            });
                            ui.row().w(66).children(|ui| {
                                ui.text("Method").text_size(11.5).muted();
                            });
                            ui.row().w_fill().min_w(0).children(|ui| {
                                ui.text("URL").text_size(11.5).muted();
                            });
                            ui.row().w(70).justify_end().children(|ui| {
                                ui.text("Length").text_size(11.5).muted();
                            });
                        });
                    ui.separator();

                    if app.proxy.queue.is_empty() {
                        // Idle usage guide is rendered straight from `.floatsuite/stream.proxy`
                        // (file-first): placeholders are replaced with the live export command
                        // and Root CA path so the file never holds stale dynamic values.
                        let rendered = render_stream_proxy_content(
                            &app.proxy.stream_proxy_template,
                            &app.proxy.proxy_cmd_display,
                            &app.ca_cert_display,
                        );
                        ui.column()
                            .fill()
                            .center()
                            .p(16)
                            .gap(10)
                            .children(|ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.icon(IconName::Zap).text_color(t.muted_foreground);
                                    ui.text(if !running {
                                        "代理已停止 — 点击右上角「启动代理」开始捕获流量"
                                    } else if app.proxy.intercept_enabled {
                                        "等待拦截请求 — 命中代理的 HTTP/HTTPS 请求将实时显示在上方队列"
                                    } else {
                                        "Intercept 已关闭 — 流量自动放行并记录至 history.flow"
                                    })
                                    .text_sm()
                                    .muted();
                                });
                                ui.column()
                                    .max_w(640)
                                    .rounded(6)
                                    .bg(table_header_bg)
                                    .px(10)
                                    .py(8)
                                    .gap(3)
                                    .children(|ui| {
                                        for line in rendered.lines() {
                                            ui.text(line).text_size(11.5).mono().muted();
                                        }
                                    });
                                if ui
                                    .button("复制 HTTPS_PROXY 命令")
                                    .icon(IconName::Copy)
                                    .small()
                                    .ghost()
                                    .clicked()
                                {
                                    copy_proxy_cmd = true;
                                }
                            });
                    } else {
                        ui.scroll().fill().children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                for req in &app.proxy.queue {
                                    let req_id = req.id;
                                    let is_selected = selected_id == Some(req_id);
                                    let (method, url) = extract_method_and_url(req);
                                    let proto = if req.target.scheme.eq_ignore_ascii_case("https") {
                                        "HTTPS"
                                    } else {
                                        "HTTP"
                                    };
                                    let time_label = format_time_hms(req.received_at_ms);
                                    let length = req.original_wire.len();
                                    let method_color = method_color(&method, t);

                                    ui.key(("proxy_row", req_id), |ui| {
                                        let hovered =
                                            ui.local(("proxy_row_hover", req_id), || false);
                                        let bg = if is_selected {
                                            row_selected_bg
                                        } else if hovered {
                                            t.muted
                                        } else {
                                            t.background
                                        };
                                        let (_, resp) = ui
                                            .row()
                                            .w_fill()
                                            .h(26)
                                            .px(10)
                                            .gap(8)
                                            .items_center()
                                            .bg(bg)
                                            .children_with_response(|ui| {
                                                ui.row().w(78).children(|ui| {
                                                    ui.text(time_label)
                                                        .text_size(11.5)
                                                        .mono()
                                                        .muted()
                                                        .tabular_nums(true);
                                                });
                                                ui.row().w(54).children(|ui| {
                                                    ui.text(proto).text_size(11.5).muted();
                                                });
                                                ui.row().w(84).children(|ui| {
                                                    ui.text("→ Request").text_size(11.5).muted();
                                                });
                                                ui.row().w(66).children(|ui| {
                                                    ui.text(method)
                                                        .text_size(11.5)
                                                        .mono()
                                                        .text_color(method_color);
                                                });
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.text(url)
                                                            .text_size(12.0)
                                                            .mono()
                                                            .truncate();
                                                    });
                                                ui.row().w(70).justify_end().children(|ui| {
                                                    ui.text(format_args!("{length}"))
                                                        .text_size(11.5)
                                                        .mono()
                                                        .muted()
                                                        .tabular_nums(true);
                                                });
                                            });
                                        ui.local_mut(
                                            ("proxy_row_hover", req_id),
                                            || false,
                                            |h| *h = resp.hovered(),
                                        );
                                        if resp.clicked() {
                                            row_action = Some(QueueRowAction::Select(req_id));
                                        }

                                        // Burp-style right-click context menu on every intercepted row
                                        ui.context_menu(&resp).children(|ui| {
                                            if ui
                                                .menu_item("Forward")
                                                .icon(IconName::ArrowRight)
                                                .clicked()
                                            {
                                                row_action = Some(QueueRowAction::Forward(req_id));
                                            }
                                            if ui
                                                .menu_item("Drop")
                                                .icon(IconName::Close)
                                                .clicked()
                                            {
                                                row_action = Some(QueueRowAction::Drop(req_id));
                                            }
                                            ui.menu_separator();
                                            if ui
                                                .menu_item("发送到 Repeater")
                                                .icon(IconName::Send)
                                                .clicked()
                                            {
                                                row_action =
                                                    Some(QueueRowAction::SendToRepeater(req_id));
                                            }
                                            if ui
                                                .menu_item("复制为 cURL")
                                                .icon(IconName::Copy)
                                                .clicked()
                                            {
                                                row_action = Some(QueueRowAction::CopyCurl(req_id));
                                            }
                                            if let Some(inv) = show_plugin_menu_items(
                                                ui,
                                                ActionTarget::Proxy,
                                                &proxy_row_plugin_actions,
                                                false,
                                                true,
                                            ) {
                                                row_action = Some(QueueRowAction::RunPluginAction {
                                                    req_id,
                                                    target: ActionTarget::Proxy,
                                                    selection: None,
                                                    inv,
                                                });
                                            }
                                            ui.menu_separator();
                                            if ui.menu_item("Forward All").clicked() {
                                                row_action = Some(QueueRowAction::ForwardAll);
                                            }
                                            if ui.menu_item("Drop All").clicked() {
                                                row_action = Some(QueueRowAction::DropAll);
                                            }
                                        });
                                    });
                                }
                            });
                        });
                    }
                });
            })
            .second(|ui| {
                show_intercept_request_pane(app, ui, &proxy_req_plugin_actions, &mut row_action);
            });
        app.proxy.queue_split_size = split;
    });

    // Apply deferred actions cleanly outside UI closures
    if let Some(action) = row_action {
        match action {
            QueueRowAction::Select(id) => app.select_intercept(id),
            QueueRowAction::Forward(id) => app.forward_intercept(id),
            QueueRowAction::Drop(id) => app.drop_intercept(id),
            QueueRowAction::SendToRepeater(id) => app.send_intercept_id_to_repeater(id),
            QueueRowAction::CopyCurl(id) => {
                if let Some(curl) = app.build_intercept_curl(id) {
                    app.clipboard.write_text(ui, &curl);
                    app.status_message = Some("已复制 cURL 命令到剪贴板".to_owned());
                }
            }
            QueueRowAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            QueueRowAction::RunPluginAction {
                req_id,
                target,
                selection,
                inv,
            } => {
                app.trigger_proxy_plugin_action(
                    req_id,
                    target,
                    selection,
                    inv.plugin_id,
                    inv.plugin_name,
                    inv.action_id,
                    inv.action_title,
                );
            }
            QueueRowAction::ForwardAll => app.forward_all_intercept(),
            QueueRowAction::DropAll => app.drop_all_intercept(),
        }
    }
    if config_changed {
        app.persist_workspace_config();
    }
    if toggle_proxy {
        app.toggle_proxy();
    }
    if toggle_intercept {
        app.toggle_intercept();
    }
    if forward_selected {
        app.forward_front_intercept();
    }
    if drop_selected {
        app.drop_front_intercept();
    }
    if forward_all {
        app.forward_all_intercept();
    }
    if drop_all {
        app.drop_all_intercept();
    }
    if send_to_repeater {
        app.send_intercept_to_repeater();
    }
    if export_ca {
        app.pending_ca_export_format = Some(CaExportFormat::Pem);
        app.show_file_dialog(
            ui,
            DialogPurpose::ExportCa,
            FileDialog::save_file()
                .title("导出 Root CA 证书 (PEM)")
                .file_name("floatsuite-ca.crt")
                .filter("PEM Certificate", &["crt", "pem"]),
        );
    }
    if copy_proxy_cmd {
        let cmd = app.proxy.proxy_cmd_display.clone();
        app.clipboard.write_text(ui, &cmd);
        app.status_message = Some("已复制代理环境变量命令到剪贴板".to_owned());
    }
}

fn show_intercept_request_pane(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    plugin_actions: &[ResolvedPluginMenuAction],
    row_action: &mut Option<QueueRowAction>,
) {
    let t = ui.theme();
    let Some(selected) = app.proxy.selected_request().cloned() else {
        ui.column().fill().center().bg(t.background).children(|ui| {
            ui.text("选择上方拦截队列中的请求以查看、编辑、放行或发送到 Repeater")
                .text_sm()
                .muted();
        });
        return;
    };

    let inline_editable = app.proxy.is_inline_editable();
    let req_id = selected.id;
    let was_chunked = selected.was_chunked;

    ui.column().fill().bg(t.background).children(|ui| {
        // Sub-toolbar: Request | Raw / Pretty / Hex | Auto Content-Length | status badges
        ui.row()
            .w_fill()
            .h(30)
            .px(10)
            .gap(8)
            .items_center()
            .bg(t.surface)
            .children(|ui| {
                ui.text(format_args!("Request #{req_id}")).text_sm();

                ui.row().gap(2).items_center().children(|ui| {
                    for (mode, label) in [
                        (ProxyRequestViewMode::Raw, "Raw"),
                        (ProxyRequestViewMode::Pretty, "Pretty"),
                        (ProxyRequestViewMode::Hex, "Hex"),
                    ] {
                        let active = app.proxy.request_view == mode;
                        let btn = if active {
                            ui.button(label).small().outline()
                        } else {
                            ui.button(label).small().ghost()
                        };
                        if btn.clicked() {
                            app.proxy.request_view = mode;
                        }
                    }
                });

                if was_chunked {
                    ui.badge("chunked").primary();
                }
                if app.proxy.editor_dirty {
                    ui.badge("已修改").warning();
                }
                if !app.proxy.editor_target_display.is_empty() {
                    ui.text(format_args!(
                        "Request to {}",
                        app.proxy.editor_target_display
                    ))
                    .text_size(11.5)
                    .mono()
                    .muted();
                }

                ui.spacer();

                crate::views::with_toolbar_controls(ui, |ui| {
                    ui.switch(&mut app.proxy.auto_content_length, "Auto Content-Length")
                        .aria_label("Proxy Auto Content-Length");
                });
            });

        ui.separator();

        match app.proxy.request_view {
            ProxyRequestViewMode::Raw => {
                if inline_editable {
                    ui.column().w_fill().h_fill().p(6).children(|ui| {
                        let resp = ui
                            .textarea(&mut app.proxy.editor_unified)
                            .unframed()
                            .mono()
                            .no_wrap()
                            .w_fill()
                            .h_fill()
                            .aria_label("拦截请求报文")
                            .response();
                        if resp.changed() {
                            app.proxy.editor_dirty = true;
                        }
                        let sel = textarea_selection_text(ui, &resp, &app.proxy.editor_unified);
                        let full_text = app.proxy.editor_unified.clone();
                        ui.context_menu(&resp).children(|ui| {
                            if let Some(s) = sel.as_ref() {
                                if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                                    *row_action = Some(QueueRowAction::CopyText(s.clone()));
                                }
                            } else if ui.menu_item("复制请求报文").icon(IconName::Copy).clicked()
                            {
                                *row_action = Some(QueueRowAction::CopyText(full_text.clone()));
                            }
                            if let Some(inv) = show_plugin_menu_items(
                                ui,
                                ActionTarget::ProxyRequest,
                                plugin_actions,
                                sel.is_some(),
                                true,
                            ) {
                                *row_action = Some(QueueRowAction::RunPluginAction {
                                    req_id,
                                    target: ActionTarget::ProxyRequest,
                                    selection: sel.clone(),
                                    inv,
                                });
                            }
                        });
                    });
                } else {
                    let alert_title = match &app.proxy.editor_body {
                        RequestBody::RawBytes(_) => "不可变二进制 Body",
                        RequestBody::Utf8(_) => "不可变超大 Body",
                    };
                    ui.column().w_fill().h_fill().p(8).gap(8).children(|ui| {
                        let notice = app
                            .proxy
                            .editor_body_notice
                            .as_deref()
                            .unwrap_or("不可变原始 Body — 仅允许编辑请求头");
                        ui.alert(format_args!("{notice}"))
                            .title(alert_title)
                            .warning();
                        let mut split = app.proxy.editor_split_size;
                        ui.resizable(&mut split)
                            .vertical()
                            .min(100)
                            .max(520)
                            .min_rest(100)
                            .first(|ui| {
                                ui.column().fill().gap(4).children(|ui| {
                                    ui.text("请求头（可编辑）").text_sm().muted();
                                    let resp = ui
                                        .textarea(&mut app.proxy.editor_head)
                                        .mono()
                                        .no_wrap()
                                        .w_fill()
                                        .h_fill()
                                        .aria_label("拦截请求头")
                                        .response();
                                    if resp.changed() {
                                        app.proxy.editor_dirty = true;
                                    }
                                    let sel = textarea_selection_text(
                                        ui,
                                        &resp,
                                        &app.proxy.editor_head,
                                    );
                                    let head_copy = app.proxy.editor_head.clone();
                                    ui.context_menu(&resp).children(|ui| {
                                        if let Some(s) = sel.as_ref() {
                                            if ui
                                                .menu_item("复制选中内容")
                                                .icon(IconName::Copy)
                                                .clicked()
                                            {
                                                *row_action =
                                                    Some(QueueRowAction::CopyText(s.clone()));
                                            }
                                        } else if ui
                                            .menu_item("复制请求头")
                                            .icon(IconName::Copy)
                                            .clicked()
                                        {
                                            *row_action =
                                                Some(QueueRowAction::CopyText(head_copy.clone()));
                                        }
                                        if let Some(inv) = show_plugin_menu_items(
                                            ui,
                                            ActionTarget::ProxyRequest,
                                            plugin_actions,
                                            sel.is_some(),
                                            true,
                                        ) {
                                            *row_action = Some(QueueRowAction::RunPluginAction {
                                                req_id,
                                                target: ActionTarget::ProxyRequest,
                                                selection: sel.clone(),
                                                inv,
                                            });
                                        }
                                    });
                                });
                            })
                            .second(|ui| {
                                ui.column().fill().gap(4).children(|ui| {
                                    ui.text("原始 Body 预览（只读）").text_sm().muted();
                                    ui.textarea(&mut app.proxy.editor_body_preview)
                                        .mono()
                                        .no_wrap()
                                        .read_only()
                                        .w_fill()
                                        .h_fill()
                                        .aria_label("只读原始 Body 预览");
                                });
                            });
                        app.proxy.editor_split_size = split;
                    });
                }
            }
            ProxyRequestViewMode::Pretty => {
                let mut pretty = format_pretty_request(
                    &app.proxy.editor_unified,
                    &app.proxy.editor_head,
                    &app.proxy.editor_body,
                    inline_editable,
                );
                ui.column().w_fill().h_fill().p(6).children(|ui| {
                    ui.textarea(&mut pretty)
                        .unframed()
                        .mono()
                        .read_only()
                        .w_fill()
                        .h_fill()
                        .aria_label("拦截请求 Pretty 视图");
                });
            }
            ProxyRequestViewMode::Hex => {
                let mut hex = format_hex_dump(&selected.original_wire, 16 * 1024);
                ui.column().w_fill().h_fill().p(6).children(|ui| {
                    ui.textarea(&mut hex)
                        .unframed()
                        .mono()
                        .no_wrap()
                        .read_only()
                        .w_fill()
                        .h_fill()
                        .aria_label("拦截请求 Hex 视图");
                });
            }
        }
    });
}

fn extract_method_and_url(req: &InterceptedRequest) -> (String, String) {
    let first_line = req.head_text.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/");
    let default_port = if req.target.scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let url = if path.starts_with("http://") || path.starts_with("https://") {
        path.to_owned()
    } else if req.target.port == default_port {
        format!("{}://{}{}", req.target.scheme, req.target.host, path)
    } else {
        format!(
            "{}://{}:{}{}",
            req.target.scheme, req.target.host, req.target.port, path
        )
    };
    (method, url)
}

fn format_time_hms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "--:--:--".to_owned();
    }
    let total_secs = (ts_ms / 1000).rem_euclid(86_400);
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn method_color(method: &str, t: cpui::Theme) -> Color {
    match method {
        "GET" | "HEAD" | "OPTIONS" => t.accent,
        "POST" => t.success,
        "PUT" | "PATCH" => t.warning,
        "DELETE" => t.danger,
        _ => t.foreground,
    }
}

fn format_pretty_request(
    unified: &str,
    head: &str,
    body: &RequestBody,
    inline_editable: bool,
) -> String {
    if !inline_editable {
        return format!("{head}\n\n<binary or oversized body>");
    }
    if let Some((h, b)) = unified.split_once("\n\n") {
        let trimmed = b.trim();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
            && let Ok(pretty_json) = serde_json::to_string_pretty(&val)
        {
            return format!("{h}\n\n{pretty_json}");
        }
        return unified.to_owned();
    }
    match body {
        RequestBody::Utf8(s) if !s.is_empty() => format!("{head}\n\n{s}"),
        _ => unified.to_owned(),
    }
}

fn format_hex_dump(bytes: &[u8], cap: usize) -> String {
    let slice = &bytes[..bytes.len().min(cap)];
    let mut out = String::with_capacity(slice.len() * 4);
    for (i, chunk) in slice.chunks(16).enumerate() {
        let offset = i * 16;
        out.push_str(&format!("{offset:08x}  "));
        for j in 0..16 {
            if let Some(&b) = chunk.get(j) {
                out.push_str(&format!("{b:02x} "));
            } else {
                out.push_str("   ");
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push_str("|\n");
    }
    if bytes.len() > cap {
        out.push_str(&format!("... ({} more bytes truncated)\n", bytes.len() - cap));
    }
    out
}
