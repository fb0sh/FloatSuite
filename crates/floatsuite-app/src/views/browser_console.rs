//! Interactive `.floatsuite/console.browser` view: live CDP JavaScript console, browser engine
//! switcher (visible system Chrome/Edge with auto-CDP + optional headless Moli), page target
//! selector, shared `pre_request_js` signing hook editor, and unified execution log stream across
//! Manual, Repeater, Fuzzer, Proxy, AI Agent, and Plugins.

use cpui::{Color, FontKind, IconName, Key, Sizing, Tone, Ui};

use crate::backend::BrowserConsoleSource;
use crate::state::{FloatSuiteApp, SettingsSection};
use crate::views::with_toolbar_controls;

enum ConsoleAction {
    LaunchGuiBrowser(Option<String>),
    StartMoli,
    RescanBrowsers,
    OpenBrowserSettings,
    ConnectManualCdp,
    Disconnect,
    RefreshTargets,
    SelectTarget(String),
    NewTab,
    Navigate,
    RunJs(String),
    SetFilter(Option<BrowserConsoleSource>),
    TogglePreRequestPanel,
    TogglePreRequestEnabled(bool),
    SaveConsoleFile,
    ClearEntries,
    DismissError,
    CopyText(String),
}

fn source_tone(src: BrowserConsoleSource) -> Tone {
    match src {
        BrowserConsoleSource::Manual => Tone::Accent,
        BrowserConsoleSource::Repeater => Tone::Success,
        BrowserConsoleSource::Fuzzer => Tone::Warning,
        BrowserConsoleSource::Proxy => Tone::Accent,
        BrowserConsoleSource::Agent => Tone::Accent,
        BrowserConsoleSource::Plugin => Tone::Neutral,
    }
}

fn short_target_label(title: &str, url: &str) -> String {
    let base = if !title.trim().is_empty() {
        title.trim()
    } else if !url.trim().is_empty() {
        url.trim()
    } else {
        "空白标签页"
    };
    let mut out = String::new();
    for (idx, ch) in base.chars().enumerate() {
        if idx >= 34 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Renders the interactive `console.browser` CDP console tab.
pub fn show_browser_console_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let divider_color = if is_dark {
        Color::hex(0x2a3140)
    } else {
        Color::hex(0xe4e8f0)
    };
    let card_border = if is_dark {
        Color::hex(0x2d3545)
    } else {
        Color::hex(0xe5e9f1)
    };
    let err_bg = if is_dark {
        Color::hex(0x3a1c22)
    } else {
        Color::hex(0xfef2f2)
    };
    let err_border = if is_dark {
        Color::hex(0x6b2833)
    } else {
        Color::hex(0xfecaca)
    };

    let gui_browsers: Vec<(String, String)> = app
        .browser
        .detected
        .iter()
        .filter(|b| b.supports_gui)
        .map(|b| (b.id.clone(), b.name.clone()))
        .collect();
    let moli_installed = app
        .browser
        .detected
        .iter()
        .any(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli);
    let preferred_browser = app.effective_config().browser.preferred_browser;

    let connected = app.browser_console.connected;
    let connecting = app.browser_console.connecting;
    let managed_moli = app.browser_console.managed_moli;
    let engine_label = app.browser_console.engine_label.clone();
    let browser_product = app.browser_console.browser_product.clone();
    let targets = app.browser_console.targets.clone();
    let selected_target_id = app.browser_console.selected_target_id.clone();
    let selected_target_label = app
        .browser_console
        .selected_target()
        .map(|tg| short_target_label(&tg.title, &tg.url))
        .unwrap_or_else(|| "选择标签页".to_owned());
    let eval_busy = app.browser_console.eval_busy;
    let nav_busy = app.browser_console.nav_busy;
    let source_filter = app.browser_console.source_filter;
    let pre_enabled = app.browser_console.pre_request_enabled;
    let pre_expanded = app.browser_console.pre_request_expanded;
    let snippets = app.browser_console.snippets.clone();
    let last_error = app.browser_console.last_error.clone();

    let mut action: Option<ConsoleAction> = None;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // 1) Top Winc toolbar (zero gray background bar; sits directly on `t.background`).
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(14)
            .py(8)
            .gap_x(8)
            .gap_y(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                // Status badge
                if connected {
                    let badge_text = if !engine_label.is_empty() {
                        format!("● 已连接 · {engine_label}")
                    } else if !browser_product.is_empty() {
                        format!("● 已连接 · {browser_product}")
                    } else {
                        "● 已连接 CDP".to_owned()
                    };
                    ui.badge(&badge_text).tone(Tone::Success);
                } else if connecting {
                    ui.badge("◌ 连接中...").tone(Tone::Accent);
                } else {
                    ui.badge("○ 未连接").tone(Tone::Neutral);
                }

                // Engine launcher dropdown: visible Chrome/Edge primary + optional headless Moli
                let engine_btn = ui
                    .button("启动浏览器 ▾")
                    .icon(IconName::Globe)
                    .outline()
                    .small()
                    .aria_label("启动或切换浏览器引擎")
                    .response();
                ui.dropdown_menu(&engine_btn).children(|ui| {
                    app.preview_webview_obscured = true;
                    if gui_browsers.is_empty() {
                        if ui
                            .menu_item("重新扫描本机浏览器")
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            action = Some(ConsoleAction::RescanBrowsers);
                        }
                    } else {
                        for (idx, (bid, bname)) in gui_browsers.iter().enumerate() {
                            let is_def = if preferred_browser.trim().is_empty() {
                                idx == 0
                            } else {
                                bid.eq_ignore_ascii_case(preferred_browser.trim())
                            };
                            let label = if is_def {
                                format!("启动 {bname}（可见窗口 · 自动代理+CDP）")
                            } else {
                                format!("启动 {bname}（可见窗口 · 代理+CDP）")
                            };
                            if ui.menu_item(&label).icon(IconName::Globe).clicked() {
                                action = Some(ConsoleAction::LaunchGuiBrowser(Some(bid.clone())));
                            }
                        }
                    }
                    ui.menu_separator();
                    let moli_label = if moli_installed {
                        "启动无头 Moli (CDP 后台模式)"
                    } else {
                        "启动无头 Moli（尚未安装，点击查看说明）"
                    };
                    if ui.menu_item(moli_label).icon(IconName::Terminal).clicked() {
                        action = Some(ConsoleAction::StartMoli);
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item("浏览器与 Moli 设置…")
                        .icon(IconName::Settings)
                        .clicked()
                    {
                        action = Some(ConsoleAction::OpenBrowserSettings);
                    }
                });

                // Manual CDP endpoint input + Connect/Disconnect
                let cdp_input = ui
                    .text_input(&mut app.browser_console.cdp_url_input)
                    .placeholder("http://127.0.0.1:9222")
                    .w(180)
                    .small()
                    .aria_label("CDP 端点地址")
                    .response();
                if cdp_input.focused() && ui.key_pressed(Key::Enter) {
                    action = Some(ConsoleAction::ConnectManualCdp);
                }

                if connected {
                    let disc_label = if managed_moli { "停止 Moli" } else { "断开" };
                    if ui
                        .button(disc_label)
                        .outline()
                        .small()
                        .aria_label("断开 Browser Console 连接")
                        .clicked()
                    {
                        action = Some(ConsoleAction::Disconnect);
                    }
                } else if ui
                    .button("连接 CDP")
                    .primary()
                    .small()
                    .disabled(connecting)
                    .aria_label("连接到 CDP 端点")
                    .clicked()
                {
                    action = Some(ConsoleAction::ConnectManualCdp);
                }

                // Active target selector + URL navigation bar when connected
                if connected {
                    let target_btn = ui
                        .button(format!("{selected_target_label} ▾"))
                        .outline()
                        .small()
                        .aria_label("切换浏览器标签页")
                        .response();
                    ui.dropdown_menu(&target_btn).children(|ui| {
                        app.preview_webview_obscured = true;
                        if targets.is_empty() {
                            if ui.menu_item("新建空白标签页").icon(IconName::Plus).clicked() {
                                action = Some(ConsoleAction::NewTab);
                            }
                        } else {
                            for tg in &targets {
                                let is_cur = selected_target_id.as_deref() == Some(tg.id.as_str());
                                let title = short_target_label(&tg.title, &tg.url);
                                let item_label = if is_cur {
                                    format!("✓ {title}")
                                } else {
                                    title
                                };
                                if ui.menu_item(&item_label).clicked() {
                                    action = Some(ConsoleAction::SelectTarget(tg.id.clone()));
                                }
                            }
                            ui.menu_separator();
                            if ui.menu_item("新建标签页").icon(IconName::Plus).clicked() {
                                action = Some(ConsoleAction::NewTab);
                            }
                        }
                        if ui
                            .menu_item("刷新标签页列表")
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            action = Some(ConsoleAction::RefreshTargets);
                        }
                    });

                    let url_resp = ui
                        .text_input(&mut app.browser_console.nav_url_input)
                        .placeholder("https://target.example.com/")
                        .w(240)
                        .small()
                        .aria_label("浏览器导航 URL")
                        .response();
                    if url_resp.focused() && ui.key_pressed(Key::Enter) {
                        action = Some(ConsoleAction::Navigate);
                    }
                    if ui
                        .button(if nav_busy { "跳转中..." } else { "跳转" })
                        .outline()
                        .small()
                        .disabled(nav_busy)
                        .clicked()
                    {
                        action = Some(ConsoleAction::Navigate);
                    }
                }
            });

        // Hairline divider
        ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

        // 2) Secondary filter + pre-request hook bar (directly on `t.background`, no gray bar).
        ui.row()
            .w_fill()
            .min_w(0)
            .px(14)
            .py(5)
            .gap(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                with_toolbar_controls(ui, |ui| {
                    let filters: [(Option<BrowserConsoleSource>, &str); 6] = [
                        (None, "全部"),
                        (Some(BrowserConsoleSource::Manual), "手动"),
                        (Some(BrowserConsoleSource::Repeater), "Repeater"),
                        (Some(BrowserConsoleSource::Fuzzer), "Fuzzer"),
                        (Some(BrowserConsoleSource::Agent), "AI Agent"),
                        (Some(BrowserConsoleSource::Plugin), "插件"),
                    ];
                    for (opt, label) in filters {
                        let active = source_filter == opt;
                        let btn = if active {
                            ui.button(label).outline().small()
                        } else {
                            ui.button(label).ghost().small()
                        };
                        if btn.clicked() {
                            action = Some(ConsoleAction::SetFilter(opt));
                        }
                    }

                    ui.spacer();

                    let pre_label = if pre_enabled {
                        "前置签名脚本 ●"
                    } else {
                        "前置签名脚本"
                    };
                    let pre_btn = if pre_expanded || pre_enabled {
                        ui.button(pre_label).outline().small()
                    } else {
                        ui.button(pre_label).ghost().small()
                    };
                    if pre_btn.clicked() {
                        action = Some(ConsoleAction::TogglePreRequestPanel);
                    }

                    if !app.browser_console.entries.is_empty()
                        && ui.button("清空").ghost().small().clicked()
                    {
                        action = Some(ConsoleAction::ClearEntries);
                    }
                });
            });

        ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

        // 3) Inline error notice if any.
        if let Some(err) = last_error.as_deref() {
            ui.row()
                .w_fill()
                .px(14)
                .py(6)
                .gap(8)
                .items_center()
                .bg(err_bg)
                .children(|ui| {
                    ui.text(err)
                        .text_size(12)
                        .text_color(t.danger)
                        .w(Sizing::Grow(1.0));
                    if ui.button("关闭").ghost().small().clicked() {
                        action = Some(ConsoleAction::DismissError);
                    }
                });
            ui.row().w_fill().h(1).bg(err_border).children(|_| {});
        }

        // 4) Collapsible workspace `pre_request_js` signing hook editor.
        if pre_expanded {
            ui.column()
                .w_fill()
                .px(14)
                .py(8)
                .gap(6)
                .bg(t.background)
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let mut en = app.browser_console.pre_request_enabled;
                        if ui
                            .checkbox(
                                &mut en,
                                "Repeater / Fuzzer 经 Browser Console 发包前自动执行此脚本（async (req) => req）",
                            )
                            .changed()
                        {
                            action = Some(ConsoleAction::TogglePreRequestEnabled(en));
                        }
                        ui.spacer();
                        if ui.button("保存到 console.browser").outline().small().clicked() {
                            action = Some(ConsoleAction::SaveConsoleFile);
                        }
                    });

                    ui.column()
                        .w_fill()
                        .rounded(6)
                        .border(1, card_border)
                        .p(6)
                        .bg(t.background)
                        .children(|ui| {
                            ui.key("browser_console_pre_js", |ui| {
                                ui.text_input(&mut app.browser_console.pre_request_js)
                                    .unframed()
                                    .multiline(4)
                                    .max_rows(8)
                                    .w_fill()
                                    .aria_label("前置签名脚本")
                                    .response();
                            });
                        });
                });
            ui.row().w_fill().h(1).bg(divider_color).children(|_| {});
        }

        // 5) Scrollable live execution stream.
        let filtered_indices: Vec<usize> = app
            .browser_console
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| source_filter.is_none() || source_filter == Some(e.source))
            .map(|(i, _)| i)
            .collect();

        ui.scroll()
            .fill()
            .min_h(0)
            .bg(t.background)
            .children(|ui| {
                if filtered_indices.is_empty() {
                    ui.column()
                        .w_fill()
                        .p(28)
                        .gap(10)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::FileCode)
                                .size(24)
                                .text_color(t.muted_foreground.alpha(0.55));
                            ui.text("Browser Console · 浏览器外部可编程 JS 控制台")
                                .text_size(14);
                            ui.text(
                                "1. 点击顶部「启动浏览器 ▾」打开本机 Chrome / Edge（自动挂代理 + 自动开启回环 CDP），你可正常交互登录与抓包。",
                            )
                            .text_size(12)
                            .muted();
                            ui.text(
                                "2. 直接在下方执行任意 JS（支持顶层 await），或让 Repeater / Fuzzer / AI Agent / 插件复用同一真实页面上下文。",
                            )
                            .text_size(12)
                            .muted();
                            ui.text(
                                "3. 后台批量自动化任务可按需切换到「无头 Moli (CDP)」，免弹窗、低内存运行。",
                            )
                            .text_size(12)
                            .muted();
                        });
                } else {
                    ui.column()
                        .w_fill()
                        .px(14)
                        .py(10)
                        .gap(8)
                        .children(|ui| {
                            for idx in filtered_indices {
                                let entry = &app.browser_console.entries[idx];
                                let entry_border = if entry.ok {
                                    card_border
                                } else {
                                    err_border
                                };
                                ui.key(("bc_entry", entry.id), |ui| {
                                    ui.column()
                                        .w_fill()
                                        .rounded(8)
                                        .border(1, entry_border)
                                        .bg(t.background)
                                        .px(10)
                                        .py(8)
                                        .gap(5)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .gap(6)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.badge(&entry.source_label)
                                                        .tone(source_tone(entry.source));
                                                    if !entry.target_title.is_empty() {
                                                        ui.text(&entry.target_title)
                                                            .text_size(11.5)
                                                            .muted();
                                                    }
                                                    ui.spacer();
                                                    if entry.elapsed_ms > 0 {
                                                        ui.text(format_args!(
                                                            "{} ms",
                                                            entry.elapsed_ms
                                                        ))
                                                        .text_size(11)
                                                        .muted();
                                                    }
                                                    ui.badge(if entry.ok { "OK" } else { "ERR" })
                                                        .tone(if entry.ok {
                                                            Tone::Success
                                                        } else {
                                                            Tone::Danger
                                                        });
                                                    if ui
                                                        .button("复制")
                                                        .ghost()
                                                        .small()
                                                        .clicked()
                                                    {
                                                        action = Some(ConsoleAction::CopyText(
                                                            entry.result_text.clone(),
                                                        ));
                                                    }
                                                });

                                            // Expression / summary row
                                            ui.row().w_fill().gap(6).children(|ui| {
                                                ui.text(">")
                                                    .font(FontKind::Mono)
                                                    .text_size(12)
                                                    .text_color(t.accent);
                                                ui.text(&entry.code_or_summary)
                                                    .font(FontKind::Mono)
                                                    .text_size(12)
                                                    .w(Sizing::Grow(1.0));
                                            });

                                            // Console logs & dialogs if any
                                            for log_line in &entry.console_logs {
                                                ui.text(format_args!("  {log_line}"))
                                                    .font(FontKind::Mono)
                                                    .text_size(11.5)
                                                    .muted();
                                            }
                                            for dlg in &entry.dialogs {
                                                ui.text(format_args!("  [Dialog] {dlg}"))
                                                    .font(FontKind::Mono)
                                                    .text_size(11.5)
                                                    .text_color(t.warning);
                                            }

                                            // Result value preview
                                            if !entry.result_text.is_empty() {
                                                let preview: String = entry
                                                    .result_text
                                                    .lines()
                                                    .take(14)
                                                    .collect::<Vec<_>>()
                                                    .join("\n");
                                                ui.row().w_fill().gap(6).children(|ui| {
                                                    ui.text("←")
                                                        .font(FontKind::Mono)
                                                        .text_size(12)
                                                        .text_color(if entry.ok {
                                                            t.muted_foreground
                                                        } else {
                                                            t.danger
                                                        });
                                                    ui.text(&preview)
                                                        .font(FontKind::Mono)
                                                        .text_size(12)
                                                        .text_color(if entry.ok {
                                                            t.foreground
                                                        } else {
                                                            t.danger
                                                        })
                                                        .w(Sizing::Grow(1.0));
                                                });
                                            }
                                        });
                                });
                            }
                        });
                }
            });

        ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

        // 6) Bottom JS input dock + quick snippet chips (directly on `t.background`).
        ui.column()
            .w_fill()
            .px(14)
            .py(8)
            .gap(6)
            .bg(t.background)
            .children(|ui| {
                if !snippets.is_empty() {
                    ui.flow()
                        .w_fill()
                        .gap_x(6)
                        .gap_y(4)
                        .items_center()
                        .children(|ui| {
                            ui.text("快捷片段:").text_size(11.5).muted();
                            for snip in &snippets {
                                if ui.button(&snip.name).outline().small().clicked() {
                                    if connected {
                                        action = Some(ConsoleAction::RunJs(snip.code.clone()));
                                    } else {
                                        app.browser_console.js_input = snip.code.clone();
                                    }
                                }
                            }
                        });
                }

                ui.row().w_fill().gap(8).items_end().children(|ui| {
                    let mut js_focused = false;
                    ui.column()
                        .w(Sizing::Grow(1.0))
                        .rounded(8)
                        .border(1, card_border)
                        .p(6)
                        .bg(t.background)
                        .children(|ui| {
                            let resp = ui.key("browser_console_js_input", |ui| {
                                ui.text_input(&mut app.browser_console.js_input)
                                    .unframed()
                                    .placeholder(
                                        "输入 JavaScript（支持顶层 await，如 await fetch('/api/me').then(r => r.json()) · ⌘/Ctrl+Enter 执行）",
                                    )
                                    .multiline(3)
                                    .max_rows(7)
                                    .w_fill()
                                    .aria_label("Browser Console JS 输入框")
                                    .response()
                            });
                            js_focused = resp.focused();
                        });

                    if js_focused && ui.input().command && ui.key_pressed(Key::Enter) {
                        let code = app.browser_console.js_input.clone();
                        action = Some(ConsoleAction::RunJs(code));
                    }

                    let run_btn = ui
                        .button(if eval_busy { "执行中..." } else { "执行" })
                        .primary()
                        .small()
                        .disabled(eval_busy || app.browser_console.js_input.trim().is_empty())
                        .aria_label("执行 JavaScript");
                    if run_btn.clicked() {
                        let code = app.browser_console.js_input.clone();
                        action = Some(ConsoleAction::RunJs(code));
                    }
                });
            });
    });

    if let Some(act) = action {
        match act {
            ConsoleAction::LaunchGuiBrowser(bid) => {
                if let Err(err) = app.launch_gui_browser_with_proxy(bid.as_deref(), None, true) {
                    app.browser_console.last_error = Some(err);
                }
            }
            ConsoleAction::StartMoli => {
                app.browser_console_start_moli();
            }
            ConsoleAction::RescanBrowsers => {
                app.refresh_detected_browsers();
            }
            ConsoleAction::OpenBrowserSettings => {
                app.open_settings_tab(SettingsSection::Workbench);
            }
            ConsoleAction::ConnectManualCdp => {
                let url = app.browser_console.cdp_url_input.clone();
                app.browser_console_connect_cdp(url, "手动 CDP".to_owned(), false);
            }
            ConsoleAction::Disconnect => {
                app.browser_console_disconnect();
            }
            ConsoleAction::RefreshTargets => {
                app.browser_console_refresh_targets();
            }
            ConsoleAction::SelectTarget(id) => {
                app.browser_console_select_target(id);
            }
            ConsoleAction::NewTab => {
                app.browser_console_new_tab(None);
            }
            ConsoleAction::Navigate => {
                let url = app.browser_console.nav_url_input.clone();
                app.browser_console_navigate(url);
            }
            ConsoleAction::RunJs(code) => {
                if code == app.browser_console.js_input {
                    app.browser_console.js_input.clear();
                }
                app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
            }
            ConsoleAction::SetFilter(f) => {
                app.browser_console.source_filter = f;
            }
            ConsoleAction::TogglePreRequestPanel => {
                app.browser_console.pre_request_expanded =
                    !app.browser_console.pre_request_expanded;
            }
            ConsoleAction::TogglePreRequestEnabled(en) => {
                app.browser_console.pre_request_enabled = en;
                app.save_browser_console_file();
            }
            ConsoleAction::SaveConsoleFile => {
                app.save_browser_console_file();
                app.set_status_message("已保存 console.browser 配置");
            }
            ConsoleAction::ClearEntries => {
                app.browser_console.entries.clear();
            }
            ConsoleAction::DismissError => {
                app.browser_console.last_error = None;
            }
            ConsoleAction::CopyText(text) => {
                ui.copy_text(&text);
                app.set_status_message("已复制结果到剪贴板");
            }
        }
    }
}
