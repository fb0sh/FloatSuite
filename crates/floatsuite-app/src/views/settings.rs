//! Unified Winc Settings host (`TabKind::Settings`) and standalone `.floatsuite/config/*.toml`
//! host wrapper — both 100% driven by the exact same `toml_editor` engine (`[meta]` + `[layout]`).
//!
//! No form sections, presets, or controls are hardcoded outside the `.toml` files:
//! - Opening `.floatsuite/config` lists every `.toml` file inside `.floatsuite/config/` in the
//!   left rail and embeds `toml_editor::show_toml_visual_canvas` on the right.
//! - Opening any individual `.floatsuite/config/*.toml` tab renders `toml_editor::show_toml_editor_with_host`
//!   with the exact same `TomlHostBridge` slots & actions — guaranteed 100% WYSIWYG visual parity!

use std::path::{Path, PathBuf};

use cpui::{Color, FileDialog, IconName, Ui};

use crate::actions::{Cmd, KeymapPreset, build_keymap_for, cmd_shortcut_label};
use crate::file_dialog::DialogPurpose;
use crate::state::{
    AiConnectionTestStatus, CaExportFormat, FloatSuiteApp, SettingsSection, ThemeMode,
    TomlEditMode, build_theme,
};
use crate::views::ai_sidebar::format_token_count;
use crate::views::toml_editor::{
    TomlEditorOutcome, TomlHostBridge, show_toml_editor_with_host, show_toml_visual_canvas,
};
use crate::views::toml_meta::TomlMeta;
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

/// Read-only host snapshot captured before borrowing `&mut FileTabState` for `TomlHostBridge`.
struct HostSlotSnapshot {
    is_dark: bool,
    ca_cert_path: String,
    theme_mode: ThemeMode,
    ai_test_status: AiConnectionTestStatus,
    ai_model_info: Option<crate::backend::AiModelInfo>,
    ai_model_info_loading: bool,
    ai_models: Vec<String>,
    ai_models_loading: bool,
    ai_save_notice: Option<String>,
    doc_dirty: bool,
    doc_is_ai: bool,
    plugins: Vec<(String, String, String, bool)>,
}

/// Interactive host slot events emitted during `render_slot` and applied after rendering.
#[derive(Default)]
struct HostSlotEvents {
    export_ca: bool,
    new_theme: Option<ThemeMode>,
    toggle_plugin: Option<String>,
    refresh_ai_info: bool,
    save_doc: bool,
    revert_doc: bool,
}

fn capture_host_snapshot(
    app: &FloatSuiteApp,
    doc_path: &Path,
    doc_dirty: bool,
    is_dark: bool,
) -> HostSlotSnapshot {
    HostSlotSnapshot {
        is_dark,
        ca_cert_path: app.backend.ca_cert_path().display().to_string(),
        theme_mode: app.theme_mode,
        ai_test_status: app.ai.settings_draft.test_status.clone(),
        ai_model_info: app.ai.model_info.clone(),
        ai_model_info_loading: app.ai.model_info_loading,
        ai_models: app.ai.models.clone(),
        ai_models_loading: app.ai.models_loading,
        ai_save_notice: app.ai.settings_draft.save_notice.clone(),
        doc_dirty,
        doc_is_ai: app.settings_section_for_path(doc_path) == Some(SettingsSection::Ai),
        plugins: app
            .plugins
            .list
            .iter()
            .map(|p| {
                (
                    p.manifest.id.clone(),
                    p.manifest.name.clone(),
                    p.manifest.description.clone(),
                    p.enabled,
                )
            })
            .collect(),
    }
}

fn render_host_slot(
    slot_id: &str,
    _label: Option<&str>,
    _description: Option<&str>,
    snap: &HostSlotSnapshot,
    events: &mut HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    match slot_id {
        "ai.connection_status" => {
            ui.column().w_fill().gap(6).children(|ui| {
                if snap.doc_is_ai && snap.doc_dirty {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui
                            .button("保存连接")
                            .small()
                            .outline()
                            .aria_label("保存 AI 连接配置")
                            .clicked()
                        {
                            events.save_doc = true;
                        }
                        if ui
                            .button("撤销修改")
                            .small()
                            .ghost()
                            .aria_label("撤销 AI 连接修改")
                            .clicked()
                        {
                            events.revert_doc = true;
                        }
                    });
                }
                match &snap.ai_test_status {
                    AiConnectionTestStatus::Idle => {
                        if !snap.doc_dirty
                            && let Some(notice) = snap.ai_save_notice.as_deref()
                        {
                            ui.text(format_args!("{notice}")).text_size(11.0).muted();
                        }
                    }
                    AiConnectionTestStatus::Testing => {
                        ui.text("正在测试连接并拉取 /models…")
                            .text_size(11.5)
                            .muted();
                    }
                    AiConnectionTestStatus::Ok {
                        model_count,
                        latency_ms,
                    } => {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.badge("连接成功").success();
                            ui.text(format_args!(
                                "已获取 {model_count} 个模型（{latency_ms} ms）"
                            ))
                            .text_size(11.5)
                            .muted();
                        });
                    }
                    AiConnectionTestStatus::Err(err) => {
                        ui.alert(format_args!("{err}"))
                            .title("连接测试失败")
                            .danger();
                    }
                }
            });
        }
        "ai.model_info" => {
            let strip_bg = if snap.is_dark {
                Color::hex(0x1e232d)
            } else {
                Color::hex(0xf5f6f9)
            };
            if let Some(info) = snap.ai_model_info.as_ref() {
                ui.row()
                    .w_fill()
                    .px(11)
                    .py(8)
                    .gap(8)
                    .rounded(7)
                    .bg(strip_bg)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Info).size(13).text_color(t.accent);
                        let mut parts = vec![format!("{} · {}", info.provider, info.name)];
                        if let Some(ctx) = info.limit_context {
                            parts.push(format!("上下文 {}", format_token_count(ctx)));
                        }
                        if let Some(out) = info.limit_output {
                            parts.push(format!("输出 {}", format_token_count(out)));
                        }
                        if let (Some(c_in), Some(c_out)) = (info.cost_input, info.cost_output) {
                            parts.push(format!("${c_in:.2}/${c_out:.2}/1M"));
                        }
                        if info.reasoning {
                            parts.push("推理".to_owned());
                        }
                        if info.tool_call {
                            parts.push("工具调用".to_owned());
                        }
                        ui.text(format_args!("{}", parts.join(" · ")))
                            .text_size(11.5)
                            .tabular_nums(true)
                            .muted()
                            .w_fill()
                            .truncate();
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("刷新参数")
                                .icon(IconName::Refresh)
                                .icon_only()
                                .small()
                                .ghost()
                                .loading(snap.ai_model_info_loading)
                                .aria_label("刷新设置模型参数")
                                .tooltip("重新查询 models.dev 参数")
                                .clicked()
                            {
                                events.refresh_ai_info = true;
                            }
                        });
                    });
            } else if snap.ai_model_info_loading {
                ui.text("正在匹配 models.dev 模型参数…")
                    .text_size(11.5)
                    .muted();
            }
        }
        "proxy.ca_export" => {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(2).w_fill().children(|ui| {
                        ui.text("Root CA 证书").text_sm();
                        ui.text(format_args!("{}", snap.ca_cert_path))
                            .text_size(11.0)
                            .mono()
                            .muted()
                            .truncate();
                    });
                    if ui
                        .button("导出 CA 证书 (PEM)")
                        .icon(IconName::Shield)
                        .small()
                        .outline()
                        .aria_label("设置页导出 CA 证书")
                        .clicked()
                    {
                        events.export_ca = true;
                    }
                });
        }
        "workbench.appearance" => {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(2).children(|ui| {
                        ui.text("界面外观").text_sm();
                        ui.text("在 Winc 浅色与深色浮岛主题之间切换（即时生效）")
                            .text_size(11.5)
                            .muted();
                    });
                    let mut mode = snap.theme_mode;
                    if ui
                        .segmented(&mut mode)
                        .small()
                        .aria_label("界面外观")
                        .children(|s| {
                            s.item(ThemeMode::Light, "浅色");
                            s.item(ThemeMode::Dark, "深色");
                        })
                    {
                        events.new_theme = Some(mode);
                    }
                });
        }
        "workbench.shortcuts" => {
            let sheet_bg = if snap.is_dark {
                Color::hex(0x1b2029)
            } else {
                Color::hex(0xf8f9fb)
            };
            let bindings: [(&str, Cmd); 8] = [
                ("打开设置", Cmd::OpenSettings),
                ("切换 AI 助手面板", Cmd::ToggleAiPanel),
                ("折叠/展开侧栏", Cmd::ToggleSidebar),
                ("切换底部终端", Cmd::ToggleBottomTerminal),
                ("新建终端标签", Cmd::NewTerminal),
                ("发送 Repeater 请求", Cmd::SendRepeater),
                ("保存当前标签页", Cmd::SaveActiveTab),
                ("关闭当前标签页", Cmd::CloseActiveTab),
            ];
            ui.column()
                .w_fill()
                .p(10)
                .gap(6)
                .rounded(8)
                .bg(sheet_bg)
                .children(|ui| {
                    for (label, cmd) in bindings {
                        let key_text = cmd_shortcut_label(ui, cmd);
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(label).text_size(12.0).muted();
                                if !key_text.is_empty() {
                                    ui.kbd(format_args!("{key_text}"));
                                }
                            });
                    }
                });
        }
        "plugins.list" => {
            if snap.plugins.is_empty() {
                ui.text("当前工作区与全局目录下暂无已加载的 .plugin/ 插件包")
                    .text_size(12.0)
                    .muted();
            } else {
                ui.column().w_fill().gap(10).children(|ui| {
                    for (idx, (id, name, desc, enabled)) in snap.plugins.iter().enumerate() {
                        if idx > 0 {
                            ui.separator();
                        }
                        let mut cur_enabled = *enabled;
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(12)
                            .children(|ui| {
                                ui.column().gap(2).w_fill().children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(name.as_str()).text_sm();
                                        ui.text(format_args!("({id})"))
                                            .mono()
                                            .text_size(11.0)
                                            .muted();
                                    });
                                    if !desc.is_empty() {
                                        ui.text(desc.as_str()).text_size(11.5).muted();
                                    }
                                });
                                if ui
                                    .switch(&mut cur_enabled, "")
                                    .aria_label(format_args!("启用插件 {id}"))
                                    .changed()
                                {
                                    events.toggle_plugin = Some(id.clone());
                                }
                            });
                    }
                });
            }
        }
        _ => {}
    }
}

fn apply_host_outcomes(
    app: &mut FloatSuiteApp,
    doc_path: &Path,
    outcome: &TomlEditorOutcome,
    slot_events: HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    let prev_preset = app.keymap_preset;

    if outcome.revert_clicked || slot_events.revert_doc {
        app.revert_config_doc_path(doc_path);
    }

    if outcome.canvas.save_clicked || outcome.auto_save_now || slot_events.save_doc {
        if let Err(err) = app.save_config_doc_path(doc_path) {
            app.status_message = Some(err);
        } else if app.keymap_preset != prev_preset {
            ui.set_keymap(build_keymap_for(app.keymap_preset));
        }
    }

    if let Some(action_id) = outcome.action_clicked.as_deref() {
        match action_id {
            "ai.test_connection" => {
                let raw = app
                    .files
                    .values()
                    .find(|f| f.path == doc_path)
                    .or_else(|| app.config_docs.get(doc_path))
                    .map(|f| f.content.clone())
                    .unwrap_or_default();
                app.test_ai_connection_from_toml(&raw);
            }
            "plugins.reload" => {
                app.reload_plugins();
            }
            "proxy.export_ca" => {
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
            _ => {}
        }
    }

    if outcome.refresh_ai_models {
        app.refresh_ai_models();
    }
    if slot_events.refresh_ai_info {
        app.lookup_ai_model_info();
    }
    if slot_events.export_ca {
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
    if let Some(mode) = slot_events.new_theme {
        apply_theme_mode(app, mode, ui);
    }
    if let Some(plugin_id) = slot_events.toggle_plugin {
        app.toggle_plugin_enabled(&plugin_id);
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.plugins_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
    }
}

/// Renders the unified Winc two-column Settings tab (`TabKind::Settings`).
///
/// When a workspace is open, the left rail dynamically lists every `.toml` file inside
/// `.floatsuite/config/` and the right pane embeds the exact same `toml_editor` renderer used
/// when opening any `.floatsuite/config/*.toml` file standalone.
pub fn show_settings_tab(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let rail_bg = if is_dark {
        Color::hex(0x14171d)
    } else {
        Color::hex(0xf7f8fa)
    };
    let open_settings_key = cmd_shortcut_label(ui, Cmd::OpenSettings);

    if app.workspace.is_none() {
        show_no_workspace_settings(app, rail_bg, is_dark, &open_settings_key, ui);
        return;
    }

    // Build left-rail navigation entries from `.floatsuite/config/*.toml` (built-in + any custom `.toml`).
    let nav_items: Vec<(PathBuf, IconName, String, Option<SettingsSection>)> = app
        .config_nav_paths
        .iter()
        .map(|path| {
            let sec = app.settings_section_for_path(path);
            let raw_doc = app
                .files
                .values()
                .find(|f| &f.path == path)
                .or_else(|| app.config_docs.get(path));
            let parsed_meta = raw_doc
                .and_then(|d| toml::from_str::<toml::Table>(&d.content).ok())
                .map(|tbl| TomlMeta::from_table(&tbl))
                .filter(|m| m.present);
            let default_icon = match sec {
                Some(SettingsSection::Ai) => IconName::MessageSquare,
                Some(SettingsSection::Proxy) => IconName::Shield,
                Some(SettingsSection::Workbench) => IconName::Settings,
                Some(SettingsSection::Plugins) => IconName::Plug,
                None => IconName::FileConfig,
            };
            let icon = parsed_meta
                .as_ref()
                .and_then(|m| m.icon)
                .unwrap_or(default_icon);
            let fallback_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.toml")
                .to_owned();
            let label = parsed_meta
                .and_then(|m| m.title)
                .unwrap_or(fallback_name);
            (path.clone(), icon, label, sec)
        })
        .collect();

    let active_path: Option<PathBuf> = app
        .selected_config_path
        .clone()
        .filter(|p| nav_items.iter().any(|(k, _, _, _)| k == p))
        .or_else(|| {
            app.config_path_for_section(app.settings_section)
                .filter(|p| nav_items.iter().any(|(k, _, _, _)| k == p))
        })
        .or_else(|| nav_items.first().map(|(p, _, _, _)| p.clone()));

    let active_cfg_name = active_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml")
        .to_owned();

    let dirty_tab_id = active_path
        .as_deref()
        .and_then(|p| app.find_dirty_file_tab(p));

    let mut next_path: Option<(PathBuf, Option<SettingsSection>)> = None;
    let mut open_source_toml: Option<PathBuf> = None;
    let mut open_reset_confirm = false;
    let mut jump_dirty_tab: Option<u64> = None;
    let mut embedded_outcome: Option<(PathBuf, TomlEditorOutcome, HostSlotEvents)> = None;

    ui.row().fill().bg(t.background).children(|ui| {
        // Left navigation rail (196pt)
        ui.column()
            .w(196)
            .h_fill()
            .p(12)
            .gap(4)
            .bg(rail_bg)
            .children(|ui| {
                ui.text("设置").text_size(14.5).mx(6).my(4);

                ui.column().w_fill().gap(2).pt(4).children(|ui| {
                    for (path, icon, label, sec) in &nav_items {
                        let is_active = active_path.as_ref() == Some(path);
                        let mut clicked = false;
                        let row_resp = ui
                            .row()
                            .w_fill()
                            .h(30)
                            .px(2)
                            .items_center()
                            .rounded(7)
                            .when(is_active, |r| {
                                r.bg(active_tab_bg(is_dark)).text_color(t.accent)
                            })
                            .when(!is_active, |r| r.hover(|s| s.bg(t.muted)))
                            .children_with_response(|ui| {
                                if ui
                                    .button(label.as_str())
                                    .icon(*icon)
                                    .small()
                                    .ghost()
                                    .aria_label(label.as_str())
                                    .clicked()
                                {
                                    clicked = true;
                                }
                            })
                            .1;
                        if clicked || row_resp.clicked() {
                            next_path = Some((path.clone(), *sec));
                        }
                    }
                });

                ui.spacer();
                ui.separator();

                if let Some(cfg_path) = active_path.clone() {
                    let mut reset_clicked = false;
                    let reset_row = ui
                        .row()
                        .w_fill()
                        .h(28)
                        .px(2)
                        .items_center()
                        .rounded(7)
                        .hover(|s| s.bg(t.muted))
                        .children_with_response(|ui| {
                            if ui
                                .button("恢复默认配置")
                                .icon(IconName::Refresh)
                                .small()
                                .ghost()
                                .aria_label("恢复当前配置默认值")
                                .clicked()
                            {
                                reset_clicked = true;
                            }
                        })
                        .1;
                    if reset_clicked || reset_row.clicked() {
                        open_reset_confirm = true;
                    }

                    let mut src_clicked = false;
                    let src_row = ui
                        .row()
                        .w_fill()
                        .h(28)
                        .px(2)
                        .items_center()
                        .rounded(7)
                        .hover(|s| s.bg(t.muted))
                        .children_with_response(|ui| {
                            if ui
                                .button(format_args!("查看 {active_cfg_name} 源码"))
                                .icon(IconName::FileCode)
                                .small()
                                .ghost()
                                .aria_label("查看当前配置文件源码")
                                .clicked()
                            {
                                src_clicked = true;
                            }
                        })
                        .1;
                    if src_clicked || src_row.clicked() {
                        open_source_toml = Some(cfg_path);
                    }
                }

                ui.text(format_args!("{open_settings_key} · 实时热重载"))
                    .text_size(10.5)
                    .muted()
                    .mx(6)
                    .my(2);
            });

        // Crisp hairline vertical divider
        ui.column().w(1).h_fill().bg(t.border).children(|_| {});

        // Right pane: 100% unified TOML visual renderer (identical to opening the `.toml` standalone!)
        ui.column().fill().children(|ui| {
            if let Some(tab_id) = dirty_tab_id {
                ui.row()
                    .w_fill()
                    .px(28)
                    .pt(14)
                    .children(|ui| {
                        ui.row()
                            .w_fill()
                            .max_w(680)
                            .px(12)
                            .py(8)
                            .gap(10)
                            .rounded(8)
                            .bg(t.warning.alpha(if is_dark { 0.16 } else { 0.10 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(format_args!(
                                    "{active_cfg_name} 在独立标签页存在未保存修改"
                                ))
                                .text_size(11.5)
                                .w_fill();
                                if ui
                                    .button("跳转查看")
                                    .small()
                                    .outline()
                                    .aria_label("跳转到未保存配置标签")
                                    .clicked()
                                {
                                    jump_dirty_tab = Some(tab_id);
                                }
                            });
                    });
            }

            if let Some(path) = active_path.as_ref() {
                let open_fid = app
                    .files
                    .iter()
                    .find(|(_, f)| &f.path == path)
                    .map(|(&id, _)| id);
                let doc_dirty = open_fid
                    .and_then(|fid| app.files.get(&fid).map(|f| f.dirty))
                    .or_else(|| app.config_docs.get(path).map(|f| f.dirty))
                    .unwrap_or(false);
                let snap = capture_host_snapshot(app, path, doc_dirty, is_dark);
                let mut slot_events = HostSlotEvents::default();

                let doc_mut = if let Some(fid) = open_fid {
                    app.files.get_mut(&fid)
                } else {
                    app.config_docs.get_mut(path)
                };

                if let Some(doc) = doc_mut {
                    let parsed = toml::from_str::<toml::Table>(&doc.content);
                    let meta = parsed
                        .as_ref()
                        .map(TomlMeta::from_table)
                        .unwrap_or_default();
                    let ai_models = snap.ai_models.as_slice();
                    let ai_models_loading = snap.ai_models_loading;
                    let mut render_slot =
                        |slot_id: &str, lbl: Option<&str>, desc: Option<&str>, ui: &mut Ui<'_>| {
                            render_host_slot(slot_id, lbl, desc, &snap, &mut slot_events, ui);
                        };
                    let host = TomlHostBridge {
                        ai_models,
                        ai_models_loading,
                        render_slot: &mut render_slot,
                    };
                    let out =
                        show_toml_visual_canvas(doc, parsed, &meta, Some(host), true, ui);
                    if let Some(fid) = open_fid
                        && let Some(dirty) = out.canvas.dirty_changed
                        && let Some(tab) = app
                            .tabs
                            .iter_mut()
                            .find(|tb| tb.kind == crate::state::TabKind::File(fid))
                    {
                        tab.dirty = dirty;
                    }
                    embedded_outcome = Some((path.clone(), out, slot_events));
                }
            }
        });
    });

    if let Some((path, out, slot_events)) = embedded_outcome {
        apply_host_outcomes(app, &path, &out, slot_events, ui);
    }

    if open_reset_confirm {
        ui.open_dialog("reset_settings_section_confirm");
    }
    let reset_desc = format!(
        "确定要将 {active_cfg_name} 恢复为默认值吗？当前分组中的自定义配置将被覆盖并立即生效。"
    );
    if ui
        .alert_dialog("reset_settings_section_confirm", "恢复默认配置？")
        .description(reset_desc.as_str())
        .cancel("取消")
        .confirm("恢复默认")
        .danger()
        .confirmed()
        && let Some(path) = active_path.as_deref()
        && let Err(err) = app.reset_config_path_to_defaults(path)
    {
        app.status_message = Some(err);
    }

    if let Some((path, sec)) = next_path {
        app.selected_config_path = Some(path);
        if let Some(s) = sec {
            app.settings_section = s;
            if s == SettingsSection::Ai {
                app.on_ai_panel_opened();
            } else if s == SettingsSection::Plugins {
                app.plugins.list = app.backend.plugin_manager().list_plugins();
            }
        }
    }
    if let Some(path) = open_source_toml {
        app.open_file_tab(path);
        if let Some(tid) = app.active_tab_id
            && let Some(tab) = app.tabs.iter().find(|tb| tb.id == tid)
            && let crate::state::TabKind::File(fid) = tab.kind
            && let Some(file) = app.files.get_mut(&fid)
        {
            file.toml_mode = TomlEditMode::Source;
        }
    }
    if let Some(tid) = jump_dirty_tab {
        app.active_tab_id = Some(tid);
    }
}

/// Renders a standalone `.floatsuite/config/*.toml` tab using the exact same `toml_editor` engine
/// and `TomlHostBridge` as the unified Settings tab (`TabKind::Settings`).
pub fn show_standalone_config_toml_tab(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    file_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let (doc_path, doc_dirty, load_failed, load_err) = {
        let Some(file) = app.files.get(&file_id) else {
            return;
        };
        (
            file.path.clone(),
            file.dirty,
            file.load_failed,
            file.error.clone(),
        )
    };

    if load_failed {
        let msg = load_err
            .as_deref()
            .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
        ui.column().fill().bg(t.background).p(16).children(|ui| {
            ui.alert(format_args!("{msg}"))
                .title("无法读取文件")
                .danger();
        });
        return;
    }

    let editor_plugin_actions =
        app.plugin_actions_for_target(floatsuite_plugin::ActionTarget::Editor);
    let snap = capture_host_snapshot(app, &doc_path, doc_dirty, is_dark);
    let mut slot_events = HostSlotEvents::default();

    let outcome = if let Some(file) = app.files.get_mut(&file_id) {
        let ai_models = snap.ai_models.as_slice();
        let ai_models_loading = snap.ai_models_loading;
        let mut render_slot =
            |slot_id: &str, lbl: Option<&str>, desc: Option<&str>, ui: &mut Ui<'_>| {
                render_host_slot(slot_id, lbl, desc, &snap, &mut slot_events, ui);
            };
        let host = TomlHostBridge {
            ai_models,
            ai_models_loading,
            render_slot: &mut render_slot,
        };
        show_toml_editor_with_host(
            file,
            title,
            &app.clipboard,
            &editor_plugin_actions,
            Some(host),
            true,
            ui,
        )
    } else {
        TomlEditorOutcome::default()
    };

    if let Some(dirty) = outcome.canvas.dirty_changed {
        app.set_tab_dirty(tab_id, dirty);
    }

    let dialog_id = format!("reset_standalone_config_{file_id}");
    if outcome.reset_defaults_clicked {
        ui.open_dialog(dialog_id.as_str());
    }
    let reset_desc = format!(
        "确定要将 {title} 恢复为默认值吗？当前自定义配置将被覆盖并立即生效。"
    );
    if ui
        .alert_dialog(dialog_id.as_str(), "恢复默认配置？")
        .description(reset_desc.as_str())
        .cancel("取消")
        .confirm("恢复默认")
        .danger()
        .confirmed()
        && let Err(err) = app.reset_config_path_to_defaults(&doc_path)
    {
        app.status_message = Some(err);
    }

    apply_host_outcomes(app, &doc_path, &outcome, slot_events, ui);

    if let Some((inv, selection)) = outcome.canvas.plugin_action {
        app.trigger_editor_plugin_action(
            file_id,
            selection,
            inv.plugin_id,
            inv.plugin_name,
            inv.action_id,
            inv.action_title,
        );
    }
}

fn show_no_workspace_settings(
    app: &mut FloatSuiteApp,
    rail_bg: Color,
    is_dark: bool,
    open_settings_key: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let active_section = app.settings_section;
    let mut next_section: Option<SettingsSection> = None;
    let mut new_theme: Option<ThemeMode> = None;
    let mut new_preset: Option<KeymapPreset> = None;

    ui.row().fill().bg(t.background).children(|ui| {
        ui.column()
            .w(196)
            .h_fill()
            .p(12)
            .gap(4)
            .bg(rail_bg)
            .children(|ui| {
                ui.text("设置").text_size(14.5).mx(6).my(4);
                let nav_items: [(SettingsSection, IconName, &str); 4] = [
                    (SettingsSection::Ai, IconName::MessageSquare, "AI 助手"),
                    (SettingsSection::Proxy, IconName::Shield, "代理与 TLS"),
                    (SettingsSection::Workbench, IconName::Settings, "工作台与快捷键"),
                    (SettingsSection::Plugins, IconName::Plug, "插件控制"),
                ];
                ui.column().w_fill().gap(2).pt(4).children(|ui| {
                    for (sec, icon, label) in nav_items {
                        let is_active = active_section == sec;
                        let mut clicked = false;
                        let row_resp = ui
                            .row()
                            .w_fill()
                            .h(30)
                            .px(2)
                            .items_center()
                            .rounded(7)
                            .when(is_active, |r| {
                                r.bg(active_tab_bg(is_dark)).text_color(t.accent)
                            })
                            .when(!is_active, |r| r.hover(|s| s.bg(t.muted)))
                            .children_with_response(|ui| {
                                if ui
                                    .button(label)
                                    .icon(icon)
                                    .small()
                                    .ghost()
                                    .aria_label(label)
                                    .clicked()
                                {
                                    clicked = true;
                                }
                            })
                            .1;
                        if clicked || row_resp.clicked() {
                            next_section = Some(sec);
                        }
                    }
                });
                ui.spacer();
                ui.text(format_args!("{open_settings_key}"))
                    .text_size(10.5)
                    .muted()
                    .mx(6)
                    .my(2);
            });

        ui.column().w(1).h_fill().bg(t.border).children(|_| {});

        ui.scroll().fill().px(28).py(22).children(|ui| {
            ui.column().w_fill().max_w(680).gap(16).children(|ui| match active_section {
                SettingsSection::Ai => show_no_workspace_placeholder(
                    app,
                    IconName::MessageSquare,
                    "打开一个工作区后即可配置 AI 助手（保存至 .floatsuite/config/ai.toml）",
                    ui,
                ),
                SettingsSection::Plugins => show_no_workspace_placeholder(
                    app,
                    IconName::Plug,
                    "打开一个工作区后即可管理 QuickJS 插件启用状态（保存至 plugins.toml）",
                    ui,
                ),
                SettingsSection::Proxy => {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text("代理与 TLS").text_size(16.0);
                        ui.text("当前未打开工作区，修改仅在本次运行生效；打开工作区后持久化至 proxy.toml")
                            .text_size(12.0)
                            .muted();
                    });
                    ui.separator();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(12)
                        .children(|ui| {
                            ui.text("默认监听地址").text_sm();
                            ui.text_input(&mut app.proxy.listen_addr_input)
                                .mono()
                                .small()
                                .w(220)
                                .aria_label("TOML listen_addr");
                        });
                }
                SettingsSection::Workbench => {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text("工作台与快捷键").text_size(16.0);
                        ui.text("外观与键位方案（打开工作区后持久化至 workbench.toml）")
                            .text_size(12.0)
                            .muted();
                    });
                    ui.separator();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(12)
                        .children(|ui| {
                            ui.text("界面外观").text_sm();
                            let mut mode = app.theme_mode;
                            if ui
                                .segmented(&mut mode)
                                .small()
                                .aria_label("界面外观")
                                .children(|s| {
                                    s.item(ThemeMode::Light, "浅色");
                                    s.item(ThemeMode::Dark, "深色");
                                })
                            {
                                new_theme = Some(mode);
                            }
                        });
                    ui.separator();
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(12)
                        .children(|ui| {
                            ui.text("键位方案").text_sm();
                            let mut preset = app.keymap_preset;
                            if ui
                                .segmented(&mut preset)
                                .small()
                                .aria_label("键位方案")
                                .children(|s| {
                                    s.item(KeymapPreset::VsCode, "VS Code");
                                    s.item(KeymapPreset::Idea, "IntelliJ IDEA");
                                })
                            {
                                new_preset = Some(preset);
                            }
                        });
                }
            });
        });
    });

    if let Some(sec) = next_section {
        app.settings_section = sec;
    }
    if let Some(mode) = new_theme {
        apply_theme_mode(app, mode, ui);
    }
    if let Some(preset) = new_preset {
        app.set_keymap_preset(preset);
        ui.set_keymap(build_keymap_for(preset));
    }
}

fn show_no_workspace_placeholder(
    app: &mut FloatSuiteApp,
    icon: IconName,
    message: &str,
    ui: &mut Ui<'_>,
) {
    let mut open_folder = false;
    ui.column()
        .w_fill()
        .py(48)
        .gap(14)
        .items_center()
        .children(|ui| {
            show_quiet_empty(ui, icon, message);
            if ui
                .button("打开工作区文件夹")
                .icon(IconName::FolderOpen)
                .small()
                .primary()
                .aria_label("打开工作区文件夹")
                .clicked()
            {
                open_folder = true;
            }
        });
    if open_folder {
        app.show_file_dialog(
            ui,
            DialogPurpose::OpenFolder,
            FileDialog::open_folder().title("打开目录"),
        );
    }
}

pub fn apply_theme_mode(app: &mut FloatSuiteApp, mode: ThemeMode, ui: &mut Ui<'_>) {
    if app.theme_mode != mode {
        app.theme_mode = mode;
        ui.set_theme(build_theme(mode));
    }
}
