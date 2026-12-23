//! Workbench shell, tab bar, welcome screen, status bar, and child views.

pub mod file_editor;
pub mod history;
pub mod proxy;
pub mod repeater;
pub mod sidebar;
pub mod terminal;

use std::path::PathBuf;

use cpui::{Align, FileDialog, IconName, Side, Tone, Ui};

use crate::actions::Cmd;
use crate::state::{CaExportFormat, FloatSuiteApp, TabKind, ThemeMode, build_theme};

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
    Close(u64),
    NewRepeater,
    NewTerminal,
    OpenHistory,
    OpenProxy,
    ToggleBottomTerminal,
}

/// Renders the entire Winc-style FloatSuite workbench (or welcome screen).
pub fn show_workbench(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    if let Some(curl) = app.history.pending_curl_clipboard.take() {
        app.clipboard.write_text(ui, &curl);
        app.status_message = Some("已复制为 curl 命令".to_owned());
    }
    dispatch_actions(app, ui);
    handle_file_dialogs(app, ui);

    let t = ui.theme();
    ui.column().fill().bg(t.background).children(|ui| {
        if app.workspace.is_none() {
            show_welcome(app, ui);
        } else {
            ui.row().w_fill().h_fill().children(|ui| {
                if app.sidebar_visible {
                    let mut sidebar_w = app.sidebar_width;
                    ui.resizable(&mut sidebar_w)
                        .min(180)
                        .max(420)
                        .min_rest(320)
                        .first(|ui| {
                            sidebar::show_sidebar(app, ui);
                        })
                        .second(|ui| {
                            show_right_pane(app, ui);
                        });
                    app.sidebar_width = sidebar_w;
                } else {
                    show_right_pane(app, ui);
                }
            });
        }
        show_status_bar(app, ui);
    });
}

fn dispatch_actions(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let commands = [
        Cmd::ToggleSidebar,
        Cmd::ToggleBottomTerminal,
        Cmd::SaveActiveTab,
        Cmd::CloseActiveTab,
        Cmd::SendRepeater,
        Cmd::ToggleIntercept,
        Cmd::OpenFolder,
        Cmd::NewRepeater,
        Cmd::NewTerminal,
        Cmd::ExportCa,
    ];
    for cmd in commands {
        if ui.action(cmd) {
            app.handle_command(cmd, ui);
        }
    }
}

fn handle_file_dialogs(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let chosen_folder = ui
        .file_dialog_result("open_folder")
        .and_then(|paths| paths.first().cloned());
    if let Some(folder) = chosen_folder
        && let Err(err) = app.open_workspace(folder)
    {
        app.status_message = Some(err);
    }

    let chosen_ca = ui
        .file_dialog_result("export_ca")
        .and_then(|paths| paths.first().cloned());
    if let Some(dest) = chosen_ca {
        let format = app
            .pending_ca_export_format
            .take()
            .unwrap_or(CaExportFormat::Pem);
        let res = match format {
            CaExportFormat::Pem => app.backend.export_ca_pem(&dest),
            CaExportFormat::Der => app.backend.export_ca_der(&dest),
        };
        app.status_message = Some(match res {
            Ok(()) => format!("已导出 CA 证书: {}", dest.display()),
            Err(err) => err,
        });
    }
}

fn show_welcome(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut open_recent: Option<PathBuf> = None;

    ui.column().w_fill().h_fill().center().p(32).gap(16).children(|ui| {
        ui.column()
            .w(420)
            .p(28)
            .gap(16)
            .bg(t.surface)
            .bordered()
            .rounded_lg()
            .children(|ui| {
                ui.row().gap(10).items_center().children(|ui| {
                    ui.row()
                        .size(34, 34)
                        .center()
                        .rounded_md()
                        .bg(t.accent)
                        .children(|ui| {
                            ui.text("FS").text_color(t.accent_foreground);
                        });
                    ui.column().gap(2).children(|ui| {
                        ui.title("FloatSuite");
                        ui.text("轻量级 HTTP/HTTPS 调试工作台").text_sm().muted();
                    });
                });

                ui.text("打开本地文件夹作为项目工作区，抓包历史与 Repeater 请求 (.http) 将自动保存在该目录中。")
                    .text_sm()
                    .muted();

                if ui
                    .button("打开文件夹")
                    .primary()
                    .icon(IconName::FolderOpen)
                    .w_fill()
                    .clicked()
                {
                    ui.show_file_dialog(
                        "open_folder",
                        FileDialog::open_folder().title("打开项目文件夹"),
                    );
                }

                if !app.recent_workspaces.is_empty() {
                    ui.separator();
                    ui.text("最近项目").text_sm().muted();
                    ui.scroll().w_fill().max_h(180).children(|ui| {
                        ui.column().w_fill().gap(4).children(|ui| {
                            for path in &app.recent_workspaces {
                                let label = path_name_cow(path);
                                ui.key(path, |ui| {
                                    let btn = ui
                                        .button(format_args!("{label}"))
                                        .ghost()
                                        .icon(IconName::Folder)
                                        .w_fill()
                                        .aria_label(format_args!("打开最近项目 {label}"))
                                        .tooltip(format_args!("{}", path.display()));
                                    if btn.clicked() {
                                        open_recent = Some(path.clone());
                                    }
                                });
                            }
                        });
                    });
                }
            });
    });

    if let Some(path) = open_recent
        && let Err(err) = app.open_workspace(path)
    {
        app.status_message = Some(err);
    }
}

fn show_right_pane(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.column().fill().bg(t.background).children(|ui| {
        show_tab_bar(app, ui);
        ui.separator();
        if app.bottom_terminal_open {
            let mut term_h = app.bottom_terminal_height;
            ui.resizable(&mut term_h)
                .vertical()
                .size_second()
                .min(120)
                .max(420)
                .min_rest(160)
                .first(|ui| {
                    show_active_tab(app, ui);
                })
                .second(|ui| {
                    show_bottom_terminal_drawer(app, ui);
                });
            app.bottom_terminal_height = term_h;
        } else {
            show_active_tab(app, ui);
        }
    });
}

fn show_tab_bar(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let active_id = app.active_tab_id;
    let queue_len = app.proxy.queue.len();
    let sidebar_visible = app.sidebar_visible;
    let bottom_open = app.bottom_terminal_open;
    let mut action: Option<TabBarAction> = None;

    ui.row()
        .w_fill()
        .h(36)
        .px(6)
        .gap(4)
        .items_center()
        .bg(t.muted)
        .children(|ui| {
            if !sidebar_visible {
                let expand = ui
                    .button("展开侧栏")
                    .icon(IconName::SidebarCollapsed)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("展开侧栏")
                    .tooltip("展开侧栏 (Mod+B)");
                if expand.clicked() {
                    app.sidebar_visible = true;
                }
            }

            ui.scroll().w_fill().h(32).flex_row().children(|ui| {
                ui.row().h_fill().gap(2).items_center().children(|ui| {
                    for tab in &app.tabs {
                        let tab_id = tab.id;
                        let is_active = active_id == Some(tab_id);
                        let is_dirty = tab.dirty;
                        let kind = tab.kind;
                        let title = &tab.title;
                        let tab_bg = if is_active {
                            t.background
                        } else {
                            t.muted.alpha(0.0)
                        };
                        let tab_border = if is_active {
                            t.border
                        } else {
                            t.muted.alpha(0.0)
                        };
                        let tab_icon = match kind {
                            TabKind::History => IconName::History,
                            TabKind::Proxy => IconName::Zap,
                            TabKind::Repeater(_) => IconName::Send,
                            TabKind::File(_) => IconName::FileText,
                            TabKind::Terminal(_) => IconName::Terminal,
                        };
                        let closable = !matches!(kind, TabKind::History | TabKind::Proxy);
                        ui.key(tab_id, |ui| {
                            ui.row()
                                .h(28)
                                .pl(4)
                                .pr(if closable { 2 } else { 4 })
                                .gap(2)
                                .items_center()
                                .rounded_sm()
                                .bg(tab_bg)
                                .border(1.0, tab_border)
                                .when(!is_active, |r| r.muted())
                                .children(|ui| {
                                    let btn = if matches!(kind, TabKind::Proxy) && queue_len > 0 {
                                        ui.button(format_args!("{title} •{queue_len}"))
                                            .icon(tab_icon)
                                            .small()
                                            .ghost()
                                    } else if is_dirty {
                                        ui.button(format_args!("{title} •"))
                                            .icon(tab_icon)
                                            .small()
                                            .ghost()
                                    } else {
                                        ui.button(format_args!("{title}"))
                                            .icon(tab_icon)
                                            .small()
                                            .ghost()
                                    };
                                    if btn.clicked() {
                                        action = Some(TabBarAction::Activate(tab_id));
                                    }
                                    if closable {
                                        let close_btn = ui
                                            .button(format_args!("关闭 {title}"))
                                            .icon(IconName::Close)
                                            .icon_only()
                                            .small()
                                            .ghost()
                                            .aria_label(format_args!("关闭标签页 {title}"))
                                            .tooltip(format_args!("关闭 {title}"));
                                        if close_btn.clicked() {
                                            action = Some(TabBarAction::Close(tab_id));
                                        }
                                    }
                                });
                        });
                    }
                });
            });

            let add_btn = ui
                .button("新建标签页")
                .icon(IconName::Plus)
                .icon_only()
                .small()
                .ghost()
                .aria_label("新建标签页")
                .tooltip("新建标签页")
                .response();
            ui.dropdown_menu(&add_btn).children(|ui| {
                if ui
                    .menu_item("新建 Repeater 请求")
                    .icon(IconName::Send)
                    .clicked()
                {
                    action = Some(TabBarAction::NewRepeater);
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
                    .menu_item("打开 History")
                    .icon(IconName::History)
                    .clicked()
                {
                    action = Some(TabBarAction::OpenHistory);
                }
                if ui.menu_item("打开 Proxy").icon(IconName::Zap).clicked() {
                    action = Some(TabBarAction::OpenProxy);
                }
            });

            let term_icon = if bottom_open {
                IconName::PanelBottom
            } else {
                IconName::PanelBottomCollapsed
            };
            let term_toggle = ui
                .button("切换底部终端")
                .icon(term_icon)
                .icon_only()
                .small()
                .ghost()
                .aria_label("切换底部终端")
                .tooltip("切换底部终端 (Mod+`)");
            if term_toggle.clicked() {
                action = Some(TabBarAction::ToggleBottomTerminal);
            }
        });

    if let Some(act) = action {
        match act {
            TabBarAction::Activate(id) => app.activate_tab(id),
            TabBarAction::Close(id) => app.close_tab(id),
            TabBarAction::NewRepeater => app.new_repeater_tab(),
            TabBarAction::NewTerminal => app.open_terminal_tab(),
            TabBarAction::OpenHistory => app.open_history_tab(),
            TabBarAction::OpenProxy => app.open_proxy_tab(),
            TabBarAction::ToggleBottomTerminal => app.toggle_bottom_terminal(),
        }
    }
}

fn show_active_tab(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let active = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .map(|t| (t.id, t.kind, t.title.clone()));

    let Some((tab_id, kind, title)) = active else {
        ui.column().fill().center().children(|ui| {
            ui.empty("未打开标签页");
        });
        return;
    };

    match kind {
        TabKind::History => {
            history::show_history_view(app, ui);
        }
        TabKind::Proxy => {
            proxy::show_proxy_view(app, ui);
        }
        TabKind::Repeater(rep_id) => {
            repeater::show_repeater_view(app, tab_id, rep_id, &title, ui);
        }
        TabKind::File(file_id) => {
            let mut dirty_update: Option<bool> = None;
            let mut want_save = false;
            if let Some(file) = app.files.get_mut(&file_id) {
                let (changed_dirty, save_clicked) =
                    file_editor::show_file_editor(file, &title, ui);
                dirty_update = changed_dirty;
                want_save = save_clicked;
            }
            if let Some(dirty) = dirty_update {
                app.set_tab_dirty(tab_id, dirty);
            }
            if want_save {
                app.save_active_tab();
            }
        }
        TabKind::Terminal(term_id) => {
            let mut want_respawn = false;
            if let Some(term) = app.terminals.get_mut(&term_id) {
                want_respawn =
                    terminal::show_terminal_pane(term, &app.backend, &app.clipboard, ui);
            }
            if want_respawn && let Some(mut term) = app.terminals.remove(&term_id) {
                app.respawn_terminal(&mut term);
                app.terminals.insert(term_id, term);
            }
        }
    }
}

fn show_bottom_terminal_drawer(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut close_drawer = false;
    let mut want_respawn = false;

    ui.column().fill().bg(t.surface).children(|ui| {
        ui.row()
            .w_fill()
            .h(28)
            .px(10)
            .gap(8)
            .items_center()
            .bg(t.muted)
            .children(|ui| {
                let cwd_display = app
                    .bottom_terminal
                    .as_ref()
                    .map(|term| term.cwd_display.as_str())
                    .unwrap_or("");
                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                    ui.text(format_args!(">_ Terminal ({cwd_display})"))
                        .text_sm()
                        .muted()
                        .truncate();
                });
                let close_btn = ui
                    .button("关闭底部终端")
                    .icon(IconName::Close)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("关闭底部终端")
                    .tooltip("关闭底部终端");
                if close_btn.clicked() {
                    close_drawer = true;
                }
            });
        ui.separator();
        if let Some(term) = app.bottom_terminal.as_mut() {
            want_respawn = terminal::show_terminal_pane(term, &app.backend, &app.clipboard, ui);
        } else {
            ui.column().fill().center().children(|ui| {
                ui.text("终端未启动").text_sm().muted();
            });
        }
    });

    if want_respawn && let Some(mut term) = app.bottom_terminal.take() {
        app.respawn_terminal(&mut term);
        app.bottom_terminal = Some(term);
    }
    if close_drawer {
        app.bottom_terminal_open = false;
    }
}

fn show_status_bar(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let mut open_proxy_tab = false;
    let mut toggle_intercept = false;
    let mut export_ca_pem = false;
    let mut toggle_theme = false;
    let mut toggle_bottom = false;
    let mut config_changed = false;

    ui.separator();
    ui.row()
        .w_fill()
        .h(26)
        .px(10)
        .gap(10)
        .items_center()
        .bg(t.muted)
        .children(|ui| {
            let addr_label = app
                .proxy
                .bound_addr
                .as_deref()
                .unwrap_or(app.proxy.listen_addr_input.as_str());
            let dot_color = if app.proxy.running {
                t.success
            } else {
                t.muted_foreground
            };
            ui.row().gap(4).items_center().children(|ui| {
                ui.canvas(8, 8).pointer_events_none().paint(|p| {
                    p.rounded(cpui::Rect::new(0.0, 0.0, 8.0, 8.0), 4.0, dot_color);
                });
                let pill = ui
                    .button(format_args!("Proxy {addr_label}"))
                    .ghost()
                    .small()
                    .aria_label("打开 Proxy 状态");
                if pill.clicked() {
                    open_proxy_tab = true;
                }
            });

            let intercept_text = if app.proxy.intercept_enabled {
                "Intercept: ON"
            } else {
                "Intercept: OFF"
            };
            ui.row()
                .rounded_sm()
                .when(app.proxy.intercept_enabled, |r| {
                    r.bg(t.warning.alpha(0.16)).text_color(t.warning)
                })
                .children(|ui| {
                    let intercept_btn = ui
                        .button(intercept_text)
                        .ghost()
                        .small()
                        .aria_label("切换拦截状态");
                    if intercept_btn.clicked() {
                        toggle_intercept = true;
                    }
                });

            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                if let Some(msg) = &app.status_message {
                    ui.text(format_args!("{msg}")).text_sm().muted().truncate();
                }
            });

            let ca_btn = ui
                .button("CA 证书")
                .icon(IconName::Shield)
                .ghost()
                .small()
                .aria_label("导出 CA 证书");
            if ca_btn.clicked() {
                export_ca_pem = true;
            }

            ui.text(format_args!("{} 条", app.history.total_count))
                .text_sm()
                .muted()
                .tabular_nums(true);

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
                toggle_theme = true;
            }

            let term_btn = ui
                .button("底部终端")
                .icon(IconName::Terminal)
                .icon_only()
                .small()
                .ghost()
                .aria_label("底部终端")
                .tooltip("切换底部终端 (Mod+`)");
            if term_btn.clicked() {
                toggle_bottom = true;
            }

            let settings_btn = ui
                .button("设置")
                .icon(IconName::Settings)
                .icon_only()
                .small()
                .ghost()
                .aria_label("设置")
                .tooltip("代理设置")
                .response();
            ui.popover(&settings_btn)
                .side(Side::Top)
                .align(Align::End)
                .children(|ui| {
                    ui.column().w(260).p(12).gap(10).children(|ui| {
                        ui.text("代理设置").text_sm();
                        ui.field("默认监听地址").children(|ui| {
                            let saved_addr = app
                                .workspace
                                .as_ref()
                                .map(|ws| ws.config.listen_addr.as_str());
                            let input = ui
                                .text_input(&mut app.proxy.listen_addr_input)
                                .placeholder("127.0.0.1:8080")
                                .mono()
                                .small()
                                .response();
                            if (input.submitted() || input.lost_focus())
                                && saved_addr
                                    .is_some_and(|saved| saved != app.proxy.listen_addr_input.trim())
                            {
                                config_changed = true;
                            }
                        });
                        if ui
                            .switch(&mut app.proxy.strict_upstream_tls, "严格校验上游 TLS 证书")
                            .changed()
                        {
                            config_changed = true;
                        }
                    });
                });
        });

    if open_proxy_tab {
        app.open_proxy_tab();
    }
    if toggle_intercept {
        app.toggle_intercept();
    }
    if export_ca_pem {
        app.pending_ca_export_format = Some(CaExportFormat::Pem);
        ui.show_file_dialog(
            "export_ca",
            FileDialog::save_file()
                .title("导出 Root CA 证书 (PEM)")
                .file_name("floatsuite-ca.crt")
                .filter("PEM Certificate", &["crt", "pem"]),
        );
    }
    if toggle_theme {
        app.theme_mode = match app.theme_mode {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        };
        let motion = ui.theme().motion;
        let mut light = build_theme(ThemeMode::Light);
        let mut dark = build_theme(ThemeMode::Dark);
        light.motion = motion;
        dark.motion = motion;
        ui.set_themes(light, dark);
        ui.set_appearance(match app.theme_mode {
            ThemeMode::Light => cpui::Appearance::Light,
            ThemeMode::Dark => cpui::Appearance::Dark,
        });
    }
    if toggle_bottom {
        app.toggle_bottom_terminal();
    }
    if config_changed {
        app.persist_workspace_config();
    }
}
