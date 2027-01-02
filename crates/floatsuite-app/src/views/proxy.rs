//! Burp-style `stream.proxy` Intercept view and reusable `@slot:proxy.*` visual settings
//! renderers embedded directly inside `~/.floatsuite/config/proxy.toml` (and `设置 -> 代理与 TLS`).

use std::collections::HashMap;
use std::sync::Arc;

use cpui::{Color, FileDialog, IconName, Tone, Ui};
use floatsuite_core::http_wire::{MAX_INLINE_EDIT_BYTES, RequestBody};
use floatsuite_core::proxy_rules::{
    DownstreamProxyKind, MatchReplaceRule, MatchReplaceScope, ProxyRuntimeRules,
    UpstreamProxyKind, extract_path_extension,
};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};
use floatsuite_proxy::{InterceptDirection, InterceptedRequest};

use crate::file_dialog::DialogPurpose;
use crate::state::{
    CaExportFormat, FloatSuiteApp, PayloadViewMode, ProxyRequestViewMode, ProxyState,
    SettingsSection,
};
use crate::views::file_editor::{
    AiContextAction, show_ai_context_submenu, show_http_pane_canvas_with_menu,
};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::response_render::{
    RenderContextMenu, RenderViewAction, RenderViewConfig, show_rendered_response,
};
use crate::views::{
    responsive_split_bounds, show_quiet_empty, status_tone, with_chrome_icons,
    with_toolbar_controls,
};

enum QueueRowAction {
    Select(u64),
    Forward(u64),
    DoInterceptResponse(u64),
    Drop(u64),
    DontInterceptHost(u64),
    DontInterceptExt(u64),
    ToggleMethod(u64),
    SendToRepeater(u64),
    ReplayViaBrowserConsole(u64),
    SendToBrowserConsole(u64),
    ForwardToDownstream(u64, Option<String>),
    SendToAi(u64),
    AiAction {
        req_id: u64,
        ai: AiContextAction,
    },
    CopyUrl(u64),
    CopyCurl(u64),
    CopyWsPayload(u64),
    CopyText(String),
    OpenInBrowser,
    ToggleExternalResources(bool),
    RunPluginAction {
        req_id: u64,
        target: ActionTarget,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
        head_only: bool,
        inv: PluginMenuInvocation,
    },
    ForwardAll,
    DropAll,
}

pub(crate) enum ProxySettingsAction {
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
    AddDownstream,
    ToggleDownstream(usize),
    SetDefaultDownstream(Option<String>),
    MoveDownstreamUp(usize),
    RemoveDownstream(usize),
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

/// Renders the Burp-style `stream.proxy` Intercept view.
pub fn show_proxy_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let mut toggle_proxy = false;
    let mut toggle_intercept = false;
    let mut forward_selected = false;
    let mut drop_selected = false;
    let mut open_proxy_settings = false;
    let mut open_browser_settings = false;
    let mut open_browser_console = false;
    let mut launch_browser_id: Option<Option<String>> = None;
    let mut rescan_browsers = false;
    let mut export_ca = false;
    let mut copy_proxy_cmd = false;
    let mut config_changed = false;
    let mut row_action: Option<QueueRowAction> = None;
    let mut settings_action: Option<ProxySettingsAction> = None;

    app.proxy.sync_proxy_cmd_display();
    let proxy_row_plugin_actions = app.plugin_actions_for_target(ActionTarget::Proxy);
    let proxy_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::ProxyRequest);
    let proxy_resp_plugin_actions = app.plugin_actions_for_target(ActionTarget::ProxyResponse);
    let downstream_menu = app.proxy.downstream_menu_snapshot();
    let running = app.proxy.running;
    let queue_len = app.proxy.queue.len();
    let queue_empty = queue_len == 0;
    // Extract only lightweight metadata — NEVER clone `InterceptedRequest` (up to 20 MiB)!
    let (
        selected_id,
        selected_is_request,
        selected_is_ws,
        selected_ext,
        selected_can_toggle_method,
    ) = match app.proxy.selected_request() {
        Some(r) => {
            let is_req = r.direction == InterceptDirection::Request;
            let is_ws = r.direction.is_ws();
            let ext = is_req
                .then(|| {
                    let path = r
                        .head_text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    extract_path_extension(path)
                })
                .flatten();
            let inline_ok = if app.proxy.editor_req_id == Some(r.id) {
                app.proxy.is_inline_editable()
            } else {
                matches!(&r.body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)
            };
            (Some(r.id), is_req, is_ws, ext, is_req && inline_ok)
        }
        None => (None, false, false, None, false),
    };
    let mut intercept_on = app.proxy.intercept_enabled;
    let has_workspace = app.workspace.is_some();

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
    let mut resp_intercept_val = app.proxy.rules.intercept.intercept_responses;
    let mut ignore_static_val = app.proxy.rules.intercept.ignore_static_assets;
    let divider_color = if is_dark {
        Color::hex(0x323947)
    } else {
        Color::hex(0xdce1ea)
    };

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // 1) Unified Winc top bar using responsive `ui.flow()` so 450-650px center panes never
        //    clip `停止代理`, `代理设置`, or `CA` buttons when both side panels are open.
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(12)
            .py(6)
            .gap_x(8)
            .gap_y(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                let mut switch_theme = ui.theme();
                switch_theme.font_size = 12.0;
                switch_theme.foreground = if app.proxy.intercept_enabled {
                    t.accent
                } else if is_dark {
                    Color::hex(0xb8c2d1)
                } else {
                    Color::hex(0x4b5563)
                };
                ui.with_theme(switch_theme, |ui| {
                    if ui
                        .switch(
                            &mut intercept_on,
                            if app.proxy.intercept_enabled {
                                "Intercept ON"
                            } else {
                                "Intercept OFF"
                            },
                        )
                        .aria_label("Proxy Intercept 开关")
                        .changed()
                    {
                        toggle_intercept = true;
                    }
                });

                if queue_empty {
                    ui.canvas(1, 14).pointer_events_none().paint(|p| {
                        p.rounded(cpui::Rect::new(0.0, 0.0, 1.0, 14.0), 0.5, divider_color);
                    });
                    crate::views::with_toolbar_controls(ui, |ui| {
                        ui.row().gap(10).items_center().children(|ui| {
                            if ui
                                .checkbox(&mut resp_intercept_val, "拦截响应")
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
                    });
                    if !app.proxy.rules.intercept.include_hosts.is_empty() {
                        ui.badge(format_args!(
                            "Scope: {}",
                            app.proxy.rules.intercept.include_hosts.len()
                        ))
                        .tone(Tone::Accent);
                    }
                    if upstream_active > 0 {
                        ui.badge(format_args!("上游: {upstream_active}"))
                            .tone(Tone::Success);
                    }
                    if mr_active > 0 {
                        ui.badge(format_args!("M&R: {mr_active}"))
                            .tone(Tone::Warning);
                    }
                    if !app.proxy.rules.tls_passthrough.is_empty() {
                        ui.badge(format_args!(
                            "TLS透传: {}",
                            app.proxy.rules.tls_passthrough.len()
                        ))
                        .tone(Tone::Neutral);
                    }
                }

                if !queue_empty {
                    if ui
                        .button("Forward")
                        .icon(IconName::ArrowRight)
                        .small()
                        .primary()
                        .clicked()
                    {
                        forward_selected = true;
                    }
                    if ui
                        .button("Drop")
                        .icon(IconName::Close)
                        .small()
                        .outline()
                        .clicked()
                    {
                        drop_selected = true;
                    }

                    // Burp-style Action dropdown menu (always wired: includes selected-item actions
                    // when a row is selected, plus Forward All / Drop All for the whole queue).
                    let action_btn = ui
                        .button("Action")
                        .icon_end(IconName::ChevronDown)
                        .small()
                        .outline()
                        .aria_label("Proxy Action 菜单")
                        .response();
                    ui.dropdown_menu(&action_btn).children(|ui| {
                        app.preview_webview_obscured = true;
                        if let Some(sel_id) = selected_id {
                            if selected_is_ws {
                                if ui.menu_item("Forward").icon(IconName::ArrowRight).clicked() {
                                    row_action = Some(QueueRowAction::Forward(sel_id));
                                }
                                if ui.menu_item("Drop").icon(IconName::Close).clicked() {
                                    row_action = Some(QueueRowAction::Drop(sel_id));
                                }
                                ui.menu_separator();
                                if ui.menu_item("复制载荷").icon(IconName::Copy).clicked() {
                                    row_action = Some(QueueRowAction::CopyWsPayload(sel_id));
                                }
                            } else {
                                if selected_is_request {
                                    if ui
                                        .menu_item("Do intercept → 拦截此请求的响应")
                                        .icon(IconName::ArrowLeft)
                                        .clicked()
                                    {
                                        row_action =
                                            Some(QueueRowAction::DoInterceptResponse(sel_id));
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
                                        .disabled(!selected_can_toggle_method)
                                        .clicked()
                                    {
                                        row_action = Some(QueueRowAction::ToggleMethod(sel_id));
                                    }
                                }
                                if ui
                                    .menu_item("保存为 Request")
                                    .icon(IconName::Send)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::SendToRepeater(sel_id));
                                }
                                if ui
                                    .menu_item("经 Browser Console 重放")
                                    .icon(IconName::FileCode)
                                    .clicked()
                                {
                                    row_action =
                                        Some(QueueRowAction::ReplayViaBrowserConsole(sel_id));
                                }
                                if ui
                                    .menu_item("发送到 console.browser")
                                    .icon(IconName::Globe)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::SendToBrowserConsole(sel_id));
                                }
                                if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                                    row_action = Some(QueueRowAction::CopyUrl(sel_id));
                                }
                                if ui.menu_item("复制为 cURL").icon(IconName::Copy).clicked() {
                                    row_action = Some(QueueRowAction::CopyCurl(sel_id));
                                }
                                if ui
                                    .menu_item("发送到 AI 助手")
                                    .icon(IconName::MessageSquare)
                                    .clicked()
                                {
                                    row_action = Some(QueueRowAction::SendToAi(sel_id));
                                }
                                let act_target = if selected_is_request {
                                    ActionTarget::Proxy
                                } else {
                                    ActionTarget::ProxyResponse
                                };
                                let act_list = if selected_is_request {
                                    &proxy_row_plugin_actions
                                } else {
                                    &proxy_resp_plugin_actions
                                };
                                if let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    act_target,
                                    act_list,
                                    false,
                                    true,
                                ) {
                                    row_action = Some(QueueRowAction::RunPluginAction {
                                        req_id: sel_id,
                                        target: act_target,
                                        selection: None,
                                        selection_range: None,
                                        head_only: false,
                                        inv,
                                    });
                                }
                            }
                            ui.menu_separator();
                        }
                        if ui.menu_item("Forward All").clicked() {
                            row_action = Some(QueueRowAction::ForwardAll);
                        }
                        if ui.menu_item("Drop All").clicked() {
                            row_action = Some(QueueRowAction::DropAll);
                        }
                    });

                    ui.badge(format_args!("队列 {queue_len}")).tone(Tone::Accent);
                }

                let compact_bar = ui.available_width() < 760.0;
                let addr_input = ui
                    .text_input(&mut app.proxy.listen_addr_input)
                    .placeholder("127.0.0.1:8080")
                    .mono()
                    .small()
                    .w(if compact_bar { 96 } else { 122 })
                    .aria_label("监听地址")
                    .response();
                if (addr_input.submitted() || addr_input.lost_focus())
                    && has_workspace
                    && app.global_dir.config.listen_addr != app.proxy.listen_addr_input.trim()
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

                // Burp-style "Open Browser" picker: lists all detected system GUI browsers
                // (Chrome / Edge / Brave / Chromium / Arc / Custom) pre-wired to FloatSuite proxy,
                // plus on-demand Moli headless engine status — collected lazily only while open.
                let browser_btn = ui
                    .button("打开浏览器")
                    .icon(IconName::Globe)
                    .icon_end(IconName::ChevronDown)
                    .small()
                    .outline()
                    .aria_label("打开代理浏览器菜单")
                    .tooltip("复用本机已安装的浏览器（独立临时配置，自动挂载 FloatSuite 代理并连接 console.browser）")
                    .response();
                ui.dropdown_menu(&browser_btn).children(|ui| {
                    app.preview_webview_obscured = true;
                    let preferred_browser = app.global_dir.config.browser.preferred_browser.trim();
                    let mut gui_count = 0usize;
                    for b in app.browser.detected.iter().filter(|b| b.supports_gui) {
                        let is_def = if preferred_browser.is_empty() {
                            gui_count == 0
                        } else {
                            b.id.eq_ignore_ascii_case(preferred_browser)
                        };
                        gui_count += 1;
                        let clicked = if is_def {
                            ui.menu_item(format_args!("{}（默认）", b.name))
                                .icon(IconName::Globe)
                                .clicked()
                        } else {
                            ui.menu_item(b.name.as_str())
                                .icon(IconName::Globe)
                                .clicked()
                        };
                        if clicked {
                            launch_browser_id = Some(Some(b.id.clone()));
                        }
                    }
                    if gui_count == 0
                        && ui
                            .menu_item("重新扫描本机浏览器")
                            .icon(IconName::Refresh)
                            .clicked()
                    {
                        rescan_browsers = true;
                    }
                    ui.menu_separator();
                    let console_item_label = if app.browser_console.connected {
                        "打开 console.browser（已连接 CDP）"
                    } else {
                        "打开 console.browser 控制台…"
                    };
                    if ui
                        .menu_item(console_item_label)
                        .icon(IconName::FileCode)
                        .clicked()
                    {
                        open_browser_console = true;
                    }
                    let moli_ver = app
                        .browser
                        .detected
                        .iter()
                        .find(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli)
                        .map(|b| b.version.as_deref().unwrap_or("已就绪"));
                    let moli_clicked = match moli_ver {
                        Some(v) => ui
                            .menu_item(format_args!("Moli 无头引擎：{v}"))
                            .icon(IconName::Sparkle)
                            .clicked(),
                        None => ui
                            .menu_item("下载 Moli 无头引擎（按需）...")
                            .icon(IconName::Sparkle)
                            .clicked(),
                    };
                    if moli_clicked {
                        open_browser_settings = true;
                    }
                    if ui
                        .menu_item("浏览器设置与自定义路径...")
                        .icon(IconName::Settings)
                        .clicked()
                    {
                        open_browser_settings = true;
                    }
                });

                // Live Browser Console status pill when a browser CDP session is connected
                if app.browser_console.connected {
                    let eng = if !app.browser_console.engine_label.trim().is_empty() {
                        app.browser_console.engine_label.trim()
                    } else {
                        "CDP"
                    };
                    let tab_short: String = app
                        .browser_console
                        .selected_target()
                        .map(|tg| {
                            let s = if !tg.title.trim().is_empty() {
                                tg.title.trim()
                            } else {
                                tg.url.trim()
                            };
                            let mut out = String::new();
                            for (i, ch) in s.chars().enumerate() {
                                if i >= 12 {
                                    out.push('…');
                                    break;
                                }
                                out.push(ch);
                            }
                            out
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_default();
                    let btn = if tab_short.is_empty() {
                        ui.button(format_args!("● {eng}"))
                    } else {
                        ui.button(format_args!("● {eng} · {tab_short}"))
                    };
                    if btn
                        .small()
                        .outline()
                        .aria_label("已连接 Browser Console")
                        .tooltip(format_args!(
                            "Browser Console 已连接（{}）· 点击打开 console.browser",
                            app.browser_console.cdp_http_url
                        ))
                        .clicked()
                    {
                        open_browser_console = true;
                    }
                }

                with_chrome_icons(ui, |ui| {
                    let settings_btn = if active_rules_count > 0 {
                        ui.button(format_args!("代理设置 ({active_rules_count})"))
                    } else {
                        ui.button("代理设置")
                    };
                    let settings_btn = settings_btn
                        .icon(IconName::Settings)
                        .small()
                        .ghost()
                        .aria_label("打开代理设置 proxy.toml")
                        .tooltip("打开 ~/.floatsuite/config/proxy.toml 配置上游代理、拦截过滤与 Match & Replace");
                    let settings_clicked = if compact_bar {
                        settings_btn.icon_only().clicked()
                    } else {
                        settings_btn.clicked()
                    };
                    if settings_clicked {
                        open_proxy_settings = true;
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
            });

        ui.separator();

        if let Some(err) = &app.proxy.last_error {
            ui.row().w_fill().px(12).py(6).children(|ui| {
                ui.alert(format_args!("{err}")).danger();
            });
        }

        // Secondary filter & active-rules strip only appears while queue actions occupy the top bar.
        if !queue_empty {
            ui.flow()
                .w_fill()
                .min_w(0)
                .px(12)
                .py(5)
                .gap_x(10)
                .gap_y(5)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    crate::views::with_toolbar_controls(ui, |ui| {
                        ui.row().gap(12).items_center().children(|ui| {
                            if ui
                                .checkbox(&mut resp_intercept_val, "拦截响应")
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
                    });
                    if !app.proxy.rules.intercept.include_hosts.is_empty() {
                        ui.badge(format_args!(
                            "Scope: {}",
                            app.proxy.rules.intercept.include_hosts.len()
                        ))
                        .tone(Tone::Accent);
                    }
                    if upstream_active > 0 {
                        ui.badge(format_args!("上游: {upstream_active}"))
                            .tone(Tone::Success);
                    }
                    if mr_active > 0 {
                        ui.badge(format_args!("M&R: {mr_active}"))
                            .tone(Tone::Warning);
                    }
                    if !app.proxy.rules.tls_passthrough.is_empty() {
                        ui.badge(format_args!(
                            "TLS透传: {}",
                            app.proxy.rules.tls_passthrough.len()
                        ))
                        .tone(Tone::Neutral);
                    }
                });
            ui.separator();
        }

        // 2) Adaptive body: calm single centered idle view when queue is empty; full Burp
        //    vertical split (Intercept Queue Table + Message Editor) once items arrive.
        if app.proxy.queue.is_empty() {
            let intercept_enabled = app.proxy.intercept_enabled;
            let rendered = app.proxy.rendered_stream_proxy(&app.ca_cert_display);
            ui.column()
                .fill()
                .center()
                .p(24)
                .gap(12)
                .bg(t.background)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Zap).size(15).text_color(if running {
                            t.accent
                        } else {
                            t.muted_foreground
                        });
                        ui.text(if !running {
                            "代理已停止 — 点击右上角「启动代理」开始捕获流量"
                        } else if intercept_enabled {
                            "等待拦截请求 — 命中代理的 HTTP/HTTPS 报文将在此实时显示"
                        } else {
                            "Intercept 已关闭 — 流量自动放行并记录至 history.flow"
                        })
                        .text_sm()
                        .muted();
                    });
                    ui.column()
                        .max_w(620)
                        .rounded(8)
                        .bg(table_header_bg)
                        .border(1.0, t.border)
                        .px(14)
                        .py(10)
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
                        .outline()
                        .clicked()
                    {
                        copy_proxy_cmd = true;
                    }
                });
        } else {
            let mut split = app.proxy.queue_split_size;
            ui.resizable(&mut split)
                .vertical()
                .min(130)
                .max(520)
                .min_rest(160)
                .first(|ui| {
                    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                        let queue_w = ui.available_width();
                        let show_time = queue_w >= 500.0;
                        let show_type = queue_w >= 430.0;
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(26)
                            .px(10)
                            .gap(8)
                            .items_center()
                            .overflow_hidden()
                            .bg(t.background)
                            .children(|ui| {
                                if show_time {
                                    ui.row().w(74).children(|ui| {
                                        ui.text("Time").text_size(11.5).muted();
                                    });
                                }
                                if show_type {
                                    ui.row().w(50).children(|ui| {
                                        ui.text("Type").text_size(11.5).muted();
                                    });
                                }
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

                        let queue_ref = &app.proxy.queue;
                        let editor_req_id = app.proxy.editor_req_id;
                        let editor_inline_editable = app.proxy.is_inline_editable();
                        let mut queue_menu_open = false;
                        ui.list(queue_ref.len())
                            .row_height(26)
                            .fill()
                            .show(|ui, idx| {
                                let req = &queue_ref[idx];
                                let req_id = req.id;
                                let is_selected = selected_id == Some(req_id);
                                let is_response = req.direction == InterceptDirection::Response;
                                let is_ws = req.direction.is_ws();
                                let row_fp = ProxyQueueRowFp {
                                    head_ptr: req.head_text.as_ptr() as usize,
                                    head_len: req.head_text.len(),
                                    status_code: req.status_code,
                                    wire_len: req.original_wire.len(),
                                };
                                let (method_or_status, url): (Arc<str>, Arc<str>) = ui.local_mut(
                                    "proxy_queue_row_cache",
                                    HashMap::<u64, (ProxyQueueRowFp, Arc<str>, Arc<str>)>::new,
                                    |cache| {
                                        if let Some((fp, m, u)) = cache.get(&req_id)
                                            && *fp == row_fp
                                        {
                                            return (Arc::clone(m), Arc::clone(u));
                                        }
                                        if cache.len() >= 512 {
                                            cache.clear();
                                        }
                                        let (m, u) = extract_method_and_url(req);
                                        let m: Arc<str> = Arc::from(m);
                                        let u: Arc<str> = Arc::from(u);
                                        cache.insert(req_id, (row_fp, Arc::clone(&m), Arc::clone(&u)));
                                        (m, u)
                                    },
                                );
                                let row_can_toggle_method = !is_response
                                    && !is_ws
                                    && if editor_req_id == Some(req_id) {
                                        editor_inline_editable
                                    } else {
                                        matches!(&req.body, RequestBody::Utf8(s) if s.len() <= MAX_INLINE_EDIT_BYTES)
                                    };
                                let proto = if is_ws {
                                    if req.target.scheme.eq_ignore_ascii_case("https")
                                        || req.target.scheme.eq_ignore_ascii_case("wss")
                                    {
                                        "WSS"
                                    } else {
                                        "WS"
                                    }
                                } else if req.target.scheme.eq_ignore_ascii_case("https") {
                                    "HTTPS"
                                } else {
                                    "HTTP"
                                };
                                let received_at_ms = req.received_at_ms;
                                let length = req.original_wire.len();
                                let col_color = if is_ws {
                                    match req.direction {
                                        InterceptDirection::WsClientToServer => t.accent,
                                        InterceptDirection::WsServerToClient => t.success,
                                        _ => t.muted_foreground,
                                    }
                                } else if is_response {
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
                                    let hovered = ui.local(("proxy_row_hover", req_id), || false);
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
                                        .min_w(0)
                                        .h(26)
                                        .px(10)
                                        .gap(8)
                                        .items_center()
                                        .overflow_hidden()
                                        .bg(bg)
                                        .children_with_response(|ui| {
                                            if show_time {
                                                ui.row().w(74).children(|ui| {
                                                    ui.text(TimeHmsDisplay(received_at_ms))
                                                        .text_size(11.5)
                                                        .mono()
                                                        .muted()
                                                        .tabular_nums(true);
                                                });
                                            }
                                            if show_type {
                                                ui.row().w(50).children(|ui| {
                                                    ui.text(proto).text_size(11.5).muted();
                                                });
                                            }
                                            ui.row().w(92).children(|ui| {
                                                match req.direction {
                                                    InterceptDirection::Response => {
                                                        ui.text("← Response")
                                                            .text_size(11.5)
                                                            .text_color(t.success);
                                                    }
                                                    InterceptDirection::WsClientToServer => {
                                                        ui.text("↑ WS C→S")
                                                            .text_size(11.5)
                                                            .text_color(t.accent);
                                                    }
                                                    InterceptDirection::WsServerToClient => {
                                                        ui.text("↓ WS S→C")
                                                            .text_size(11.5)
                                                            .text_color(t.success);
                                                    }
                                                    InterceptDirection::Request => {
                                                        ui.text("→ Request")
                                                            .text_size(11.5)
                                                            .muted();
                                                    }
                                                }
                                            });
                                            ui.row().w(66).children(|ui| {
                                                ui.text(method_or_status.as_ref())
                                                    .text_size(11.5)
                                                    .mono()
                                                    .text_color(col_color);
                                            });
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(url.as_ref())
                                                        .text_size(12.0)
                                                        .mono()
                                                        .truncate();
                                                });
                                            ui.row().w(68).justify_end().children(|ui| {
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

                                    // Unified Burp-style right-click context menu shared across
                                    // the queue row and every Request/Response/Hex/Binary pane.
                                    ui.context_menu(&resp).children(|ui| {
                                        queue_menu_open = true;
                                        let row_ext = if is_response || is_ws {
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
                                        let row_meta = ProxyMenuMeta {
                                            req_id,
                                            is_response,
                                            is_ws,
                                            ext: row_ext.as_deref(),
                                            can_toggle_method: row_can_toggle_method,
                                            downstreams: &downstream_menu,
                                        };
                                        render_proxy_item_menu_items(ui, &row_meta, &mut row_action);
                                        if !is_ws {
                                            let row_plugin_target = if is_response {
                                                ActionTarget::ProxyResponse
                                            } else {
                                                ActionTarget::Proxy
                                            };
                                            let row_plugin_list = if is_response {
                                                &proxy_resp_plugin_actions
                                            } else {
                                                &proxy_row_plugin_actions
                                            };
                                            if let Some(inv) = show_plugin_menu_items(
                                                ui,
                                                row_plugin_target,
                                                row_plugin_list,
                                                false,
                                                true,
                                            ) {
                                                row_action = Some(QueueRowAction::RunPluginAction {
                                                    req_id,
                                                    target: row_plugin_target,
                                                    selection: None,
                                                    selection_range: None,
                                                    head_only: false,
                                                    inv,
                                                });
                                            }
                                            if let Some(ai) =
                                                show_ai_context_submenu(ui, true, None, None, true)
                                            {
                                                row_action =
                                                    Some(QueueRowAction::AiAction { req_id, ai });
                                            }
                                        }
                                    });
                                });
                            });
                        if queue_menu_open {
                            app.preview_webview_obscured = true;
                        }
                    });
                })
                .second(|ui| {
                    show_intercept_request_pane(
                        app,
                        ui,
                        selected_ext.as_deref(),
                        selected_can_toggle_method,
                        &proxy_req_plugin_actions,
                        &proxy_resp_plugin_actions,
                        &downstream_menu,
                        &mut row_action,
                    );
                });
            app.proxy.queue_split_size = split;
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
            QueueRowAction::ReplayViaBrowserConsole(id) => {
                app.replay_intercept_via_browser_console(id);
            }
            QueueRowAction::SendToBrowserConsole(id) => {
                app.send_intercept_to_browser_console(id);
            }
            QueueRowAction::ForwardToDownstream(id, ds) => {
                app.forward_proxy_item_to_downstream(id, ds.as_deref());
            }
            QueueRowAction::SendToAi(id) => app.send_intercept_to_ai(id),
            QueueRowAction::AiAction { req_id, ai } => app.trigger_proxy_ai_action(req_id, ai),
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
            QueueRowAction::CopyWsPayload(id) => {
                let text = if app.proxy.editor_req_id == Some(id)
                    && app.proxy.editor_dirty
                    && app.proxy.is_inline_editable()
                {
                    Some(app.proxy.editor_unified.clone())
                } else {
                    app.proxy.queue.iter().find(|r| r.id == id).map(|req| {
                        let op = req
                            .ws_opcode
                            .unwrap_or(floatsuite_core::ws_wire::WsOpcode::Text);
                        match &req.body {
                            RequestBody::Utf8(s) => s.clone(),
                            RequestBody::RawBytes(b) => crate::views::ws_repeater::format_ws_payload(
                                op,
                                b,
                                crate::state::WsFramePayloadMode::Hex,
                            ),
                        }
                    })
                };
                if let Some(payload) = text {
                    app.clipboard.write_text(ui, &payload);
                    app.status_message = Some("已复制 WebSocket 帧载荷到剪贴板".to_owned());
                }
            }
            QueueRowAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            QueueRowAction::OpenInBrowser => {
                app.open_proxy_response_in_browser();
            }
            QueueRowAction::ToggleExternalResources(allow) => {
                app.preview_allow_external = allow;
            }
            QueueRowAction::RunPluginAction {
                req_id,
                target,
                selection,
                selection_range,
                head_only,
                inv,
            } => {
                app.trigger_proxy_plugin_action(
                    req_id,
                    target,
                    selection,
                    selection_range,
                    head_only,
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
    if open_proxy_settings {
        app.open_settings_tab(SettingsSection::Proxy);
    }
    if open_browser_settings {
        app.open_settings_tab(SettingsSection::Browser);
    }
    if open_browser_console {
        app.open_browser_console_tab();
    }
    if rescan_browsers {
        app.refresh_detected_browsers();
    }
    if let Some(browser_opt) = launch_browser_id
        && let Err(err) = app.launch_gui_browser_with_proxy(browser_opt.as_deref(), None, true)
    {
        app.proxy.last_error = Some(err);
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

pub(crate) fn apply_proxy_settings_action(app: &mut FloatSuiteApp, act: ProxySettingsAction) {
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
        ProxySettingsAction::AddDownstream => app.add_downstream_proxy_from_draft(),
        ProxySettingsAction::ToggleDownstream(idx) => {
            if let Some(r) = app.proxy.rules.downstreams.get_mut(idx) {
                r.enabled = !r.enabled;
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::SetDefaultDownstream(name) => {
            app.set_default_downstream(name);
        }
        ProxySettingsAction::MoveDownstreamUp(idx) => {
            if idx > 0 && idx < app.proxy.rules.downstreams.len() {
                app.proxy.rules.downstreams.swap(idx - 1, idx);
                app.sync_and_persist_proxy_rules();
            }
        }
        ProxySettingsAction::RemoveDownstream(idx) => {
            if idx < app.proxy.rules.downstreams.len() {
                let removed = app.proxy.rules.downstreams.remove(idx);
                if app
                    .proxy
                    .rules
                    .default_downstream
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case(&removed.name))
                {
                    app.proxy.rules.default_downstream = None;
                }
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

/// Renders `@slot:proxy.intercept_rules` inside `~/.floatsuite/config/proxy.toml` (and `设置 -> 代理与 TLS`).
pub(crate) fn show_proxy_intercept_rules_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let mut intercept_responses = proxy.rules.intercept.intercept_responses;
    let mut ignore_static = proxy.rules.intercept.ignore_static_assets;
    let mut intercept_ws_c2s = proxy.rules.intercept.intercept_ws_client_to_server;
    let mut intercept_ws_s2c = proxy.rules.intercept.intercept_ws_server_to_client;
    let mut strip_ws_deflate = proxy.rules.intercept.strip_ws_permessage_deflate;

    ui.column().w_fill().gap(10).children(|ui| {
        ui.flow().w_fill().gap(16).items_center().children(|ui| {
            if ui
                .switch(&mut intercept_responses, "全局拦截响应 (Intercept Responses)")
                .aria_label("全局拦截响应开关")
                .changed()
            {
                proxy.rules.intercept.intercept_responses = intercept_responses;
                *action = Some(ProxySettingsAction::RulesMutated);
            }
            if ui
                .switch(&mut ignore_static, "忽略静态资源 (.png/.css/.woff/...)")
                .aria_label("拦截忽略静态资源开关")
                .changed()
            {
                proxy.rules.intercept.ignore_static_assets = ignore_static;
                *action = Some(ProxySettingsAction::RulesMutated);
            }
            if ui
                .switch(&mut intercept_ws_c2s, "拦截 WebSocket 客户端→服务端 (C→S)")
                .aria_label("拦截 WS 客户端到服务端开关")
                .changed()
            {
                proxy.rules.intercept.intercept_ws_client_to_server = intercept_ws_c2s;
                *action = Some(ProxySettingsAction::RulesMutated);
            }
            if ui
                .switch(&mut intercept_ws_s2c, "拦截 WebSocket 服务端→客户端 (S→C)")
                .aria_label("拦截 WS 服务端到客户端开关")
                .changed()
            {
                proxy.rules.intercept.intercept_ws_server_to_client = intercept_ws_s2c;
                *action = Some(ProxySettingsAction::RulesMutated);
            }
            if ui
                .switch(&mut strip_ws_deflate, "剥离 WS 压缩扩展 (permessage-deflate)")
                .aria_label("剥离 WS 压缩扩展开关")
                .changed()
            {
                proxy.rules.intercept.strip_ws_permessage_deflate = strip_ws_deflate;
                *action = Some(ProxySettingsAction::RulesMutated);
            }
        });

        ui.separator();

        let include_hosts = &proxy.rules.intercept.include_hosts;
        let exclude_hosts = &proxy.rules.intercept.exclude_hosts;
        let exclude_exts = &proxy.rules.intercept.exclude_extensions;

        // Scope whitelist
        ui.column().w_fill().gap(6).children(|ui| {
            ui.text("仅拦截 Scope 白名单（留空表示拦截所有 Host，支持 *.target.com）")
                .text_size(11.5)
                .muted();
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                for (idx, host) in include_hosts.iter().enumerate() {
                    let dup_occ = include_hosts[..idx]
                        .iter()
                        .filter(|prev| prev.as_str() == host.as_str())
                        .count();
                    ui.key(("inc_host", host.as_str(), dup_occ), |ui| {
                        ui.row()
                            .px(8)
                            .py(2)
                            .gap(4)
                            .rounded(5)
                            .bg(t.surface)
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
                                        *action = Some(ProxySettingsAction::RemoveIncludeHost(idx));
                                    }
                                });
                            });
                    });
                }
                let inp = ui
                    .text_input(&mut proxy.new_include_host)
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
                    let dup_occ = exclude_hosts[..idx]
                        .iter()
                        .filter(|prev| prev.as_str() == host.as_str())
                        .count();
                    ui.key(("exc_host", host.as_str(), dup_occ), |ui| {
                        ui.row()
                            .px(8)
                            .py(2)
                            .gap(4)
                            .rounded(5)
                            .bg(t.surface)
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
                                        *action = Some(ProxySettingsAction::RemoveExcludeHost(idx));
                                    }
                                });
                            });
                    });
                }
                let inp = ui
                    .text_input(&mut proxy.new_exclude_host)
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
                    let dup_occ = exclude_exts[..idx]
                        .iter()
                        .filter(|prev| prev.as_str() == ext.as_str())
                        .count();
                    ui.key(("exc_ext", ext.as_str(), dup_occ), |ui| {
                        ui.row()
                            .px(8)
                            .py(2)
                            .gap(4)
                            .rounded(5)
                            .bg(t.surface)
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
                                        *action = Some(ProxySettingsAction::RemoveExcludeExt(idx));
                                    }
                                });
                            });
                    });
                }
                let inp = ui
                    .text_input(&mut proxy.new_exclude_ext)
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
}

/// Renders `@slot:proxy.upstream_proxies` inside `~/.floatsuite/config/proxy.toml`.
pub(crate) fn show_proxy_upstream_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let upstream_rules = &proxy.rules.upstream_proxies;

    ui.column().w_fill().gap(10).children(|ui| {
        ui.text("全局生效：Proxy、Request、AI 助手与插件的所有出站请求均按顺序首条命中路由（可配 Direct 放行本机/内网直连，即时生效）。")
            .text_size(11.5)
            .muted();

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
                let dup_occ = upstream_rules[..idx]
                    .iter()
                    .filter(|prev| {
                        prev.destination_host == rule.destination_host
                            && prev.kind == rule.kind
                            && prev.proxy_host == rule.proxy_host
                            && prev.proxy_port == rule.proxy_port
                            && prev.username == rule.username
                    })
                    .count();
                ui.key(
                    (
                        "upstream_rule",
                        rule.destination_host.as_str(),
                        rule.kind.label(),
                        rule.proxy_host.as_str(),
                        rule.proxy_port,
                        rule.username.as_str(),
                        dup_occ,
                    ),
                    |ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .px(8)
                        .py(6)
                        .gap(8)
                        .rounded(6)
                        .bg(t.surface)
                        .border(1.0, t.border)
                        .items_center()
                        .children(|ui| {
                            if ui
                                .switch(&mut en, "")
                                .aria_label(format_args!("启停上游规则 {idx}"))
                                .changed()
                            {
                                *action = Some(ProxySettingsAction::ToggleUpstream(idx));
                            }
                            ui.badge(rule.kind.label()).tone(match rule.kind {
                                UpstreamProxyKind::Direct => Tone::Neutral,
                                UpstreamProxyKind::Http => Tone::Accent,
                                UpstreamProxyKind::Socks5 => Tone::Success,
                            });
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .gap(6)
                                .items_center()
                                .overflow_hidden()
                                .children(|ui| {
                                    ui.text(format_args!("目标 {}", rule.destination_host))
                                        .text_size(12.0)
                                        .mono()
                                        .truncate();
                                    ui.text("→").text_size(11.5).muted();
                                    ui.text(format_args!("{target_str}"))
                                        .text_size(12.0)
                                        .mono()
                                        .muted()
                                        .truncate();
                                });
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
                                    *action = Some(ProxySettingsAction::MoveUpstreamUp(idx));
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
                                    *action = Some(ProxySettingsAction::RemoveUpstream(idx));
                                }
                            });
                        });
                });
            }
        }

        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            let mut submit_upstream = false;
            if ui
                .text_input(&mut proxy.new_upstream_dest)
                .placeholder("目标 Host (*)")
                .mono()
                .small()
                .w(120)
                .aria_label("上游规则目标 Host")
                .submitted()
            {
                submit_upstream = true;
            }
            ui.row().gap(2).items_center().children(|ui| {
                for kind in [
                    UpstreamProxyKind::Http,
                    UpstreamProxyKind::Socks5,
                    UpstreamProxyKind::Direct,
                ] {
                    let active = proxy.new_upstream_kind == kind;
                    let btn = if active {
                        ui.button(kind.label()).small().outline()
                    } else {
                        ui.button(kind.label()).small().ghost()
                    };
                    if btn
                        .aria_label(format_args!("上游协议 {}", kind.label()))
                        .clicked()
                    {
                        proxy.new_upstream_kind = kind;
                        if kind == UpstreamProxyKind::Socks5 && proxy.new_upstream_port == "7890" {
                            proxy.new_upstream_port = "1080".to_owned();
                        } else if kind == UpstreamProxyKind::Http
                            && proxy.new_upstream_port == "1080"
                        {
                            proxy.new_upstream_port = "7890".to_owned();
                        }
                    }
                }
            });
            if proxy.new_upstream_kind != UpstreamProxyKind::Direct {
                if ui
                    .text_input(&mut proxy.new_upstream_host)
                    .placeholder("127.0.0.1")
                    .mono()
                    .small()
                    .w(118)
                    .aria_label("上游代理主机")
                    .submitted()
                {
                    submit_upstream = true;
                }
                if ui
                    .text_input(&mut proxy.new_upstream_port)
                    .placeholder("7890")
                    .mono()
                    .small()
                    .w(68)
                    .aria_label("上游代理端口")
                    .submitted()
                {
                    submit_upstream = true;
                }
                if ui
                    .text_input(&mut proxy.new_upstream_user)
                    .placeholder("用户名(可选)")
                    .small()
                    .w(105)
                    .aria_label("上游代理用户名")
                    .submitted()
                {
                    submit_upstream = true;
                }
                if ui
                    .text_input(&mut proxy.new_upstream_pass)
                    .placeholder("密码(可选)")
                    .password()
                    .small()
                    .w(105)
                    .aria_label("上游代理密码")
                    .submitted()
                {
                    submit_upstream = true;
                }
            }
            if submit_upstream
                || ui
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
}

/// Lightweight snapshot of enabled downstream proxies for packet context menus.
#[derive(Debug, Clone, Default)]
pub(crate) struct DownstreamMenuSnapshot {
    pub default_name: Option<String>,
    pub enabled: Vec<(String, String)>,
}

impl DownstreamMenuSnapshot {
    pub(crate) fn from_rules(rules: &ProxyRuntimeRules) -> Self {
        let default_name = rules.resolve_default_downstream().map(|r| r.name.clone());
        let enabled = rules
            .enabled_downstreams()
            .into_iter()
            .map(|r| (r.name.clone(), r.display_addr()))
            .collect();
        Self {
            default_name,
            enabled,
        }
    }
}

/// Renders on-demand "发送到下游" item(s) in any packet context menu.
///
/// Returns:
/// - `Some(None)` when the user clicks the default downstream shortcut (`发送到下游 · <name>`).
/// - `Some(Some(name))` when the user chooses a specific named downstream.
/// - `None` when nothing was clicked (or when no enabled downstreams are configured).
pub(crate) fn show_downstream_forward_menu(
    ui: &mut Ui<'_>,
    snap: &DownstreamMenuSnapshot,
) -> Option<Option<String>> {
    if snap.enabled.is_empty() {
        return None;
    }
    let mut picked: Option<Option<String>> = None;
    if let Some(def) = snap.default_name.as_deref() {
        if ui
            .menu_item(format_args!("发送到下游 · {def}"))
            .icon(IconName::ExternalLink)
            .clicked()
        {
            picked = Some(None);
        }
        if snap.enabled.len() > 1 {
            ui.submenu("发送到指定下游")
                .icon(IconName::ExternalLink)
                .children(|ui| {
                    for (name, addr) in &snap.enabled {
                        let clicked = if name.eq_ignore_ascii_case(def) {
                            ui.menu_item(format_args!("{name}（默认） · {addr}")).clicked()
                        } else {
                            ui.menu_item(format_args!("{name} · {addr}")).clicked()
                        };
                        if clicked {
                            picked = Some(Some(name.clone()));
                        }
                    }
                });
        }
    } else {
        ui.submenu("发送到下游")
            .icon(IconName::ExternalLink)
            .children(|ui| {
                for (name, addr) in &snap.enabled {
                    if ui.menu_item(format_args!("{name} · {addr}")).clicked() {
                        picked = Some(Some(name.clone()));
                    }
                }
            });
    }
    picked
}

/// Renders `@slot:proxy.downstreams` inside `~/.floatsuite/config/proxy.toml`.
pub(crate) fn show_proxy_downstreams_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let downstreams = &proxy.rules.downstreams;
    let current_default = proxy
        .rules
        .default_downstream
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    ui.column().w_fill().gap(10).children(|ui| {
        ui.text("按需流转：不会自动镜像主代理流量，仅在报文右键「发送到下游」或插件调用 floatsuite.downstream.* 时转发到 Xray / Burp / Yak 等外部工具。")
            .text_size(11.5)
            .muted();

        // Optional default downstream selector (explicitly allows "无（不默认流转）")
        if !downstreams.is_empty() {
            const NONE_KEY: &str = "__none__";
            let mut option_pairs: Vec<(String, String)> =
                vec![(NONE_KEY.to_owned(), "无（不默认流转）".to_owned())];
            for rule in downstreams {
                if rule.is_valid() {
                    let label = if rule.enabled {
                        format!("{} · {}", rule.name, rule.display_addr())
                    } else {
                        format!("{}（已停用） · {}", rule.name, rule.display_addr())
                    };
                    option_pairs.push((rule.name.clone(), label));
                }
            }
            let active_key = current_default
                .and_then(|d| {
                    option_pairs
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(d))
                        .map(|(k, _)| k.as_str())
                })
                .unwrap_or(NONE_KEY);
            let options_ref: Vec<(&str, &str)> = option_pairs
                .iter()
                .map(|(k, l)| (k.as_str(), l.as_str()))
                .collect();
            let mut selected = active_key;
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(10)
                .children(|ui| {
                    ui.column().gap(2).children(|ui| {
                        ui.text("默认下游代理").text_size(12.5);
                        ui.text("可选：设为默认后报文右键显示一键快捷项；选「无」则不默认流转")
                            .text_size(11.0)
                            .muted();
                    });
                    if ui
                        .select(&mut selected, &options_ref)
                        .small()
                        .w(240)
                        .aria_label("默认下游代理")
                        .changed()
                    {
                        let next = if selected == NONE_KEY {
                            None
                        } else {
                            Some(selected.to_owned())
                        };
                        *action = Some(ProxySettingsAction::SetDefaultDownstream(next));
                    }
                });
        }

        if downstreams.is_empty() {
            ui.text("暂未配置下游代理（添加后可在报文右键和插件 SDK 中按需流转）")
                .text_size(11.5)
                .muted();
        } else {
            for (idx, rule) in downstreams.iter().enumerate() {
                let mut en = rule.enabled;
                let is_default = current_default
                    .is_some_and(|d| d.eq_ignore_ascii_case(&rule.name));
                let addr = rule.display_addr();
                ui.key(("downstream_rule", rule.name.as_str(), idx), |ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .px(8)
                        .py(6)
                        .gap(8)
                        .rounded(6)
                        .bg(t.surface)
                        .border(1.0, t.border)
                        .items_center()
                        .children(|ui| {
                            if ui
                                .switch(&mut en, "")
                                .aria_label(format_args!("启停下游代理 {}", rule.name))
                                .changed()
                            {
                                *action = Some(ProxySettingsAction::ToggleDownstream(idx));
                            }
                            ui.badge(rule.kind.label()).tone(match rule.kind {
                                DownstreamProxyKind::Http => Tone::Accent,
                                DownstreamProxyKind::Socks5 => Tone::Success,
                            });
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .gap(6)
                                .items_center()
                                .overflow_hidden()
                                .children(|ui| {
                                    ui.text(rule.name.as_str())
                                        .text_size(12.0)
                                        .mono()
                                        .truncate();
                                    if is_default {
                                        ui.badge("默认").tone(if rule.enabled {
                                            Tone::Accent
                                        } else {
                                            Tone::Neutral
                                        });
                                    }
                                    ui.text("→").text_size(11.5).muted();
                                    ui.text(addr.as_str())
                                        .text_size(12.0)
                                        .mono()
                                        .muted()
                                        .truncate();
                                    if !rule.note.is_empty() {
                                        ui.text(format_args!("· {}", rule.note))
                                            .text_size(11.0)
                                            .muted()
                                            .truncate();
                                    }
                                });
                            with_chrome_icons(ui, |ui| {
                                let pin_icon = if is_default {
                                    IconName::PinOff
                                } else {
                                    IconName::Pin
                                };
                                let pin_tip = if is_default {
                                    "取消默认下游"
                                } else {
                                    "设为默认下游"
                                };
                                if ui
                                    .button(pin_tip)
                                    .icon(pin_icon)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("{} {}", pin_tip, rule.name))
                                    .tooltip(pin_tip)
                                    .clicked()
                                {
                                    *action = Some(ProxySettingsAction::SetDefaultDownstream(
                                        if is_default {
                                            None
                                        } else {
                                            Some(rule.name.clone())
                                        },
                                    ));
                                }
                                if idx > 0
                                    && ui
                                        .button("上移")
                                        .icon(IconName::ArrowUp)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("上移下游代理 {}", rule.name))
                                        .tooltip("上移")
                                        .clicked()
                                {
                                    *action = Some(ProxySettingsAction::MoveDownstreamUp(idx));
                                }
                                if ui
                                    .button("删除")
                                    .icon(IconName::Trash)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("删除下游代理 {}", rule.name))
                                    .tooltip("删除下游代理")
                                    .clicked()
                                {
                                    *action = Some(ProxySettingsAction::RemoveDownstream(idx));
                                }
                            });
                        });
                });
            }
        }

        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            let mut submit_downstream = false;
            if ui
                .text_input(&mut proxy.new_downstream_name)
                .placeholder("名称 (如 xray)")
                .mono()
                .small()
                .w(118)
                .aria_label("下游代理名称")
                .submitted()
            {
                submit_downstream = true;
            }
            ui.row().gap(2).items_center().children(|ui| {
                for kind in [DownstreamProxyKind::Http, DownstreamProxyKind::Socks5] {
                    let active = proxy.new_downstream_kind == kind;
                    let btn = if active {
                        ui.button(kind.label()).small().outline()
                    } else {
                        ui.button(kind.label()).small().ghost()
                    };
                    if btn
                        .aria_label(format_args!("下游协议 {}", kind.label()))
                        .clicked()
                    {
                        proxy.new_downstream_kind = kind;
                        if kind == DownstreamProxyKind::Socks5
                            && proxy.new_downstream_port == "7777"
                        {
                            proxy.new_downstream_port = "1080".to_owned();
                        } else if kind == DownstreamProxyKind::Http
                            && proxy.new_downstream_port == "1080"
                        {
                            proxy.new_downstream_port = "7777".to_owned();
                        }
                    }
                }
            });
            if ui
                .text_input(&mut proxy.new_downstream_host)
                .placeholder("127.0.0.1")
                .mono()
                .small()
                .w(110)
                .aria_label("下游代理主机")
                .submitted()
            {
                submit_downstream = true;
            }
            if ui
                .text_input(&mut proxy.new_downstream_port)
                .placeholder("7777")
                .mono()
                .small()
                .w(66)
                .aria_label("下游代理端口")
                .submitted()
            {
                submit_downstream = true;
            }
            if ui
                .text_input(&mut proxy.new_downstream_user)
                .placeholder("用户名(可选)")
                .small()
                .w(96)
                .aria_label("下游代理用户名")
                .submitted()
            {
                submit_downstream = true;
            }
            if ui
                .text_input(&mut proxy.new_downstream_pass)
                .placeholder("密码(可选)")
                .password()
                .small()
                .w(96)
                .aria_label("下游代理密码")
                .submitted()
            {
                submit_downstream = true;
            }
            if ui
                .text_input(&mut proxy.new_downstream_note)
                .placeholder("备注(可选)")
                .small()
                .w(120)
                .aria_label("下游代理备注")
                .submitted()
            {
                submit_downstream = true;
            }
            if submit_downstream
                || ui
                    .button("添加下游")
                    .icon(IconName::Plus)
                    .small()
                    .primary()
                    .aria_label("添加下游代理")
                    .clicked()
            {
                *action = Some(ProxySettingsAction::AddDownstream);
            }
        });
    });
}

/// Renders `@slot:proxy.match_replace` inside `~/.floatsuite/config/proxy.toml`.
pub(crate) fn show_proxy_match_replace_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let mr_rules = &proxy.rules.match_replace;

    ui.column().w_fill().gap(10).children(|ui| {
        ui.text("支持 * 通配；Header 规则 Match 留空=新增 Header，Replace 留空=删除匹配 Header。")
            .text_size(11.5)
            .muted();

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
                let dup_occ = mr_rules[..idx]
                    .iter()
                    .filter(|prev| {
                        prev.scope == rule.scope
                            && prev.match_pattern == rule.match_pattern
                            && prev.replace == rule.replace
                            && prev.comment == rule.comment
                    })
                    .count();
                ui.key(
                    (
                        "mr_rule",
                        rule.scope.label(),
                        rule.match_pattern.as_str(),
                        rule.replace.as_str(),
                        rule.comment.as_str(),
                        dup_occ,
                    ),
                    |ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .px(8)
                        .py(6)
                        .gap(8)
                        .rounded(6)
                        .bg(t.surface)
                        .border(1.0, t.border)
                        .items_center()
                        .children(|ui| {
                            if ui
                                .switch(&mut en, "")
                                .aria_label(format_args!("启停替换规则 {idx}"))
                                .changed()
                            {
                                *action = Some(ProxySettingsAction::ToggleMatchReplace(idx));
                            }
                            ui.badge(rule.scope.label()).tone(Tone::Accent);
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .gap(6)
                                .items_center()
                                .overflow_hidden()
                                .children(|ui| {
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
                                            .muted()
                                            .truncate();
                                    }
                                });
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
                                    *action = Some(ProxySettingsAction::RemoveMatchReplace(idx));
                                }
                            });
                        });
                });
            }
        }

        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            for scope in MatchReplaceScope::ALL {
                let active = proxy.new_mr_scope == scope;
                let btn = if active {
                    ui.button(scope.label()).small().outline()
                } else {
                    ui.button(scope.label()).small().ghost()
                };
                if btn.clicked() {
                    proxy.new_mr_scope = scope;
                }
            }
        });
        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            let mut submit_mr = false;
            if ui
                .text_input(&mut proxy.new_mr_match)
                .placeholder("Match (如 User-Agent:*，留空=新增)")
                .mono()
                .small()
                .w(230)
                .aria_label("Match 匹配规则")
                .submitted()
            {
                submit_mr = true;
            }
            if ui
                .text_input(&mut proxy.new_mr_replace)
                .placeholder("Replace (留空=删除)")
                .mono()
                .small()
                .w(230)
                .aria_label("Replace 替换内容")
                .submitted()
            {
                submit_mr = true;
            }
            if ui
                .text_input(&mut proxy.new_mr_comment)
                .placeholder("备注")
                .small()
                .w(110)
                .aria_label("替换规则备注")
                .submitted()
            {
                submit_mr = true;
            }
            if submit_mr
                || ui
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
}

/// Renders `@slot:proxy.tls_passthrough` inside `~/.floatsuite/config/proxy.toml`.
pub(crate) fn show_proxy_tls_passthrough_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let tls_passthrough = &proxy.rules.tls_passthrough;

    ui.column().w_fill().gap(6).children(|ui| {
        ui.text("TLS Pass-Through（SSL Pinning 直接透传，支持 *.apple.com 或 host:port）")
            .text_size(11.5)
            .muted();
        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            for (idx, pat) in tls_passthrough.iter().enumerate() {
                let dup_occ = tls_passthrough[..idx]
                    .iter()
                    .filter(|prev| prev.as_str() == pat.as_str())
                    .count();
                ui.key(("tls_pt", pat.as_str(), dup_occ), |ui| {
                    ui.row()
                        .px(8)
                        .py(2)
                        .gap(4)
                        .rounded(5)
                        .bg(t.surface)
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
                                    *action = Some(ProxySettingsAction::RemoveTlsPassthrough(idx));
                                }
                            });
                        });
                });
            }
            let inp = ui
                .text_input(&mut proxy.new_tls_passthrough)
                .placeholder("*.apple.com")
                .mono()
                .small()
                .w(180)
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
}

/// Renders `@slot:proxy.host_overrides` inside `~/.floatsuite/config/proxy.toml`.
pub(crate) fn show_proxy_host_overrides_slot(
    proxy: &mut ProxyState,
    ui: &mut Ui<'_>,
    action: &mut Option<ProxySettingsAction>,
) {
    let t = ui.theme();
    let host_overrides = &proxy.rules.host_overrides;

    ui.column().w_fill().gap(8).children(|ui| {
        ui.text("全局生效：不修改系统 /etc/hosts，Proxy、Request、AI 与插件直连均解析到指定 IP（保留 TLS SNI）")
            .text_size(11.5)
            .muted();
        for (idx, rule) in host_overrides.iter().enumerate() {
            let mut en = rule.enabled;
            let dup_occ = host_overrides[..idx]
                .iter()
                .filter(|prev| prev.host == rule.host && prev.ip == rule.ip)
                .count();
            ui.key(("host_ov", rule.host.as_str(), rule.ip.as_str(), dup_occ), |ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .overflow_hidden()
                    .px(8)
                    .py(5)
                    .gap(6)
                    .rounded(6)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .items_center()
                    .children(|ui| {
                        if ui
                            .switch(&mut en, "")
                            .aria_label(format_args!("启停 Host 映射 {idx}"))
                            .changed()
                        {
                            *action = Some(ProxySettingsAction::ToggleHostOverride(idx));
                        }
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .overflow_hidden()
                            .children(|ui| {
                                ui.text(format_args!("{} → {}", rule.host, rule.ip))
                                    .text_size(11.5)
                                    .mono()
                                    .truncate();
                            });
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
                                *action = Some(ProxySettingsAction::RemoveHostOverride(idx));
                            }
                        });
                    });
            });
        }
        ui.flow().w_fill().gap(6).items_center().children(|ui| {
            let mut submit_host = false;
            if ui
                .text_input(&mut proxy.new_host_override_host)
                .placeholder("api.target.com")
                .mono()
                .small()
                .w(180)
                .aria_label("映射域名")
                .submitted()
            {
                submit_host = true;
            }
            if ui
                .text_input(&mut proxy.new_host_override_ip)
                .placeholder("127.0.0.1")
                .mono()
                .small()
                .w(130)
                .aria_label("映射目标 IP")
                .submitted()
            {
                submit_host = true;
            }
            if submit_host
                || ui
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
}

struct WireBytesDisplay(usize);

impl std::fmt::Display for WireBytesDisplay {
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProxyQueueRowFp {
    head_ptr: usize,
    head_len: usize,
    status_code: Option<u16>,
    wire_len: usize,
}

struct TimeHmsDisplay(i64);

impl std::fmt::Display for TimeHmsDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 <= 0 {
            return f.write_str("--:--:--");
        }
        let total_secs = (self.0 / 1000).rem_euclid(86_400);
        let h = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        let s = total_secs % 60;
        write!(f, "{h:02}:{m:02}:{s:02}")
    }
}

struct ProxyMenuMeta<'a> {
    req_id: u64,
    is_response: bool,
    is_ws: bool,
    ext: Option<&'a str>,
    can_toggle_method: bool,
    downstreams: &'a DownstreamMenuSnapshot,
}

/// Shared Burp-style Proxy context menu items rendered identically on queue rows AND every
/// Request / Response / Hex / Binary pane inside the Proxy tab.
fn render_proxy_item_menu_items(
    ui: &mut Ui<'_>,
    meta: &ProxyMenuMeta<'_>,
    row_action: &mut Option<QueueRowAction>,
) {
    let req_id = meta.req_id;
    if ui.menu_item("Forward").icon(IconName::ArrowRight).clicked() {
        *row_action = Some(QueueRowAction::Forward(req_id));
    }
    if meta.is_ws {
        if ui.menu_item("Drop").icon(IconName::Close).clicked() {
            *row_action = Some(QueueRowAction::Drop(req_id));
        }
        ui.menu_separator();
        if ui.menu_item("复制载荷").icon(IconName::Copy).clicked() {
            *row_action = Some(QueueRowAction::CopyWsPayload(req_id));
        }
        ui.menu_separator();
        if ui.menu_item("Forward All").clicked() {
            *row_action = Some(QueueRowAction::ForwardAll);
        }
        if ui.menu_item("Drop All").clicked() {
            *row_action = Some(QueueRowAction::DropAll);
        }
        return;
    }
    if !meta.is_response
        && ui
            .menu_item("Do intercept → 拦截此请求的响应")
            .icon(IconName::ArrowLeft)
            .clicked()
    {
        *row_action = Some(QueueRowAction::DoInterceptResponse(req_id));
    }
    if ui.menu_item("Drop").icon(IconName::Close).clicked() {
        *row_action = Some(QueueRowAction::Drop(req_id));
    }
    if !meta.is_response {
        ui.menu_separator();
        if ui
            .menu_item("Don't intercept → 此 Host")
            .icon(IconName::EyeOff)
            .clicked()
        {
            *row_action = Some(QueueRowAction::DontInterceptHost(req_id));
        }
        if let Some(ext) = meta.ext
            && ui
                .menu_item(format_args!("Don't intercept → .{ext} 后缀"))
                .icon(IconName::Filter)
                .clicked()
        {
            *row_action = Some(QueueRowAction::DontInterceptExt(req_id));
        }
        if ui
            .menu_item("切换请求方法 (GET ↔ POST)")
            .icon(IconName::Refresh)
            .disabled(!meta.can_toggle_method)
            .clicked()
        {
            *row_action = Some(QueueRowAction::ToggleMethod(req_id));
        }
    }
    ui.menu_separator();
    if ui.menu_item("保存为 Request").icon(IconName::Send).clicked() {
        *row_action = Some(QueueRowAction::SendToRepeater(req_id));
    }
    if ui
        .menu_item("经 Browser Console 重放")
        .icon(IconName::FileCode)
        .clicked()
    {
        *row_action = Some(QueueRowAction::ReplayViaBrowserConsole(req_id));
    }
    if ui
        .menu_item("发送到 console.browser")
        .icon(IconName::Globe)
        .clicked()
    {
        *row_action = Some(QueueRowAction::SendToBrowserConsole(req_id));
    }
    if let Some(ds) = show_downstream_forward_menu(ui, meta.downstreams) {
        *row_action = Some(QueueRowAction::ForwardToDownstream(req_id, ds));
    }
    if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
        *row_action = Some(QueueRowAction::CopyUrl(req_id));
    }
    if ui.menu_item("复制为 cURL").icon(IconName::Copy).clicked() {
        *row_action = Some(QueueRowAction::CopyCurl(req_id));
    }
    ui.menu_separator();
    if ui.menu_item("Forward All").clicked() {
        *row_action = Some(QueueRowAction::ForwardAll);
    }
    if ui.menu_item("Drop All").clicked() {
        *row_action = Some(QueueRowAction::DropAll);
    }
}

#[allow(clippy::too_many_arguments)]
fn show_intercept_request_pane(
    app: &mut FloatSuiteApp,
    ui: &mut Ui<'_>,
    selected_ext: Option<&str>,
    selected_can_toggle_method: bool,
    plugin_actions: &[ResolvedPluginMenuAction],
    resp_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    row_action: &mut Option<QueueRowAction>,
) {
    let t = ui.theme();
    // Extract strictly lightweight Copy metadata — NEVER clone `InterceptedRequest` (up to 20 MiB)!
    let Some((
        req_id,
        direction,
        status_code,
        was_chunked,
        body_decompressed,
        wire_len,
        ws_opcode,
        ws_head_summary,
    )) = app.proxy.selected_request().map(|r| {
        let ws_summary = if r.direction.is_ws() {
            let ws_scheme = if r.target.scheme.eq_ignore_ascii_case("https")
                || r.target.scheme.eq_ignore_ascii_case("wss")
            {
                "wss"
            } else {
                "ws"
            };
            let path = r.ws_path.as_deref().unwrap_or("/");
            let summary = match r.ws_connection_id {
                Some(cid) => {
                    format!("{ws_scheme}://{}:{}{path} · Conn #{cid}", r.target.host, r.target.port)
                }
                None => format!("{ws_scheme}://{}:{}{path}", r.target.host, r.target.port),
            };
            Some(summary)
        } else {
            None
        };
        (
            r.id,
            r.direction,
            r.status_code.unwrap_or(0),
            r.was_chunked,
            r.body_decompressed,
            r.original_wire.len(),
            r.ws_opcode,
            ws_summary,
        )
    })
    else {
        ui.column().fill().center().bg(t.background).children(|ui| {
            ui.text("选择上方拦截队列中的请求、响应或 WebSocket 帧以查看、编辑、放行或丢弃")
                .text_sm()
                .muted();
        });
        return;
    };
    let is_response = direction == InterceptDirection::Response;
    let is_ws = direction.is_ws();

    if is_ws {
        let inline_editable = app.proxy.is_inline_editable();
        let opcode_label = ws_opcode.map(|o| o.label()).unwrap_or("Frame");
        let dir_badge = match direction {
            InterceptDirection::WsClientToServer => ("↑ WS C→S", Tone::Accent),
            _ => ("↓ WS S→C", Tone::Success),
        };
        let ws_menu_meta = ProxyMenuMeta {
            req_id,
            is_response: false,
            is_ws: true,
            ext: None,
            can_toggle_method: false,
            downstreams,
        };
        ui.column()
            .fill()
            .min_w(0)
            .min_h(0)
            .bg(t.background)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h(34)
                    .px(10)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .bg(t.background)
                    .children(|ui| {
                        ui.badge(dir_badge.0).tone(dir_badge.1);
                        ui.badge(opcode_label).tone(Tone::Neutral);
                        if let Some(summary) = &ws_head_summary {
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .items_center()
                                .overflow_hidden()
                                .children(|ui| {
                                    ui.text(summary.as_str())
                                        .mono()
                                        .text_size(11.5)
                                        .muted()
                                        .truncate();
                                });
                        } else {
                            ui.spacer();
                        }
                        ui.text(format_args!("{wire_len} B"))
                            .mono()
                            .text_size(11.0)
                            .muted()
                            .tabular_nums(true);
                    });
                ui.separator();
                if inline_editable {
                    ui.column().fill().p(10).children(|ui| {
                        let resp = ui
                            .textarea(&mut app.proxy.editor_unified)
                            .mono()
                            .w_fill()
                            .h_fill()
                            .aria_label("WebSocket 拦截帧载荷编辑")
                            .response();
                        if resp.changed() {
                            app.proxy.editor_dirty = true;
                        }
                        ui.context_menu(&resp).children(|ui| {
                            render_proxy_item_menu_items(ui, &ws_menu_meta, row_action);
                        });
                    });
                } else {
                    if app.proxy.hex_dirty {
                        let bytes = match &app.proxy.editor_body {
                            RequestBody::RawBytes(b) => b.as_slice(),
                            RequestBody::Utf8(s) => s.as_bytes(),
                        };
                        app.proxy.hex_text = crate::views::ws_repeater::format_ws_payload(
                            ws_opcode.unwrap_or(floatsuite_core::ws_wire::WsOpcode::Binary),
                            bytes,
                            crate::state::WsFramePayloadMode::Hex,
                        );
                        app.proxy.hex_dirty = false;
                    }
                    ui.scroll().fill().children(|ui| {
                        ui.column().w_fill().p(10).gap(6).children(|ui| {
                            if let Some(notice) = &app.proxy.editor_body_notice {
                                ui.alert(format_args!("{notice}")).warning();
                            }
                            let resp = ui
                                .text(app.proxy.hex_text.as_str())
                                .mono()
                                .text_size(12.0)
                                .response();
                            ui.context_menu(&resp).children(|ui| {
                                render_proxy_item_menu_items(ui, &ws_menu_meta, row_action);
                            });
                        });
                    });
                }
            });
        return;
    }

    let menu_meta = ProxyMenuMeta {
        req_id,
        is_response,
        is_ws: false,
        ext: selected_ext,
        can_toggle_method: selected_can_toggle_method,
        downstreams,
    };

    let inline_editable = app.proxy.is_inline_editable();
    let native_webview_available = app.preview_webview.is_available(ui);
    let allow_external = app.preview_allow_external;
    let base_url = app.proxy.response_base_url();

    if is_response {
        // Proportional 50/50 dual-pane layout matching Repeater (`Request` left | `Response` right),
        // smoothly rebalancing when the AI sidebar toggles or the window narrows.
        let avail_w = ui.available_width();
        let (mut split_w, min_pane, max_first) =
            responsive_split_bounds(avail_w, app.proxy.resp_split_ratio);
        let before_w = split_w;
        let mut assoc_view_changed = false;
        let mut resp_view_changed = false;
        let mut webview_slot = None;
        let clipboard = &app.clipboard;
        let proxy = &mut app.proxy;

        ui.resizable(&mut split_w)
            .min(min_pane)
            .max(max_first)
            .min_rest(min_pane)
            .first(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    let req_w = ui.available_width();
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(32)
                        .px(10)
                        .gap(6)
                        .items_center()
                        .overflow_hidden()
                        .bg(t.background)
                        .children(|ui| {
                            ui.text("Request").text_size(12.0);
                            if req_w >= 260.0 {
                                ui.text("只读").text_size(11.0).muted();
                            }
                            ui.spacer();
                            if ui
                                .segmented(&mut proxy.assoc_req_view)
                                .small()
                                .aria_label("拦截关联请求视图模式")
                                .children(|g| {
                                    g.item(PayloadViewMode::Raw, "Raw");
                                    g.item(PayloadViewMode::Pretty, "Pretty");
                                })
                            {
                                assoc_view_changed = true;
                            }
                        });
                    ui.separator();

                    if proxy.assoc_req_display.is_empty() {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(ui, IconName::Send, "无关联请求内容");
                        });
                    } else {
                        let out = show_http_pane_canvas_with_menu(
                            &mut proxy.assoc_req_canvas,
                            &mut proxy.assoc_req_display,
                            "拦截关联请求报文",
                            true,
                            "复制请求报文",
                            None,
                            ActionTarget::ProxyRequest,
                            plugin_actions,
                            clipboard,
                            ui,
                            |ui| {
                                ui.menu_separator();
                                render_proxy_item_menu_items(ui, &menu_meta, row_action);
                            },
                        );
                        if out.send_to_repeater_clicked {
                            *row_action = Some(QueueRowAction::SendToRepeater(req_id));
                        }
                        if let Some(ai) = out.ai_action {
                            *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                        }
                        if let Some((inv, selection)) = out.plugin_action {
                            *row_action = Some(QueueRowAction::RunPluginAction {
                                req_id,
                                target: ActionTarget::ProxyRequest,
                                selection,
                                selection_range: None,
                                head_only: false,
                                inv,
                            });
                        }
                    }
                });
            })
            .second(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    let resp_w = ui.available_width();
                    let code = status_code;
                    // Cumulative remaining-width budget so optional badges never clip `Raw|Pretty|Render`.
                    let base_fixed_w = 20.0 + 58.0 + if code > 0 { 40.0 } else { 0.0 } + 160.0 + 24.0;
                    let mut budget = (resp_w - base_fixed_w).max(0.0);
                    let use_full_cl = budget >= 78.0;
                    budget = (budget - if use_full_cl { 78.0 } else { 48.0 }).max(0.0);
                    let show_dirty = proxy.editor_dirty && budget >= 56.0;
                    if show_dirty {
                        budget -= 56.0;
                    }
                    let show_decompressed = body_decompressed && budget >= 56.0;
                    if show_decompressed {
                        budget -= 56.0;
                    }
                    let show_wire_len = budget >= 60.0;
                    if show_wire_len {
                        budget -= 60.0;
                    }
                    let show_chunked = was_chunked && budget >= 70.0;

                    let mut render_resp_hdr = |ui: &mut Ui<'_>, use_spacer: bool| {
                        ui.text("Response").text_size(12.0);
                        if code > 0 {
                            ui.badge(format_args!("{code}")).tone(status_tone(code));
                        }
                        if show_wire_len {
                            ui.text(WireBytesDisplay(wire_len))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                        }
                        if show_chunked {
                            ui.badge("chunked").tone(Tone::Neutral);
                        }
                        if show_decompressed {
                            ui.badge("已解压").tone(Tone::Accent);
                        }
                        if show_dirty {
                            ui.badge("已修改").warning();
                        }
                        if use_spacer {
                            ui.spacer();
                        }
                        with_toolbar_controls(ui, |ui| {
                            let cl_label = if use_full_cl { "Auto CL" } else { "CL" };
                            ui.checkbox(&mut proxy.auto_content_length, cl_label)
                                .aria_label("Proxy Auto Content-Length")
                                .tooltip("自动重算 Content-Length");
                        });
                        if ui
                            .segmented(&mut proxy.response_view)
                            .small()
                            .aria_label("拦截报文视图模式")
                            .children(|g| {
                                g.item(PayloadViewMode::Raw, "Raw");
                                g.item(PayloadViewMode::Pretty, "Pretty");
                                g.item(PayloadViewMode::Render, "Render");
                            })
                        {
                            resp_view_changed = true;
                        }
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

                    match proxy.response_view {
                        PayloadViewMode::Raw => {
                            if inline_editable {
                                let out = show_http_pane_canvas_with_menu(
                                    &mut proxy.editor_canvas,
                                    &mut proxy.editor_unified,
                                    "拦截响应报文",
                                    false,
                                    "复制响应报文",
                                    None,
                                    ActionTarget::ProxyResponse,
                                    resp_plugin_actions,
                                    clipboard,
                                    ui,
                                    |ui| {
                                        ui.menu_separator();
                                        render_proxy_item_menu_items(ui, &menu_meta, row_action);
                                    },
                                );
                                if out.edited {
                                    proxy.editor_dirty = true;
                                    proxy.pretty_dirty = true;
                                    proxy.hex_dirty = true;
                                    proxy.resp_rendered_dirty = true;
                                }
                                if out.send_to_repeater_clicked {
                                    *row_action = Some(QueueRowAction::SendToRepeater(req_id));
                                }
                                if let Some(ai) = out.ai_action {
                                    *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                                }
                                if let Some((inv, selection)) = out.plugin_action {
                                    *row_action = Some(QueueRowAction::RunPluginAction {
                                        req_id,
                                        target: ActionTarget::ProxyResponse,
                                        selection,
                                        selection_range: out.plugin_selection_range,
                                        head_only: false,
                                        inv,
                                    });
                                }
                            } else {
                                show_split_binary_editor(
                                    proxy,
                                    &menu_meta,
                                    resp_plugin_actions,
                                    clipboard,
                                    ui,
                                    row_action,
                                );
                            }
                        }
                        PayloadViewMode::Pretty => {
                            proxy.sync_pretty_preview();
                            if let Some(notice) = &proxy.pretty_notice {
                                ui.row().w_fill().px(10).pt(8).children(|ui| {
                                    ui.alert(format_args!("{notice}")).warning();
                                });
                            }
                            let out = show_http_pane_canvas_with_menu(
                                &mut proxy.pretty_canvas,
                                &mut proxy.pretty_text,
                                "拦截响应 Pretty 视图",
                                true,
                                "复制响应报文",
                                None,
                                ActionTarget::ProxyResponse,
                                resp_plugin_actions,
                                clipboard,
                                ui,
                                |ui| {
                                    ui.menu_separator();
                                    render_proxy_item_menu_items(ui, &menu_meta, row_action);
                                },
                            );
                            if out.send_to_repeater_clicked {
                                *row_action = Some(QueueRowAction::SendToRepeater(req_id));
                            }
                            if let Some(ai) = out.ai_action {
                                *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                            }
                            if let Some((inv, selection)) = out.plugin_action {
                                *row_action = Some(QueueRowAction::RunPluginAction {
                                    req_id,
                                    target: ActionTarget::ProxyResponse,
                                    selection,
                                    selection_range: None,
                                    head_only: false,
                                    inv,
                                });
                            }
                        }
                        PayloadViewMode::Render | PayloadViewMode::Sse => {
                            proxy.sync_resp_rendered();
                            if let Some(rendered) = proxy.resp_rendered.as_ref() {
                                let outcome = show_rendered_response(
                                    rendered,
                                    RenderViewConfig {
                                        base_url: base_url.as_deref(),
                                        allow_external,
                                        native_webview_available,
                                        content_key_salt: 0x5052_4F58_u64 ^ req_id,
                                        context_menu: Some(RenderContextMenu {
                                            send_to_repeater_label: "保存为 Request",
                                            plugin_target: ActionTarget::ProxyResponse,
                                            plugin_actions: resp_plugin_actions,
                                        }),
                                    },
                                    ui,
                                );
                                webview_slot = if outcome.menu_open {
                                    None
                                } else {
                                    outcome.webview_slot
                                };
                                if let Some(ev) = outcome.action {
                                    match ev {
                                        RenderViewAction::OpenInBrowser => {
                                            *row_action = Some(QueueRowAction::OpenInBrowser);
                                        }
                                        RenderViewAction::CopyText(text, _) => {
                                            *row_action = Some(QueueRowAction::CopyText(text));
                                        }
                                        RenderViewAction::ToggleExternalResources(allow) => {
                                            *row_action =
                                                Some(QueueRowAction::ToggleExternalResources(allow));
                                        }
                                        RenderViewAction::SendToRepeater => {
                                            *row_action =
                                                Some(QueueRowAction::SendToRepeater(req_id));
                                        }
                                        RenderViewAction::AiAction(ai) => {
                                            *row_action =
                                                Some(QueueRowAction::AiAction { req_id, ai });
                                        }
                                        RenderViewAction::RunPluginAction(inv) => {
                                            *row_action = Some(QueueRowAction::RunPluginAction {
                                                req_id,
                                                target: ActionTarget::ProxyResponse,
                                                selection: None,
                                                selection_range: None,
                                                head_only: false,
                                                inv,
                                            });
                                        }
                                    }
                                }
                            } else {
                                ui.column().fill().center().children(|ui| {
                                    show_quiet_empty(ui, IconName::Eye, "正在准备渲染预览…");
                                });
                            }
                        }
                    }
                });
            });

        if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
            proxy.resp_split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
        }
        if assoc_view_changed {
            proxy.sync_assoc_req_display();
        }
        if resp_view_changed {
            match proxy.response_view {
                PayloadViewMode::Pretty => proxy.sync_pretty_preview(),
                PayloadViewMode::Render => proxy.sync_resp_rendered(),
                PayloadViewMode::Raw | PayloadViewMode::Sse => {}
            }
        }
        if webview_slot.is_some() {
            app.preview_webview_slot = webview_slot;
        }
        return;
    }

    // Intercepted Request pane: single full-bleed editor matching Repeater Request styling
    let clipboard = &app.clipboard;
    let proxy = &mut app.proxy;
    let mut req_view_changed = false;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        let req_w = ui.available_width();
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(10)
            .py(4)
            .gap_x(6)
            .gap_y(4)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                ui.text("Request").text_size(12.0);
                if was_chunked && req_w >= 560.0 {
                    ui.badge("chunked").tone(Tone::Neutral);
                }
                if (proxy.editor_dirty || proxy.editor_target_dirty) && req_w >= 500.0 {
                    ui.badge("已修改").warning();
                }

                // Compact inline Target override controls (responsive width so Raw|Pretty|Hex never clips)
                ui.row().gap(4).items_center().children(|ui| {
                    let is_https = proxy.editor_target_scheme.eq_ignore_ascii_case("https");
                    if ui
                        .button(if is_https { "https" } else { "http" })
                        .small()
                        .ghost()
                        .aria_label("切换拦截目标协议")
                        .tooltip("点击切换 HTTP / HTTPS 目标协议")
                        .clicked()
                    {
                        proxy.editor_target_scheme = if is_https {
                            "http".to_owned()
                        } else {
                            "https".to_owned()
                        };
                        if proxy.editor_target_port == "443" && is_https {
                            proxy.editor_target_port = "80".to_owned();
                        } else if proxy.editor_target_port == "80" && !is_https {
                            proxy.editor_target_port = "443".to_owned();
                        }
                        proxy.editor_target_dirty = true;
                    }
                    let host_w = if req_w < 540.0 { 104 } else { 150 };
                    if ui
                        .text_input(&mut proxy.editor_target_host)
                        .mono()
                        .small()
                        .w(host_w)
                        .aria_label("拦截目标 Host")
                        .changed()
                    {
                        proxy.editor_target_dirty = true;
                    }
                    ui.text(":").text_sm().muted();
                    if ui
                        .text_input(&mut proxy.editor_target_port)
                        .mono()
                        .small()
                        .w(54)
                        .aria_label("拦截目标端口")
                        .changed()
                    {
                        proxy.editor_target_dirty = true;
                    }
                });

                with_toolbar_controls(ui, |ui| {
                    let cl_label = if req_w < 520.0 { "CL" } else { "Auto CL" };
                    ui.checkbox(&mut proxy.auto_content_length, cl_label)
                        .aria_label("Proxy Auto Content-Length")
                        .tooltip("自动重算 Content-Length");
                });
                if ui
                    .segmented(&mut proxy.request_view)
                    .small()
                    .aria_label("拦截报文视图模式")
                    .children(|g| {
                        g.item(ProxyRequestViewMode::Raw, "Raw");
                        g.item(ProxyRequestViewMode::Pretty, "Pretty");
                        g.item(ProxyRequestViewMode::Hex, "Hex");
                    })
                {
                    req_view_changed = true;
                }
            });

        ui.separator();

        match proxy.request_view {
            ProxyRequestViewMode::Raw => {
                if inline_editable {
                    let out = show_http_pane_canvas_with_menu(
                        &mut proxy.editor_canvas,
                        &mut proxy.editor_unified,
                        "拦截请求报文",
                        false,
                        "复制请求报文",
                        None,
                        ActionTarget::ProxyRequest,
                        plugin_actions,
                        clipboard,
                        ui,
                        |ui| {
                            ui.menu_separator();
                            render_proxy_item_menu_items(ui, &menu_meta, row_action);
                        },
                    );
                    if out.edited {
                        proxy.editor_dirty = true;
                        proxy.pretty_dirty = true;
                        proxy.hex_dirty = true;
                    }
                    if out.send_to_repeater_clicked {
                        *row_action = Some(QueueRowAction::SendToRepeater(req_id));
                    }
                    if let Some(ai) = out.ai_action {
                        *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                    }
                    if let Some((inv, selection)) = out.plugin_action {
                        *row_action = Some(QueueRowAction::RunPluginAction {
                            req_id,
                            target: ActionTarget::ProxyRequest,
                            selection,
                            selection_range: out.plugin_selection_range,
                            head_only: false,
                            inv,
                        });
                    }
                } else {
                    show_split_binary_editor(
                        proxy,
                        &menu_meta,
                        plugin_actions,
                        clipboard,
                        ui,
                        row_action,
                    );
                }
            }
            ProxyRequestViewMode::Pretty => {
                proxy.sync_pretty_preview();
                if let Some(notice) = &proxy.pretty_notice {
                    ui.row().w_fill().px(10).pt(8).children(|ui| {
                        ui.alert(format_args!("{notice}")).warning();
                    });
                }
                let out = show_http_pane_canvas_with_menu(
                    &mut proxy.pretty_canvas,
                    &mut proxy.pretty_text,
                    "拦截请求 Pretty 视图",
                    true,
                    "复制请求报文",
                    None,
                    ActionTarget::ProxyRequest,
                    plugin_actions,
                    clipboard,
                    ui,
                    |ui| {
                        ui.menu_separator();
                        render_proxy_item_menu_items(ui, &menu_meta, row_action);
                    },
                );
                if out.send_to_repeater_clicked {
                    *row_action = Some(QueueRowAction::SendToRepeater(req_id));
                }
                if let Some(ai) = out.ai_action {
                    *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                }
                if let Some((inv, selection)) = out.plugin_action {
                    *row_action = Some(QueueRowAction::RunPluginAction {
                        req_id,
                        target: ActionTarget::ProxyRequest,
                        selection,
                        selection_range: None,
                        head_only: false,
                        inv,
                    });
                }
            }
            ProxyRequestViewMode::Hex => {
                proxy.sync_hex_preview();
                ui.column().w_fill().h_fill().p(6).children(|ui| {
                    let hex_resp = ui
                        .textarea(&mut proxy.hex_text)
                        .unframed()
                        .mono()
                        .no_wrap()
                        .read_only()
                        .w_fill()
                        .h_fill()
                        .aria_label("拦截请求 Hex 视图")
                        .response();
                    ui.context_menu(&hex_resp).children(|ui| {
                        render_proxy_item_menu_items(ui, &menu_meta, row_action);
                        if let Some(inv) = show_plugin_menu_items(
                            ui,
                            ActionTarget::ProxyRequest,
                            plugin_actions,
                            false,
                            true,
                        ) {
                            *row_action = Some(QueueRowAction::RunPluginAction {
                                req_id,
                                target: ActionTarget::ProxyRequest,
                                selection: None,
                                selection_range: None,
                                head_only: false,
                                inv,
                            });
                        }
                        if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
                            *row_action = Some(QueueRowAction::AiAction { req_id, ai });
                        }
                    });
                });
            }
        }
    });

    if req_view_changed {
        match proxy.request_view {
            ProxyRequestViewMode::Pretty => proxy.sync_pretty_preview(),
            ProxyRequestViewMode::Hex => proxy.sync_hex_preview(),
            ProxyRequestViewMode::Raw => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_split_binary_editor(
    proxy: &mut ProxyState,
    menu_meta: &ProxyMenuMeta<'_>,
    plugin_actions: &[ResolvedPluginMenuAction],
    clipboard: &crate::clipboard::Clipboard,
    ui: &mut Ui<'_>,
    row_action: &mut Option<QueueRowAction>,
) {
    let is_response = menu_meta.is_response;
    let req_id = menu_meta.req_id;
    let alert_title = match &proxy.editor_body {
        RequestBody::RawBytes(_) => "不可变二进制 Body",
        RequestBody::Utf8(_) => "不可变超大 Body",
    };
    ui.column().fill().min_w(0).p(8).gap(6).children(|ui| {
        let notice = proxy
            .editor_body_notice
            .as_deref()
            .unwrap_or("不可变原始 Body — 仅允许编辑报文头");
        ui.alert(format_args!("{notice}"))
            .title(alert_title)
            .warning();
        ui.text(if is_response {
            "响应头（可编辑）"
        } else {
            "请求头（可编辑）"
        })
        .text_size(11.5)
        .muted();
        let plugin_target = if is_response {
            ActionTarget::ProxyResponse
        } else {
            ActionTarget::ProxyRequest
        };
        let out = show_http_pane_canvas_with_menu(
            &mut proxy.editor_canvas,
            &mut proxy.editor_head,
            if is_response {
                "拦截响应头"
            } else {
                "拦截请求头"
            },
            false,
            "复制报文头",
            None,
            plugin_target,
            plugin_actions,
            clipboard,
            ui,
            |ui| {
                ui.menu_separator();
                render_proxy_item_menu_items(ui, menu_meta, row_action);
            },
        );
        if out.edited {
            proxy.editor_dirty = true;
            proxy.pretty_dirty = true;
            proxy.hex_dirty = true;
            proxy.resp_rendered_dirty = true;
        }
        if out.send_to_repeater_clicked {
            *row_action = Some(QueueRowAction::SendToRepeater(req_id));
        }
        if let Some(ai) = out.ai_action {
            *row_action = Some(QueueRowAction::AiAction { req_id, ai });
        }
        if let Some((inv, selection)) = out.plugin_action {
            *row_action = Some(QueueRowAction::RunPluginAction {
                req_id,
                target: plugin_target,
                selection,
                selection_range: out.plugin_selection_range,
                head_only: true,
                inv,
            });
        }
        ui.separator();
        ui.text("原始 Body 预览（只读）").text_size(11.5).muted();
        let body_resp = ui
            .textarea(&mut proxy.editor_body_preview)
            .unframed()
            .mono()
            .no_wrap()
            .read_only()
            .w_fill()
            .h(140)
            .aria_label("只读原始 Body 预览")
            .response();
        ui.context_menu(&body_resp).children(|ui| {
            render_proxy_item_menu_items(ui, menu_meta, row_action);
            if let Some(inv) =
                show_plugin_menu_items(ui, plugin_target, plugin_actions, false, true)
            {
                *row_action = Some(QueueRowAction::RunPluginAction {
                    req_id,
                    target: plugin_target,
                    selection: None,
                    selection_range: None,
                    head_only: false,
                    inv,
                });
            }
            if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
                *row_action = Some(QueueRowAction::AiAction { req_id, ai });
            }
        });
    });
}

fn extract_method_and_url(req: &InterceptedRequest) -> (String, String) {
    if req.direction.is_ws() {
        let op = req
            .ws_opcode
            .map(|o| o.label().to_owned())
            .unwrap_or_else(|| "WS".to_owned());
        let ws_scheme = if req.target.scheme.eq_ignore_ascii_case("https")
            || req.target.scheme.eq_ignore_ascii_case("wss")
        {
            "wss"
        } else {
            "ws"
        };
        let path = req.ws_path.as_deref().unwrap_or("/");
        let preview = match &req.body {
            RequestBody::Utf8(s) => {
                // Bounded single-pass scan: never allocate/scan full 256 KiB payload per frame.
                let mut byte_cap = s.len().min(320);
                while byte_cap > 0 && !s.is_char_boundary(byte_cap) {
                    byte_cap -= 1;
                }
                let sample = &s[..byte_cap];
                let mut out = String::with_capacity(84);
                let mut prev_ws = false;
                let mut count = 0usize;
                let mut truncated = byte_cap < s.len();
                for ch in sample.chars() {
                    if ch.is_whitespace() {
                        if prev_ws || out.is_empty() {
                            continue;
                        }
                        prev_ws = true;
                        if count >= 80 {
                            truncated = true;
                            break;
                        }
                        out.push(' ');
                        count += 1;
                    } else {
                        prev_ws = false;
                        if count >= 80 {
                            truncated = true;
                            break;
                        }
                        out.push(ch);
                        count += 1;
                    }
                }
                if out.ends_with(' ') {
                    out.pop();
                }
                if truncated {
                    out.push('…');
                }
                out
            }
            RequestBody::RawBytes(b) => format!("[Binary {}B]", b.len()),
        };
        return (
            op,
            format!(
                "{ws_scheme}://{}:{}{path}  ·  {preview}",
                req.target.host, req.target.port
            ),
        );
    }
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

fn method_color(method: &str, t: cpui::Theme) -> Color {
    match method {
        "GET" | "HEAD" | "OPTIONS" => t.accent,
        "POST" => t.success,
        "PUT" | "PATCH" => t.warning,
        "DELETE" => t.danger,
        _ => t.foreground,
    }
}
