//! Burp-style `stream.proxy` view:
//! - `Intercept` sub-tab: live bidirectional Request/Response queue, Burp `Action` menu
//!   (`Do intercept -> Response`, `Don't intercept -> Host / Extension`, `Change request method`),
//!   editable Target override (`scheme://host:port`), `Raw/Pretty/Hex`, and `Auto Content-Length`.
//! - `Proxy Settings` sub-tab: live-hot-reloaded Intercept filters, Upstream Proxy (HTTP/SOCKS5/Direct),
//!   Match & Replace rules, TLS Pass-Through, and Hostname Resolution overrides persisted in
//!   `~/.floatsuite/config/proxy.toml`.

use cpui::{Color, FileDialog, IconName, Tone, Ui};
use floatsuite_core::http_wire::RequestBody;
use floatsuite_core::proxy_rules::{
    MatchReplaceRule, MatchReplaceScope, UpstreamProxyKind, extract_path_extension,
};
use floatsuite_core::workspace::render_stream_proxy_content;
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

use crate::file_dialog::DialogPurpose;
use crate::state::{CaExportFormat, FloatSuiteApp, ProxyRequestViewMode, ProxyTabMode};
use crate::views::plugin_menu::{
    PluginMenuInvocation, show_plugin_menu_items, textarea_selection_text,
};
use crate::views::{status_tone, with_chrome_icons};

enum QueueRowAction {
    Select(u64),
    Forward(u64),
    DoInterceptResponse(u64),
    Drop(u64),
    DontInterceptHost(u64),
    DontInterceptExt(u64),
    ToggleMethod(u64),
    SendToRepeater(u64),
    SendToAi(u64),
    CopyUrl(u64),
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

enum ProxySettingsAction {
    RulesMutated,
    AddIncludeHost,
    RemoveIncludeHost(usize),
    AddExcludeHost,
    RemoveExcludeHost(usize),
    AddExcludeExt,
    RemoveExcludeExt(usize),
    AddUpstream,
    ToggleUpstream(usize),
    MoveUpstreamUp(usize),
    RemoveUpstream(usize),
    AddMatchReplace,
    AddMatchReplacePreset(MatchReplaceRule),
    ToggleMatchReplace(usize),
    RemoveMatchReplace(usize),
    AddTlsPassthrough,
    RemoveTlsPassthrough(usize),
    AddHostOverride,
    ToggleHostOverride(usize),
    RemoveHostOverride(usize),
}

/// Renders the Burp-style `stream.proxy` view (`Intercept` + `Proxy 设置`).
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
    let mut settings_action: Option<ProxySettingsAction> = None;

    app.proxy.sync_proxy_cmd_display();
    let proxy_row_plugin_actions = app.plugin_actions_for_target(ActionTarget::Proxy);
    let proxy_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::ProxyRequest);
    let running = app.proxy.running;
    let queue_len = app.proxy.queue.len();
    let queue_empty = queue_len == 0;
    let selected_item = app.proxy.selected_request().cloned();
    let selected_id = selected_item.as_ref().map(|r| r.id);
    let selected_is_request = selected_item
        .as_ref()
        .is_some_and(|r| r.direction == InterceptDirection::Request);
    let selected_ext = selected_item
        .as_ref()
        .filter(|r| r.direction == InterceptDirection::Request)
        .and_then(|r| {
            let path = r
                .head_text
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            extract_path_extension(path)
        });
    let mut intercept_on = app.proxy.intercept_enabled;
    let saved_listen_addr = app
        .workspace
        .as_ref()
        .map(|_| app.effective_config().listen_addr);

    let active_rules_count = app
        .proxy
        .rules
        .upstream_proxies
        .iter()
        .filter(|r| r.enabled)
        .count()
        + app
            .proxy
            .rules
            .match_replace
            .iter()
            .filter(|r| r.enabled)
            .count()
        + app.proxy.rules.tls_passthrough.len()
        + app
            .proxy
            .rules
            .host_overrides
            .iter()
            .filter(|r| r.enabled)
            .count()
        + app.proxy.rules.intercept.include_hosts.len()
        + app.proxy.rules.intercept.exclude_hosts.len()
        + app.proxy.rules.intercept.exclude_extensions.len();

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
        // 1) Burp-style top bar: Sub-tab switcher (Intercept | Proxy 设置) + core controls + listener
        ui.row()
            .w_fill()
            .h(38)
            .px(10)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                // Sub-tab pill: Intercept | Proxy 设置
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(7)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .items_center()
                    .children(|ui| {
                        let intercept_tab_btn = if app.proxy.view_tab == ProxyTabMode::Intercept {
                            ui.button("Intercept").small().outline()
                        } else {
                            ui.button("Intercept").small().ghost()
                        };
                        if intercept_tab_btn.aria_label("Proxy Intercept 视图").clicked() {
                            app.proxy.view_tab = ProxyTabMode::Intercept;
                        }
                        let settings_label = if active_rules_count > 0 {
                            format!("Proxy 设置 ({active_rules_count})")
                        } else {
                            "Proxy 设置".to_owned()
                        };
                        let settings_tab_btn = if app.proxy.view_tab == ProxyTabMode::Settings {
                            ui.button(settings_label).small().outline()
                        } else {
                            ui.button(settings_label).small().ghost()
                        };
                        if settings_tab_btn.aria_label("Proxy 规则设置").clicked() {
                            app.proxy.view_tab = ProxyTabMode::Settings;
                        }
                    });

                if app.proxy.view_tab == ProxyTabMode::Intercept {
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

                    // Burp-style Action dropdown menu (Do intercept -> Response, Don't intercept,
                    // Change request method, Send to AI / Repeater, Copy URL / cURL).
                    let action_btn = ui
                        .button("Action")
                        .icon(IconName::ChevronDown)
                        .small()
                        .outline()
                        .disabled(queue_empty)
                        .aria_label("Proxy Action 菜单")
                        .response();
                    if let Some(sel_id) = selected_id {
                        ui.dropdown_menu(&action_btn).children(|ui| {
                            if selected_is_request {
                                if ui
                                    .menu_item("Do intercept → 拦截此请求的响应")
                                    .icon(IconName::ArrowLeft)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::DoInterceptResponse(sel_id));
                                }
                                ui.menu_separator();
                                if ui
                                    .menu_item("Don't intercept → 此 Host")
                                    .icon(IconName::EyeOff)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::DontInterceptHost(sel_id));
                                }
                                if let Some(ext) = selected_ext.as_deref()
                                    && ui
                                        .menu_item(format!("Don't intercept → .{ext} 后缀"))
                                        .icon(IconName::Filter)
                                        .clicked()
                                {
                                    row_action = Some(QueueRowAction::DontInterceptExt(sel_id));
                                }
                                ui.menu_separator();
                                if ui
                                    .menu_item("切换请求方法 (GET ↔ POST)")
                                    .icon(IconName::Refresh)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::ToggleMethod(sel_id));
                                }
                                if ui
                                    .menu_item("发送到 Repeater")
                                    .icon(IconName::Send)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::SendToRepeater(sel_id));
                                }
                                if ui
                                    .menu_item("复制 URL")
                                    .icon(IconName::Link)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::CopyUrl(sel_id));
                                }
                                if ui
                                    .menu_item("复制为 cURL")
                                    .icon(IconName::Copy)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::CopyCurl(sel_id));
                                }
                            }
                            if ui
                                .menu_item("发送到 AI 助手")
                                .icon(IconName::MessageSquare)
                                .clicked()
                            {
                                row_action = Some(QueueRowAction::SendToAi(sel_id));
                            }
                            ui.menu_separator();
                            if ui.menu_item("Forward All").clicked() {
                                row_action = Some(QueueRowAction::ForwardAll);
                            }
                            if ui.menu_item("Drop All").clicked() {
                                row_action = Some(QueueRowAction::DropAll);
                            }
                        });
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
                        .disabled(!selected_is_request)
                        .clicked()
                    {
                        send_to_repeater = true;
                    }
                }

                ui.spacer();

                let addr_input = ui
                    .text_input(&mut app.proxy.listen_addr_input)
                    .placeholder("127.0.0.1:8080")
                    .mono()
                    .small()
                    .w(126)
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

        match app.proxy.view_tab {
            ProxyTabMode::Settings => {
                show_proxy_settings_pane(app, ui, &mut settings_action);
            }
            ProxyTabMode::Intercept => {
                // Quick live status strip showing active Burp filters/upstream rules at a glance
                let mut resp_intercept_val = app.proxy.rules.intercept.intercept_responses;
                let mut ignore_static_val = app.proxy.rules.intercept.ignore_static_assets;
                let upstream_active = app
                    .proxy
                    .rules
                    .upstream_proxies
                    .iter()
                    .filter(|r| r.enabled && r.kind != UpstreamProxyKind::Direct)
                    .count();
                let mr_active = app
                    .proxy
                    .rules
                    .match_replace
                    .iter()
                    .filter(|r| r.enabled)
                    .count();
                ui.row()
                    .w_fill()
                    .h(28)
                    .px(10)
                    .gap(10)
                    .items_center()
                    .bg(table_header_bg)
                    .children(|ui| {
                        crate::views::with_toolbar_controls(ui, |ui| {
                            if ui
                                .checkbox(&mut resp_intercept_val, "全局拦截响应")
                                .aria_label("快捷全局拦截响应")
                                .changed()
                            {
                                app.proxy.rules.intercept.intercept_responses = resp_intercept_val;
                                settings_action = Some(ProxySettingsAction::RulesMutated);
                            }
                            if ui
                                .checkbox(&mut ignore_static_val, "忽略静态资源")
                                .aria_label("快捷忽略静态资源")
                                .changed()
                            {
                                app.proxy.rules.intercept.ignore_static_assets = ignore_static_val;
                                settings_action = Some(ProxySettingsAction::RulesMutated);
                            }
                        });
                        if !app.proxy.rules.intercept.include_hosts.is_empty() {
                            ui.badge(format_args!(
                                "Scope: {}",
                                app.proxy.rules.intercept.include_hosts.len()
                            ))
                            .tone(Tone::Accent);
                        }
                        if upstream_active > 0 {
                            ui.badge(format_args!("上游代理: {upstream_active}"))
                                .tone(Tone::Success);
                        }
                        if mr_active > 0 {
                            ui.badge(format_args!("Match&Replace: {mr_active}"))
                                .tone(Tone::Warning);
                        }
                        if !app.proxy.rules.tls_passthrough.is_empty() {
                            ui.badge(format_args!(
                                "TLS透传: {}",
                                app.proxy.rules.tls_passthrough.len()
                            ))
                            .tone(Tone::Neutral);
                        }
                        ui.spacer();
                        if !queue_empty {
                            ui.text(format_args!("队列中 {queue_len} 条"))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                        }
                    });
                ui.separator();

                // 2) Burp-style vertical split: Intercept Queue Table (top) + Message Editor (bottom)
                let mut split = app.proxy.queue_split_size;
                ui.resizable(&mut split)
                    .vertical()
                    .min(130)
                    .max(520)
                    .min_rest(160)
                    .first(|ui| {
                        ui.column().fill().bg(t.background).children(|ui| {
                            ui.row()
                                .w_fill()
                                .h(26)
                                .px(10)
                                .gap(8)
                                .items_center()
                                .bg(table_header_bg)
                                .children(|ui| {
                                    ui.row().w(74).children(|ui| {
                                        ui.text("Time").text_size(11.5).muted();
                                    });
                                    ui.row().w(50).children(|ui| {
                                        ui.text("Type").text_size(11.5).muted();
                                    });
                                    ui.row().w(92).children(|ui| {
                                        ui.text("Direction").text_size(11.5).muted();
                                    });
                                    ui.row().w(66).children(|ui| {
                                        ui.text("Method").text_size(11.5).muted();
                                    });
                                    ui.row().w_fill().min_w(0).children(|ui| {
                                        ui.text("URL / Summary").text_size(11.5).muted();
                                    });
                                    ui.row().w(68).justify_end().children(|ui| {
                                        ui.text("Length").text_size(11.5).muted();
                                    });
                                });
                            ui.separator();

                            if app.proxy.queue.is_empty() {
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
                                            ui.icon(IconName::Zap)
                                                .text_color(t.muted_foreground);
                                            ui.text(if !running {
                                                "代理已停止 — 点击右上角「启动代理」开始捕获流量"
                                            } else if app.proxy.intercept_enabled {
                                                "等待拦截请求 — 命中代理的 HTTP/HTTPS 报文将实时显示在上方队列"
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
                                            let is_response =
                                                req.direction == InterceptDirection::Response;
                                            let (method_or_status, url) =
                                                extract_method_and_url(req);
                                            let row_ext = if is_response {
                                                None
                                            } else {
                                                let path = req
                                                    .head_text
                                                    .lines()
                                                    .next()
                                                    .and_then(|l| l.split_whitespace().nth(1))
                                                    .unwrap_or("/");
                                                extract_path_extension(path)
                                            };
                                            let proto = if req
                                                .target
                                                .scheme
                                                .eq_ignore_ascii_case("https")
                                            {
                                                "HTTPS"
                                            } else {
                                                "HTTP"
                                            };
                                            let time_label = format_time_hms(req.received_at_ms);
                                            let length = req.original_wire.len();
                                            let col_color = if is_response {
                                                match status_tone(req.status_code.unwrap_or(0)) {
                                                    Tone::Success => t.success,
                                                    Tone::Accent => t.accent,
                                                    Tone::Warning => t.warning,
                                                    Tone::Danger => t.danger,
                                                    Tone::Neutral => t.muted_foreground,
                                                }
                                            } else {
                                                method_color(&method_or_status, t)
                                            };

                                            ui.key(("proxy_row", req_id), |ui| {
                                                let hovered = ui
                                                    .local(("proxy_row_hover", req_id), || false);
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
                                                        ui.row().w(74).children(|ui| {
                                                            ui.text(time_label)
                                                                .text_size(11.5)
                                                                .mono()
                                                                .muted()
                                                                .tabular_nums(true);
                                                        });
                                                        ui.row().w(50).children(|ui| {
                                                            ui.text(proto).text_size(11.5).muted();
                                                        });
                                                        ui.row().w(92).children(|ui| {
                                                            if is_response {
                                                                ui.text("← Response")
                                                                    .text_size(11.5)
                                                                    .text_color(t.success);
                                                            } else {
                                                                ui.text("→ Request")
                                                                    .text_size(11.5)
                                                                    .muted();
                                                            }
                                                        });
                                                        ui.row().w(66).children(|ui| {
                                                            ui.text(method_or_status)
                                                                .text_size(11.5)
                                                                .mono()
                                                                .text_color(col_color);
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
                                                        ui.row().w(68).justify_end().children(
                                                            |ui| {
                                                                ui.text(format_args!("{length}"))
                                                                    .text_size(11.5)
                                                                    .mono()
                                                                    .muted()
                                                                    .tabular_nums(true);
                                                            },
                                                        );
                                                    });
                                                ui.local_mut(
                                                    ("proxy_row_hover", req_id),
                                                    || false,
                                                    |h| *h = resp.hovered(),
                                                );
                                                if resp.clicked() {
                                                    row_action =
                                                        Some(QueueRowAction::Select(req_id));
                                                }

                                                // Burp-style right-click context menu on every intercepted row
                                                ui.context_menu(&resp).children(|ui| {
                                                    if ui
                                                        .menu_item("Forward")
                                                        .icon(IconName::ArrowRight)
                                                        .clicked()
                                                    {
                                                        row_action =
                                                            Some(QueueRowAction::Forward(req_id));
                                                    }
                                                    if !is_response
                                                        && ui
                                                            .menu_item(
                                                                "Do intercept → 拦截此请求的响应",
                                                            )
                                                            .icon(IconName::ArrowLeft)
                                                            .clicked()
                                                    {
                                                        row_action = Some(
                                                            QueueRowAction::DoInterceptResponse(
                                                                req_id,
                                                            ),
                                                        );
                                                    }
                                                    if ui
                                                        .menu_item("Drop")
                                                        .icon(IconName::Close)
                                                        .clicked()
                                                    {
                                                        row_action =
                                                            Some(QueueRowAction::Drop(req_id));
                                                    }
                                                    if !is_response {
                                                        ui.menu_separator();
                                                        if ui
                                                            .menu_item("Don't intercept → 此 Host")
                                                            .icon(IconName::EyeOff)
                                                            .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::DontInterceptHost(
                                                                    req_id,
                                                                ),
                                                            );
                                                        }
                                                        if let Some(ext) = row_ext.as_deref()
                                                            && ui
                                                                .menu_item(format!(
                                                                    "Don't intercept → .{ext} 后缀"
                                                                ))
                                                                .icon(IconName::Filter)
                                                                .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::DontInterceptExt(
                                                                    req_id,
                                                                ),
                                                            );
                                                        }
                                                        if ui
                                                            .menu_item("切换请求方法 (GET ↔ POST)")
                                                            .icon(IconName::Refresh)
                                                            .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::ToggleMethod(
                                                                    req_id,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                    ui.menu_separator();
                                                    if !is_response {
                                                        if ui
                                                            .menu_item("发送到 Repeater")
                                                            .icon(IconName::Send)
                                                            .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::SendToRepeater(
                                                                    req_id,
                                                                ),
                                                            );
                                                        }
                                                        if ui
                                                            .menu_item("复制 URL")
                                                            .icon(IconName::Link)
                                                            .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::CopyUrl(req_id),
                                                            );
                                                        }
                                                        if ui
                                                            .menu_item("复制为 cURL")
                                                            .icon(IconName::Copy)
                                                            .clicked()
                                                        {
                                                            row_action = Some(
                                                                QueueRowAction::CopyCurl(req_id),
                                                            );
                                                        }
                                                    }
                                                    if ui
                                                        .menu_item("发送到 AI 助手")
                                                        .icon(IconName::MessageSquare)
                                                        .clicked()
                                                    {
                                                        row_action =
                                                            Some(QueueRowAction::SendToAi(req_id));
                                                    }
                                                    if !is_response
                                                        && let Some(inv) = show_plugin_menu_items(
                                                            ui,
                                                            ActionTarget::Proxy,
                                                            &proxy_row_plugin_actions,
                                                            false,
                                                            true,
                                                        )
                                                    {
                                                        row_action = Some(
                                                            QueueRowAction::RunPluginAction {
                                                                req_id,
                                                                target: ActionTarget::Proxy,
                                                                selection: None,
                                                                inv,
                                                            },
                                                        );
                                                    }
                                                    ui.menu_separator();
                                                    if ui.menu_item("Forward All").clicked() {
                                                        row_action =
                                                            Some(QueueRowAction::ForwardAll);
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
                        show_intercept_request_pane(
                            app,
                            ui,
                            &proxy_req_plugin_actions,
                            &mut row_action,
                        );
                    });
                app.proxy.queue_split_size = split;
            }
        }
    });

    // Apply deferred Proxy Settings actions
    if let Some(act) = settings_action {
        apply_proxy_settings_action(app, act);
    }

    // Apply deferred Intercept actions cleanly outside UI closures
    if let Some(action) = row_action {
        match action {
            QueueRowAction::Select(id) => app.select_intercept(id),
            QueueRowAction::Forward(id) => app.forward_intercept(id),
            QueueRowAction::DoInterceptResponse(id) => {
                app.forward_intercept_and_catch_response(id);
            }
            QueueRowAction::Drop(id) => app.drop_intercept(id),
            QueueRowAction::DontInterceptHost(id) => app.dont_intercept_host(id),
            QueueRowAction::DontInterceptExt(id) => app.dont_intercept_extension(id),
            QueueRowAction::ToggleMethod(id) => app.toggle_intercept_request_method(id),
            QueueRowAction::SendToRepeater(id) => app.send_intercept_id_to_repeater(id),
            QueueRowAction::SendToAi(id) => app.send_intercept_to_ai(id),
            QueueRowAction::CopyUrl(id) => {
                if let Some(url) = app.build_intercept_url(id) {
                    app.clipboard.write_text(ui, &url);
                    app.status_message = Some("已复制 URL 到剪贴板".to_owned());
                }
            }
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

fn apply_proxy_settings_action(app: &mut FloatSuiteApp, act: ProxySettingsAction) {
    match act {
        ProxySettingsAction::RulesMutated => {
            app.sync_and_persist_proxy_rules();
        }
        ProxySettingsAction::AddIncludeHost => {
            let v = app.proxy.new_include_host.trim().to_owned();
            if !v.is_empty()
                && !app
                    .proxy
                    .rules
                    .intercept
                    .include_hosts
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&v))
            {
                app.proxy.rules.intercept.include_hosts.push(v);
                app.proxy.new_include_host.clear();
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveIncludeHost(idx) => {
            if idx < app.proxy.rules.intercept.include_hosts.len() {
                app.proxy.rules.intercept.include_hosts.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddExcludeHost => {
            let v = app.proxy.new_exclude_host.trim().to_owned();
            if !v.is_empty()
                && !app
                    .proxy
                    .rules
                    .intercept
                    .exclude_hosts
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&v))
            {
                app.proxy.rules.intercept.exclude_hosts.push(v);
                app.proxy.new_exclude_host.clear();
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveExcludeHost(idx) => {
            if idx < app.proxy.rules.intercept.exclude_hosts.len() {
                app.proxy.rules.intercept.exclude_hosts.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddExcludeExt => {
            let v = app
                .proxy
                .new_exclude_ext
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            if !v.is_empty()
                && !app
                    .proxy
                    .rules
                    .intercept
                    .exclude_extensions
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&v))
            {
                app.proxy.rules.intercept.exclude_extensions.push(v);
                app.proxy.new_exclude_ext.clear();
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveExcludeExt(idx) => {
            if idx < app.proxy.rules.intercept.exclude_extensions.len() {
                app.proxy.rules.intercept.exclude_extensions.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddUpstream => app.add_upstream_proxy_rule_from_draft(),
        ProxySettingsAction::ToggleUpstream(idx) => {
            if let Some(r) = app.proxy.rules.upstream_proxies.get_mut(idx) {
                r.enabled = !r.enabled;
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::MoveUpstreamUp(idx) => {
            if idx > 0 && idx < app.proxy.rules.upstream_proxies.len() {
                app.proxy.rules.upstream_proxies.swap(idx - 1, idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveUpstream(idx) => {
            if idx < app.proxy.rules.upstream_proxies.len() {
                app.proxy.rules.upstream_proxies.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddMatchReplace => app.add_match_replace_rule_from_draft(),
        ProxySettingsAction::AddMatchReplacePreset(rule) => {
            app.proxy.rules.match_replace.push(rule);
            app.sync_and_persist_proxy_rules();
            app.status_message = Some("已添加预设 Match & Replace 规则（即时生效）".to_owned());
        }
        ProxySettingsAction::ToggleMatchReplace(idx) => {
            if let Some(r) = app.proxy.rules.match_replace.get_mut(idx) {
                r.enabled = !r.enabled;
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveMatchReplace(idx) => {
            if idx < app.proxy.rules.match_replace.len() {
                app.proxy.rules.match_replace.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddTlsPassthrough => {
            let v = app.proxy.new_tls_passthrough.trim().to_owned();
            if !v.is_empty()
                && !app
                    .proxy
                    .rules
                    .tls_passthrough
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&v))
            {
                app.proxy.rules.tls_passthrough.push(v);
                app.proxy.new_tls_passthrough.clear();
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveTlsPassthrough(idx) => {
            if idx < app.proxy.rules.tls_passthrough.len() {
                app.proxy.rules.tls_passthrough.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::AddHostOverride => app.add_host_override_from_draft(),
        ProxySettingsAction::ToggleHostOverride(idx) => {
            if let Some(r) = app.proxy.rules.host_overrides.get_mut(idx) {
                r.enabled = !r.enabled;
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveHostOverride(idx) => {
            if idx < app.proxy.rules.host_overrides.len() {
                app.proxy.rules.host_overrides.remove(idx);
                app.sync_and_persist_proxy_rules();
            }
        }
    }
}

fn show_proxy_settings_pane(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let mut intercept_responses = app.proxy.rules.intercept.intercept_responses;
    let mut ignore_static = app.proxy.rules.intercept.ignore_static_assets;
    let include_hosts = app.proxy.rules.intercept.include_hosts.clone();
    let exclude_hosts = app.proxy.rules.intercept.exclude_hosts.clone();
    let exclude_exts = app.proxy.rules.intercept.exclude_extensions.clone();
    let upstream_rules = app.proxy.rules.upstream_proxies.clone();
    let mr_rules = app.proxy.rules.match_replace.clone();
    let tls_passthrough = app.proxy.rules.tls_passthrough.clone();
    let host_overrides = app.proxy.rules.host_overrides.clone();

    ui.scroll().fill().bg(t.background).p(16).children(|ui| {
        ui.column().w_fill().max_w(880).gap(14).children(|ui| {
            // Card 1: Intercept Rules & Scope
            ui.column()
                .w_fill()
                .p(14)
                .gap(10)
                .rounded(8)
                .bg(t.surface)
                .border(1.0, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("拦截规则（Intercept Rules）").text_sm();
                        ui.spacer();
                        ui.text("修改后即时生效并保存至 ~/.floatsuite/config/proxy.toml")
                            .text_size(11.0)
                            .muted();
                    });
                    ui.row().w_fill().gap(16).items_center().children(|ui| {
                        if ui
                            .switch(&mut intercept_responses, "全局拦截响应 (Intercept Responses)")
                            .aria_label("全局拦截响应开关")
                            .changed()
                        {
                            app.proxy.rules.intercept.intercept_responses = intercept_responses;
                            *action = Some(ProxySettingsAction::RulesMutated);
                        }
                        if ui
                            .switch(&mut ignore_static, "忽略静态资源 (.png/.css/.woff/...)")
                            .aria_label("拦截忽略静态资源开关")
                            .changed()
                        {
                            app.proxy.rules.intercept.ignore_static_assets = ignore_static;
                            *action = Some(ProxySettingsAction::RulesMutated);
                        }
                    });

                    ui.separator();

                    // Scope whitelist
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("仅拦截 Scope 白名单（留空表示拦截所有 Host，支持 *.target.com）")
                            .text_size(11.5)
                            .muted();
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            for (idx, host) in include_hosts.iter().enumerate() {
                                ui.key(("inc_host", idx), |ui| {
                                    ui.row()
                                        .px(8)
                                        .py(2)
                                        .gap(4)
                                        .rounded(5)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(format_args!("{host}")).text_size(11.5).mono();
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("移除")
                                                    .icon(IconName::Close)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("移除白名单 {host}"))
                                                    .tooltip("移除")
                                                    .clicked()
                                                {
                                                    *action = Some(
                                                        ProxySettingsAction::RemoveIncludeHost(idx),
                                                    );
                                                }
                                            });
                                        });
                                });
                            }
                            let inp = ui
                                .text_input(&mut app.proxy.new_include_host)
                                .placeholder("*.target.com")
                                .mono()
                                .small()
                                .w(180)
                                .aria_label("新增拦截白名单 Host")
                                .response();
                            if inp.submitted()
                                || ui
                                    .button("添加")
                                    .small()
                                    .outline()
                                    .aria_label("添加拦截白名单 Host")
                                    .clicked()
                            {
                                *action = Some(ProxySettingsAction::AddIncludeHost);
                            }
                        });
                    });

                    // Exclude hosts
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("不拦截 Host 黑名单（Don't Intercept Hosts）")
                            .text_size(11.5)
                            .muted();
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            for (idx, host) in exclude_hosts.iter().enumerate() {
                                ui.key(("exc_host", idx), |ui| {
                                    ui.row()
                                        .px(8)
                                        .py(2)
                                        .gap(4)
                                        .rounded(5)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(format_args!("{host}")).text_size(11.5).mono();
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("移除")
                                                    .icon(IconName::Close)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("移除黑名单 {host}"))
                                                    .tooltip("移除")
                                                    .clicked()
                                                {
                                                    *action = Some(
                                                        ProxySettingsAction::RemoveExcludeHost(idx),
                                                    );
                                                }
                                            });
                                        });
                                });
                            }
                            let inp = ui
                                .text_input(&mut app.proxy.new_exclude_host)
                                .placeholder("*.google.com")
                                .mono()
                                .small()
                                .w(180)
                                .aria_label("新增不拦截 Host")
                                .response();
                            if inp.submitted()
                                || ui
                                    .button("添加")
                                    .small()
                                    .outline()
                                    .aria_label("添加不拦截 Host")
                                    .clicked()
                            {
                                *action = Some(ProxySettingsAction::AddExcludeHost);
                            }
                        });
                    });

                    // Exclude extensions
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("不拦截文件后缀（如 js, map, svg）")
                            .text_size(11.5)
                            .muted();
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            for (idx, ext) in exclude_exts.iter().enumerate() {
                                ui.key(("exc_ext", idx), |ui| {
                                    ui.row()
                                        .px(8)
                                        .py(2)
                                        .gap(4)
                                        .rounded(5)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(format_args!(".{ext}")).text_size(11.5).mono();
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("移除")
                                                    .icon(IconName::Close)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("移除不拦截后缀 {ext}"))
                                                    .tooltip("移除")
                                                    .clicked()
                                                {
                                                    *action = Some(
                                                        ProxySettingsAction::RemoveExcludeExt(idx),
                                                    );
                                                }
                                            });
                                        });
                                });
                            }
                            let inp = ui
                                .text_input(&mut app.proxy.new_exclude_ext)
                                .placeholder("js")
                                .mono()
                                .small()
                                .w(120)
                                .aria_label("新增不拦截后缀")
                                .response();
                            if inp.submitted()
                                || ui
                                    .button("添加")
                                    .small()
                                    .outline()
                                    .aria_label("添加不拦截后缀")
                                    .clicked()
                            {
                                *action = Some(ProxySettingsAction::AddExcludeExt);
                            }
                        });
                    });
                });

            // Card 2: Upstream Proxy Servers (HTTP / SOCKS5 / Direct)
            ui.column()
                .w_fill()
                .p(14)
                .gap(10)
                .rounded(8)
                .bg(t.surface)
                .border(1.0, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("上游代理（Upstream Proxy · HTTP / SOCKS5）").text_sm();
                        ui.spacer();
                        ui.text("按顺序首条命中生效，可配 Direct 放行本机或内网直连")
                            .text_size(11.0)
                            .muted();
                    });

                    if upstream_rules.is_empty() {
                        ui.text("暂无上游代理规则（当前全部流量直连目标服务器）")
                            .text_size(11.5)
                            .muted();
                    } else {
                        for (idx, rule) in upstream_rules.iter().enumerate() {
                            let mut en = rule.enabled;
                            let target_str = if rule.kind == UpstreamProxyKind::Direct {
                                "直连 (Direct)".to_owned()
                            } else if !rule.username.is_empty() {
                                format!(
                                    "{}:{} ({}:***)",
                                    rule.proxy_host, rule.proxy_port, rule.username
                                )
                            } else {
                                format!("{}:{}", rule.proxy_host, rule.proxy_port)
                            };
                            ui.key(("upstream_rule", idx), |ui| {
                                ui.row()
                                    .w_fill()
                                    .px(8)
                                    .py(6)
                                    .gap(8)
                                    .rounded(6)
                                    .bg(t.background)
                                    .border(1.0, t.border)
                                    .items_center()
                                    .children(|ui| {
                                        if ui
                                            .switch(&mut en, "")
                                            .aria_label(format_args!("启停上游规则 {idx}"))
                                            .changed()
                                        {
                                            *action =
                                                Some(ProxySettingsAction::ToggleUpstream(idx));
                                        }
                                        ui.badge(rule.kind.label()).tone(match rule.kind {
                                            UpstreamProxyKind::Direct => Tone::Neutral,
                                            UpstreamProxyKind::Http => Tone::Accent,
                                            UpstreamProxyKind::Socks5 => Tone::Success,
                                        });
                                        ui.text(format_args!("目标 {}", rule.destination_host))
                                            .text_size(12.0)
                                            .mono();
                                        ui.text("→").text_size(11.5).muted();
                                        ui.text(format_args!("{target_str}"))
                                            .text_size(12.0)
                                            .mono()
                                            .muted();
                                        ui.spacer();
                                        with_chrome_icons(ui, |ui| {
                                            if idx > 0
                                                && ui
                                                    .button("上移")
                                                    .icon(IconName::ArrowUp)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("上移上游规则 {idx}"))
                                                    .tooltip("提高优先级")
                                                    .clicked()
                                            {
                                                *action = Some(
                                                    ProxySettingsAction::MoveUpstreamUp(idx),
                                                );
                                            }
                                            if ui
                                                .button("删除")
                                                .icon(IconName::Trash)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .aria_label(format_args!("删除上游规则 {idx}"))
                                                .tooltip("删除规则")
                                                .clicked()
                                            {
                                                *action =
                                                    Some(ProxySettingsAction::RemoveUpstream(idx));
                                            }
                                        });
                                    });
                            });
                        }
                    }

                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        ui.text_input(&mut app.proxy.new_upstream_dest)
                            .placeholder("目标 Host (*)")
                            .mono()
                            .small()
                            .w(120)
                            .aria_label("上游规则目标 Host");
                        ui.row().gap(2).items_center().children(|ui| {
                            for kind in [
                                UpstreamProxyKind::Http,
                                UpstreamProxyKind::Socks5,
                                UpstreamProxyKind::Direct,
                            ] {
                                let active = app.proxy.new_upstream_kind == kind;
                                let btn = if active {
                                    ui.button(kind.label()).small().outline()
                                } else {
                                    ui.button(kind.label()).small().ghost()
                                };
                                if btn
                                    .aria_label(format_args!("上游协议 {}", kind.label()))
                                    .clicked()
                                {
                                    app.proxy.new_upstream_kind = kind;
                                    if kind == UpstreamProxyKind::Socks5
                                        && app.proxy.new_upstream_port == "7890"
                                    {
                                        app.proxy.new_upstream_port = "1080".to_owned();
                                    } else if kind == UpstreamProxyKind::Http
                                        && app.proxy.new_upstream_port == "1080"
                                    {
                                        app.proxy.new_upstream_port = "7890".to_owned();
                                    }
                                }
                            }
                        });
                        if app.proxy.new_upstream_kind != UpstreamProxyKind::Direct {
                            ui.text_input(&mut app.proxy.new_upstream_host)
                                .placeholder("127.0.0.1")
                                .mono()
                                .small()
                                .w(118)
                                .aria_label("上游代理主机");
                            ui.text_input(&mut app.proxy.new_upstream_port)
                                .placeholder("7890")
                                .mono()
                                .small()
                                .w(68)
                                .aria_label("上游代理端口");
                            ui.text_input(&mut app.proxy.new_upstream_user)
                                .placeholder("用户名(可选)")
                                .small()
                                .w(105)
                                .aria_label("上游代理用户名");
                            ui.text_input(&mut app.proxy.new_upstream_pass)
                                .placeholder("密码(可选)")
                                .password()
                                .small()
                                .w(105)
                                .aria_label("上游代理密码");
                        }
                        if ui
                            .button("添加上游")
                            .icon(IconName::Plus)
                            .small()
                            .primary()
                            .aria_label("添加上游代理规则")
                            .clicked()
                        {
                            *action = Some(ProxySettingsAction::AddUpstream);
                        }
                    });
                });

            // Card 3: Match & Replace
            ui.column()
                .w_fill()
                .p(14)
                .gap(10)
                .rounded(8)
                .bg(t.surface)
                .border(1.0, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("Match & Replace（自动匹配替换）").text_sm();
                        ui.spacer();
                        ui.text("支持 * 通配；Header 规则 Match 留空=新增，Replace 留空=删除")
                            .text_size(11.0)
                            .muted();
                    });

                    // Quick Burp presets
                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        ui.text("快捷预设:").text_size(11.5).muted();
                        if ui.button("+ 移除 CSP").small().ghost().clicked() {
                            *action = Some(ProxySettingsAction::AddMatchReplacePreset(
                                MatchReplaceRule {
                                    enabled: true,
                                    scope: MatchReplaceScope::ResponseHeader,
                                    match_pattern: "Content-Security-Policy:*".to_owned(),
                                    replace: String::new(),
                                    case_sensitive: false,
                                    comment: "移除 CSP 响应头".to_owned(),
                                },
                            ));
                        }
                        if ui.button("+ 移除 X-Frame-Options").small().ghost().clicked() {
                            *action = Some(ProxySettingsAction::AddMatchReplacePreset(
                                MatchReplaceRule {
                                    enabled: true,
                                    scope: MatchReplaceScope::ResponseHeader,
                                    match_pattern: "X-Frame-Options:*".to_owned(),
                                    replace: String::new(),
                                    case_sensitive: false,
                                    comment: "允许 iframe 嵌入".to_owned(),
                                },
                            ));
                        }
                        if ui.button("+ 允许 CORS").small().ghost().clicked() {
                            *action = Some(ProxySettingsAction::AddMatchReplacePreset(
                                MatchReplaceRule {
                                    enabled: true,
                                    scope: MatchReplaceScope::ResponseHeader,
                                    match_pattern: String::new(),
                                    replace: "Access-Control-Allow-Origin: *".to_owned(),
                                    case_sensitive: false,
                                    comment: "注入 CORS 头".to_owned(),
                                },
                            ));
                        }
                        if ui.button("+ 替换 User-Agent").small().ghost().clicked() {
                            *action = Some(ProxySettingsAction::AddMatchReplacePreset(
                                MatchReplaceRule {
                                    enabled: true,
                                    scope: MatchReplaceScope::RequestHeader,
                                    match_pattern: "User-Agent:*".to_owned(),
                                    replace: "User-Agent: Mozilla/5.0 (FloatSuite)".to_owned(),
                                    case_sensitive: false,
                                    comment: "统一 User-Agent".to_owned(),
                                },
                            ));
                        }
                    });

                    if mr_rules.is_empty() {
                        ui.text("暂无 Match & Replace 规则").text_size(11.5).muted();
                    } else {
                        for (idx, rule) in mr_rules.iter().enumerate() {
                            let mut en = rule.enabled;
                            let m_disp = if rule.match_pattern.is_empty() {
                                "(新增 Header)"
                            } else {
                                rule.match_pattern.as_str()
                            };
                            let r_disp = if rule.replace.is_empty() {
                                "(删除)"
                            } else {
                                rule.replace.as_str()
                            };
                            ui.key(("mr_rule", idx), |ui| {
                                ui.row()
                                    .w_fill()
                                    .px(8)
                                    .py(6)
                                    .gap(8)
                                    .rounded(6)
                                    .bg(t.background)
                                    .border(1.0, t.border)
                                    .items_center()
                                    .children(|ui| {
                                        if ui
                                            .switch(&mut en, "")
                                            .aria_label(format_args!("启停替换规则 {idx}"))
                                            .changed()
                                        {
                                            *action =
                                                Some(ProxySettingsAction::ToggleMatchReplace(idx));
                                        }
                                        ui.badge(rule.scope.label()).tone(Tone::Accent);
                                        ui.text(format_args!("{m_disp}"))
                                            .text_size(11.5)
                                            .mono()
                                            .truncate();
                                        ui.text("→").text_size(11.5).muted();
                                        ui.text(format_args!("{r_disp}"))
                                            .text_size(11.5)
                                            .mono()
                                            .muted()
                                            .truncate();
                                        if !rule.comment.is_empty() {
                                            ui.text(format_args!("({})", rule.comment))
                                                .text_size(11.0)
                                                .muted();
                                        }
                                        ui.spacer();
                                        with_chrome_icons(ui, |ui| {
                                            if ui
                                                .button("删除")
                                                .icon(IconName::Trash)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .aria_label(format_args!("删除替换规则 {idx}"))
                                                .tooltip("删除规则")
                                                .clicked()
                                            {
                                                *action = Some(
                                                    ProxySettingsAction::RemoveMatchReplace(idx),
                                                );
                                            }
                                        });
                                    });
                            });
                        }
                    }

                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        for scope in MatchReplaceScope::ALL {
                            let active = app.proxy.new_mr_scope == scope;
                            let btn = if active {
                                ui.button(scope.label()).small().outline()
                            } else {
                                ui.button(scope.label()).small().ghost()
                            };
                            if btn.clicked() {
                                app.proxy.new_mr_scope = scope;
                            }
                        }
                    });
                    ui.flow().w_fill().gap(6).items_center().children(|ui| {
                        ui.text_input(&mut app.proxy.new_mr_match)
                            .placeholder("Match (如 User-Agent:*，留空=新增)")
                            .mono()
                            .small()
                            .w(240)
                            .aria_label("Match 匹配规则");
                        ui.text_input(&mut app.proxy.new_mr_replace)
                            .placeholder("Replace (留空=删除)")
                            .mono()
                            .small()
                            .w(240)
                            .aria_label("Replace 替换内容");
                        ui.text_input(&mut app.proxy.new_mr_comment)
                            .placeholder("备注")
                            .small()
                            .w(120)
                            .aria_label("替换规则备注");
                        if ui
                            .button("添加规则")
                            .icon(IconName::Plus)
                            .small()
                            .primary()
                            .aria_label("添加 Match & Replace 规则")
                            .clicked()
                        {
                            *action = Some(ProxySettingsAction::AddMatchReplace);
                        }
                    });
                });

            // Card 4: TLS Pass-Through + Hostname Resolution
            ui.row().w_fill().gap(12).children(|ui| {
                // TLS Pass-Through
                ui.column()
                    .w_fill()
                    .p(14)
                    .gap(8)
                    .rounded(8)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .children(|ui| {
                        ui.text("TLS Pass-Through（SSL Pinning 直接透传）").text_sm();
                        ui.text("命中域名直接 TCP 透传不做 MITM（支持 *.apple.com 或 host:port）")
                            .text_size(11.0)
                            .muted();
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            for (idx, pat) in tls_passthrough.iter().enumerate() {
                                ui.key(("tls_pt", idx), |ui| {
                                    ui.row()
                                        .px(8)
                                        .py(2)
                                        .gap(4)
                                        .rounded(5)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(format_args!("{pat}")).text_size(11.5).mono();
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("移除")
                                                    .icon(IconName::Close)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("移除透传 {pat}"))
                                                    .tooltip("移除")
                                                    .clicked()
                                                {
                                                    *action = Some(
                                                        ProxySettingsAction::RemoveTlsPassthrough(
                                                            idx,
                                                        ),
                                                    );
                                                }
                                            });
                                        });
                                });
                            }
                            let inp = ui
                                .text_input(&mut app.proxy.new_tls_passthrough)
                                .placeholder("*.apple.com")
                                .mono()
                                .small()
                                .w(160)
                                .aria_label("新增 TLS 透传域名")
                                .response();
                            if inp.submitted()
                                || ui
                                    .button("添加")
                                    .small()
                                    .outline()
                                    .aria_label("添加 TLS 透传域名")
                                    .clicked()
                            {
                                *action = Some(ProxySettingsAction::AddTlsPassthrough);
                            }
                        });
                    });

                // Hostname Resolution (Hosts Overrides)
                ui.column()
                    .w_fill()
                    .p(14)
                    .gap(8)
                    .rounded(8)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .children(|ui| {
                        ui.text("自定义 Hosts 映射（Hostname Resolution）").text_sm();
                        ui.text("不修改系统 /etc/hosts，将域名直连解析到指定 IP（保留 TLS SNI）")
                            .text_size(11.0)
                            .muted();
                        for (idx, rule) in host_overrides.iter().enumerate() {
                            let mut en = rule.enabled;
                            ui.key(("host_ov", idx), |ui| {
                                ui.row()
                                    .w_fill()
                                    .px(8)
                                    .py(4)
                                    .gap(6)
                                    .rounded(6)
                                    .bg(t.background)
                                    .border(1.0, t.border)
                                    .items_center()
                                    .children(|ui| {
                                        if ui
                                            .switch(&mut en, "")
                                            .aria_label(format_args!("启停 Host 映射 {idx}"))
                                            .changed()
                                        {
                                            *action =
                                                Some(ProxySettingsAction::ToggleHostOverride(idx));
                                        }
                                        ui.text(format_args!("{} → {}", rule.host, rule.ip))
                                            .text_size(11.5)
                                            .mono();
                                        ui.spacer();
                                        with_chrome_icons(ui, |ui| {
                                            if ui
                                                .button("删除")
                                                .icon(IconName::Trash)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .aria_label(format_args!("删除 Host 映射 {idx}"))
                                                .tooltip("删除映射")
                                                .clicked()
                                            {
                                                *action = Some(
                                                    ProxySettingsAction::RemoveHostOverride(idx),
                                                );
                                            }
                                        });
                                    });
                            });
                        }
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            ui.text_input(&mut app.proxy.new_host_override_host)
                                .placeholder("api.target.com")
                                .mono()
                                .small()
                                .w(140)
                                .aria_label("映射域名");
                            ui.text_input(&mut app.proxy.new_host_override_ip)
                                .placeholder("127.0.0.1")
                                .mono()
                                .small()
                                .w(110)
                                .aria_label("映射目标 IP");
                            if ui
                                .button("添加")
                                .small()
                                .outline()
                                .aria_label("添加自定义 Hosts 映射")
                                .clicked()
                            {
                                *action = Some(ProxySettingsAction::AddHostOverride);
                            }
                        });
                    });
            });
        });
    });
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
            ui.text("选择上方拦截队列中的请求或响应以查看、编辑、放行或发送到 Repeater")
                .text_sm()
                .muted();
        });
        return;
    };

    let inline_editable = app.proxy.is_inline_editable();
    let req_id = selected.id;
    let is_response = selected.direction == InterceptDirection::Response;
    let was_chunked = selected.was_chunked;
    let body_decompressed = selected.body_decompressed;

    ui.column().fill().bg(t.background).children(|ui| {
        // Sub-toolbar: Request/Response #id | Raw / Pretty / Hex | editable Target | Auto Content-Length
        ui.row()
            .w_fill()
            .h(32)
            .px(10)
            .gap(8)
            .items_center()
            .bg(t.surface)
            .children(|ui| {
                if is_response {
                    let code = selected.status_code.unwrap_or(0);
                    ui.text(format_args!("Response #{req_id}")).text_sm();
                    if code > 0 {
                        ui.badge(format_args!("{code}")).tone(status_tone(code));
                    }
                } else {
                    ui.text(format_args!("Request #{req_id}")).text_sm();
                }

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
                if body_decompressed {
                    ui.badge("已解压编辑").tone(Tone::Accent);
                }
                if app.proxy.editor_dirty || app.proxy.editor_target_dirty {
                    ui.badge("已修改").warning();
                }

                // Burp-style inline Target override controls for intercepted Requests
                if !is_response {
                    let is_https = app
                        .proxy
                        .editor_target_scheme
                        .eq_ignore_ascii_case("https");
                    if ui
                        .button(if is_https { "HTTPS" } else { "HTTP" })
                        .small()
                        .ghost()
                        .aria_label("切换拦截目标协议")
                        .tooltip("点击切换 HTTP / HTTPS 目标协议")
                        .clicked()
                    {
                        app.proxy.editor_target_scheme = if is_https {
                            "http".to_owned()
                        } else {
                            "https".to_owned()
                        };
                        if app.proxy.editor_target_port == "443" && is_https {
                            app.proxy.editor_target_port = "80".to_owned();
                        } else if app.proxy.editor_target_port == "80" && !is_https {
                            app.proxy.editor_target_port = "443".to_owned();
                        }
                        app.proxy.editor_target_dirty = true;
                    }
                    if ui
                        .text_input(&mut app.proxy.editor_target_host)
                        .mono()
                        .small()
                        .w(150)
                        .aria_label("拦截目标 Host")
                        .changed()
                    {
                        app.proxy.editor_target_dirty = true;
                    }
                    if ui
                        .text_input(&mut app.proxy.editor_target_port)
                        .mono()
                        .small()
                        .w(56)
                        .aria_label("拦截目标端口")
                        .changed()
                    {
                        app.proxy.editor_target_dirty = true;
                    }
                } else if let Some(summary) = selected.request_summary.as_deref() {
                    ui.text(format_args!(
                        "Response from {} ({summary})",
                        app.proxy.editor_target_display
                    ))
                    .text_size(11.5)
                    .mono()
                    .muted()
                    .truncate();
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
                            if !is_response {
                                if ui
                                    .menu_item("Do intercept → 拦截此请求的响应")
                                    .icon(IconName::ArrowLeft)
                                    .clicked()
                                {
                                    *row_action =
                                        Some(QueueRowAction::DoInterceptResponse(req_id));
                                }
                                if ui
                                    .menu_item("切换请求方法 (GET ↔ POST)")
                                    .icon(IconName::Refresh)
                                    .clicked()
                                {
                                    *row_action = Some(QueueRowAction::ToggleMethod(req_id));
                                }
                                ui.menu_separator();
                            }
                            if let Some(s) = sel.as_ref() {
                                if ui.menu_item("复制选中内容").icon(IconName::Copy).clicked() {
                                    *row_action = Some(QueueRowAction::CopyText(s.clone()));
                                }
                            } else if ui
                                .menu_item(if is_response {
                                    "复制响应报文"
                                } else {
                                    "复制请求报文"
                                })
                                .icon(IconName::Copy)
                                .clicked()
                            {
                                *row_action = Some(QueueRowAction::CopyText(full_text.clone()));
                            }
                            if ui
                                .menu_item("发送到 AI 助手")
                                .icon(IconName::MessageSquare)
                                .clicked()
                            {
                                *row_action = Some(QueueRowAction::SendToAi(req_id));
                            }
                            if !is_response
                                && let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    ActionTarget::ProxyRequest,
                                    plugin_actions,
                                    sel.is_some(),
                                    true,
                                )
                            {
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
                            .unwrap_or("不可变原始 Body — 仅允许编辑报文头");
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
                                    ui.text(if is_response {
                                        "响应头（可编辑）"
                                    } else {
                                        "请求头（可编辑）"
                                    })
                                    .text_sm()
                                    .muted();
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
                                            .menu_item("复制报文头")
                                            .icon(IconName::Copy)
                                            .clicked()
                                        {
                                            *row_action =
                                                Some(QueueRowAction::CopyText(head_copy.clone()));
                                        }
                                        if !is_response
                                            && let Some(inv) = show_plugin_menu_items(
                                                ui,
                                                ActionTarget::ProxyRequest,
                                                plugin_actions,
                                                sel.is_some(),
                                                true,
                                            )
                                        {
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
    if req.direction == InterceptDirection::Response {
        let status = req
            .status_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "RESP".to_owned());
        let summary = req
            .request_summary
            .as_deref()
            .unwrap_or(req.head_text.lines().next().unwrap_or(""));
        let default_port = if req.target.scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        let host_part = if req.target.port == default_port {
            format!("{}://{}", req.target.scheme, req.target.host)
        } else {
            format!(
                "{}://{}:{}",
                req.target.scheme, req.target.host, req.target.port
            )
        };
        return (status, format!("{host_part}  ·  {summary}"));
    }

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
