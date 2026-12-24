//! Proxy view: listener controls, Intercept switch & queue, safe raw/split editor, and idle guide.

use cpui::{FileDialog, IconName, Tone, Ui};

use crate::file_dialog::DialogPurpose;
use crate::state::{CaExportFormat, FloatSuiteApp};

/// Renders the Proxy tab view.
pub fn show_proxy_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut toggle_proxy = false;
    let mut toggle_intercept = false;
    let mut forward_one = false;
    let mut drop_one = false;
    let mut forward_all = false;
    let mut send_to_repeater = false;
    let mut export_ca = false;
    let mut copy_proxy_cmd = false;
    let mut config_changed = false;

    app.proxy.sync_proxy_cmd_display();
    let running = app.proxy.running;
    let queue_len = app.proxy.queue.len();
    let queue_empty = queue_len == 0;
    let mut intercept_on = app.proxy.intercept_enabled;
    let saved_listen_addr = app
        .workspace
        .as_ref()
        .map(|ws| ws.config.listen_addr.as_str());

    ui.column().fill().bg(t.background).children(|ui| {
        // Toolbar row 1: slim Winc listener controls & switches
        ui.flow()
            .w_fill()
            .px(10)
            .py(6)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                let addr_input = ui
                    .text_input(&mut app.proxy.listen_addr_input)
                    .placeholder("127.0.0.1:8080")
                    .mono()
                    .small()
                    .w(148)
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

                crate::views::with_toolbar_controls(ui, |ui| {
                    if ui
                        .switch(&mut intercept_on, "Intercept")
                        .aria_label("Proxy Intercept 开关")
                        .changed()
                    {
                        toggle_intercept = true;
                    }
                    ui.badge(if app.proxy.intercept_enabled { "ON" } else { "OFF" })
                        .tone(if app.proxy.intercept_enabled {
                            Tone::Warning
                        } else {
                            Tone::Neutral
                        });

                    ui.switch(&mut app.proxy.auto_content_length, "Auto Content-Length")
                        .aria_label("Proxy Auto Content-Length");
                });

                ui.badge(format_args!("队列: {queue_len}")).tone(if queue_len > 0 {
                    Tone::Warning
                } else {
                    Tone::Neutral
                });

                ui.spacer();

                if ui
                    .button("导出 CA 证书")
                    .icon(IconName::Shield)
                    .small()
                    .ghost()
                    .aria_label("Proxy 导出 CA 证书")
                    .clicked()
                {
                    export_ca = true;
                }
            });

        ui.separator();

        // Toolbar row 2: compact intercept queue actions
        ui.row()
            .w_fill()
            .h(32)
            .px(10)
            .gap(6)
            .items_center()
            .bg(t.surface)
            .children(|ui| {
                if ui
                    .button("Forward")
                    .icon(IconName::ArrowRight)
                    .small()
                    .primary()
                    .disabled(queue_empty)
                    .clicked()
                {
                    forward_one = true;
                }
                if ui
                    .button("Drop")
                    .icon(IconName::Close)
                    .small()
                    .outline()
                    .disabled(queue_empty)
                    .clicked()
                {
                    drop_one = true;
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

                if app.proxy.editor_dirty && !queue_empty {
                    ui.badge("已修改").warning();
                }
            });

        ui.separator();

        if let Some(err) = &app.proxy.last_error {
            ui.row().w_fill().px(12).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        // Body: active intercepted request editor OR idle setup guide
        if let Some(front) = app.proxy.queue.first() {
            let was_chunked = front.was_chunked;
            let req_id = front.id;
            let inline_editable = app.proxy.is_inline_editable();

            ui.row()
                .w_fill()
                .px(12)
                .py(6)
                .gap(8)
                .items_center()
                .bg(t.muted)
                .children(|ui| {
                    ui.text(format_args!("目标 #{req_id} (只读)"))
                        .text_sm()
                        .muted();
                    ui.text_input(&mut app.proxy.editor_target_display)
                        .read_only()
                        .mono()
                        .small()
                        .w(320)
                        .aria_label("拦截目标地址");
                    if was_chunked {
                        ui.badge("chunked").primary();
                    }
                    ui.row().w_fill().min_w(0).overflow_hidden().justify_end().children(|ui| {
                        ui.text("如需修改目标地址，请点击发送到 Repeater")
                            .text_sm()
                            .muted()
                            .truncate();
                    });
                });

            ui.separator();

            if inline_editable {
                ui.column().w_fill().h_fill().p(8).children(|ui| {
                    let resp = ui
                        .textarea(&mut app.proxy.editor_unified)
                        .mono()
                        .no_wrap()
                        .w_fill()
                        .h_fill()
                        .aria_label("拦截请求报文");
                    if resp.changed() {
                        app.proxy.editor_dirty = true;
                    }
                });
            } else {
                let alert_title = match &app.proxy.editor_body {
                    floatsuite_core::http_wire::RequestBody::RawBytes(_) => "不可变二进制 Body",
                    floatsuite_core::http_wire::RequestBody::Utf8(_) => "不可变超大 Body",
                };
                ui.column().w_fill().h_fill().p(8).gap(8).children(|ui| {
                    let notice = app
                        .proxy
                        .editor_body_notice
                        .as_deref()
                        .unwrap_or("不可变原始 Body — 仅允许编辑请求头");
                    ui.alert(format_args!("{notice}")).title(alert_title).warning();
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
                                    .aria_label("拦截请求头");
                                if resp.changed() {
                                    app.proxy.editor_dirty = true;
                                }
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
        } else {
            ui.scroll().w_fill().h_fill().p(28).children(|ui| {
                ui.column().w_fill().center().children(|ui| {
                    ui.column()
                        .w_fill()
                        .max_w(480)
                        .gap(12)
                        .children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("Proxy 监听状态");
                                ui.badge(if running { "运行中" } else { "已停止" }).tone(
                                    if running {
                                        Tone::Success
                                    } else {
                                        Tone::Neutral
                                    },
                                );
                            });
                            ui.text(if running {
                                if app.proxy.intercept_enabled {
                                    "代理正在监听且已开启拦截，符合条件的新请求将进入队列。"
                                } else {
                                    "代理正在监听并自动转发流量，抓包记录实时写入 History。"
                                }
                            } else {
                                "点击「启动代理」开始捕获 HTTP/HTTPS 流量。"
                            })
                            .text_sm()
                            .muted();

                            ui.separator();
                            ui.text("快速配置终端代理").text_size(11.5).muted();
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text_input(&mut app.proxy.proxy_cmd_display)
                                    .read_only()
                                    .mono()
                                    .small()
                                    .w_fill()
                                    .aria_label("HTTPS_PROXY 命令");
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

                            ui.text(format_args!(
                                "Root CA 证书路径: {}",
                                app.ca_cert_display
                            ))
                            .text_size(11.5)
                            .mono()
                            .muted()
                            .truncate();
                        });
                });
            });
        }
    });

    if config_changed {
        app.persist_workspace_config();
    }
    if toggle_proxy {
        app.toggle_proxy();
    }
    if toggle_intercept {
        app.toggle_intercept();
    }
    if forward_one {
        app.forward_front_intercept();
    }
    if drop_one {
        app.drop_front_intercept();
    }
    if forward_all {
        app.forward_all_intercept();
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
        app.clipboard.write_text(ui, &app.proxy.proxy_cmd_display);
        app.status_message = Some("已复制 HTTPS_PROXY 命令".to_owned());
    }
}
