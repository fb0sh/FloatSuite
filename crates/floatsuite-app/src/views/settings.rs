//! Unified Winc two-column Settings tab (`TabKind::Settings`) and shared visual form helpers
//! synchronized with `.floatsuite/config/{ai,proxy,workbench,plugins}.toml`.

use cpui::{Color, FileDialog, IconName, Ui};

use crate::actions::{Cmd, KeymapPreset, build_keymap_for, cmd_shortcut_label};
use crate::file_dialog::DialogPurpose;
use crate::state::{
    AiConnectionTestStatus, CaExportFormat, FloatSuiteApp, SettingsSection, ThemeMode,
    TomlEditMode, build_theme,
};
use crate::views::ai_sidebar::{format_token_count, reasoning_label};
use crate::views::file_editor::show_code_canvas;
use crate::views::toml_meta::TomlMeta;
use crate::views::{active_tab_bg, show_quiet_empty, with_chrome_icons};

/// Built-in AI API provider presets for quick base URL setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiProviderPreset {
    OpenAi,
    DeepSeek,
    OpenRouter,
    Ollama,
    Custom,
}

impl AiProviderPreset {
    pub const ALL: [(AiProviderPreset, &'static str); 5] = [
        (Self::OpenAi, "OpenAI"),
        (Self::DeepSeek, "DeepSeek"),
        (Self::OpenRouter, "OpenRouter"),
        (Self::Ollama, "Ollama"),
        (Self::Custom, "自定义"),
    ];

    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("https://api.openai.com/v1"),
            Self::DeepSeek => Some("https://api.deepseek.com/v1"),
            Self::OpenRouter => Some("https://openrouter.ai/api/v1"),
            Self::Ollama => Some("http://127.0.0.1:11434/v1"),
            Self::Custom => None,
        }
    }

    pub fn from_base_url(url: &str) -> Self {
        let lower = url.trim().trim_end_matches('/').to_ascii_lowercase();
        if lower.starts_with("https://api.openai.com") {
            Self::OpenAi
        } else if lower.starts_with("https://api.deepseek.com") {
            Self::DeepSeek
        } else if lower.starts_with("https://openrouter.ai") {
            Self::OpenRouter
        } else if lower.starts_with("http://127.0.0.1:11434")
            || lower.starts_with("http://localhost:11434")
        {
            Self::Ollama
        } else {
            Self::Custom
        }
    }
}

fn normalized_host(url: &str) -> String {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, rest)| rest);
    without_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Applies theme mode consistently across all windows and `app.theme_mode`.
pub(crate) fn apply_theme_mode(app: &mut FloatSuiteApp, mode: ThemeMode, ui: &mut Ui<'_>) {
    if app.theme_mode == mode {
        return;
    }
    app.theme_mode = mode;
    let motion = ui.theme().motion;
    let mut light = build_theme(ThemeMode::Light);
    let mut dark = build_theme(ThemeMode::Dark);
    light.motion = motion;
    dark.motion = motion;
    ui.set_themes(light, dark);
    ui.set_appearance(match mode {
        ThemeMode::Light => cpui::Appearance::Light,
        ThemeMode::Dark => cpui::Appearance::Dark,
    });
}

/// Renders the unified Winc two-column Settings tab (`TabKind::Settings`).
pub fn show_settings_tab(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let rail_bg = if is_dark {
        Color::hex(0x1a1f28)
    } else {
        Color::hex(0xf5f6f9)
    };
    let open_settings_key = cmd_shortcut_label(ui, Cmd::OpenSettings);
    let active_section = app.settings_section;
    let active_cfg_path = app.workspace.as_ref().map(|ws| match active_section {
        SettingsSection::Ai => ws.ai_config_path(),
        SettingsSection::Proxy => ws.proxy_config_path(),
        SettingsSection::Workbench => ws.workbench_config_path(),
        SettingsSection::Plugins => ws.plugins_config_path(),
    });
    let active_cfg_name = match active_section {
        SettingsSection::Ai => "ai.toml",
        SettingsSection::Proxy => "proxy.toml",
        SettingsSection::Workbench => "workbench.toml",
        SettingsSection::Plugins => "plugins.toml",
    };

    let mut next_section: Option<SettingsSection> = None;
    let mut open_source_toml: Option<std::path::PathBuf> = None;
    let mut jump_dirty_tab: Option<u64> = None;
    let mut open_reset_confirm = false;

    let dirty_tab_id = active_cfg_path
        .as_deref()
        .and_then(|p| app.find_dirty_file_tab(p));

    ui.row().fill().bg(t.background).children(|ui| {
        // Left navigation rail (192pt, Winc subtle tinted sidebar)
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
                        ui.row()
                            .w_fill()
                            .rounded(7)
                            .when(is_active, |r| {
                                r.bg(active_tab_bg(is_dark)).text_color(t.accent)
                            })
                            .children(|ui| {
                                if ui
                                    .button(label)
                                    .icon(icon)
                                    .small()
                                    .ghost()
                                    .w_fill()
                                    .aria_label(label)
                                    .clicked()
                                {
                                    next_section = Some(sec);
                                }
                            });
                    }
                });

                ui.spacer();
                ui.separator();

                if let Some(cfg_path) = active_cfg_path.clone() {
                    if ui
                        .button("恢复默认配置")
                        .icon(IconName::Refresh)
                        .small()
                        .ghost()
                        .w_fill()
                        .aria_label("恢复当前配置默认值")
                        .clicked()
                    {
                        open_reset_confirm = true;
                    }
                    if ui
                        .button(format_args!("查看 {active_cfg_name} 源码"))
                        .icon(IconName::FileCode)
                        .small()
                        .ghost()
                        .w_fill()
                        .aria_label("查看当前配置文件源码")
                        .clicked()
                    {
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

        // Right scrollable settings content canvas
        ui.scroll().fill().px(28).py(22).children(|ui| {
            ui.column().w_fill().max_w(680).gap(16).children(|ui| {
                // Dirty .toml conflict warning banner (prevents silent overwrite)
                if let Some(tab_id) = dirty_tab_id {
                    ui.row()
                        .w_fill()
                        .px(12)
                        .py(8)
                        .gap(10)
                        .rounded(8)
                        .bg(t.warning.alpha(if is_dark { 0.16 } else { 0.10 }))
                        .items_center()
                        .children(|ui| {
                            ui.text(format_args!(
                                "{active_cfg_name} 在源码标签页存在未保存修改，在此应用将覆盖该文件的未保存编辑"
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
                }

                let section_meta = app.config_meta.get(&active_section).cloned();
                match active_section {
                    SettingsSection::Ai => show_ai_settings_section(app, section_meta.as_ref(), ui),
                    SettingsSection::Proxy => {
                        show_proxy_settings_section(app, section_meta.as_ref(), ui)
                    }
                    SettingsSection::Workbench => {
                        show_workbench_settings_section(app, section_meta.as_ref(), ui)
                    }
                    SettingsSection::Plugins => {
                        show_plugins_settings_section(app, section_meta.as_ref(), ui)
                    }
                }
            });
        });
    });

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
        && let Err(err) = app.reset_settings_section_to_defaults(active_section)
    {
        app.status_message = Some(err);
    }

    if let Some(sec) = next_section {
        app.settings_section = sec;
        if sec == SettingsSection::Ai {
            app.on_ai_panel_opened();
        } else if sec == SettingsSection::Plugins {
            app.plugins.list = app.backend.plugin_manager().list_plugins();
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

/// Renders a standalone built-in `.floatsuite/config/{ai,proxy,workbench,plugins}.toml` tab using
/// the exact same visual section view embedded inside the unified Settings tab (`TabKind::Settings`),
/// plus a slim `可视化 | 源码` toggle, `恢复默认`, and live syntax-highlighted source editor.
pub fn show_standalone_config_toml_tab(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    file_id: u64,
    section: SettingsSection,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let (mode, dirty, load_failed, load_err, parsed_meta) = {
        let Some(file) = app.files.get(&file_id) else {
            return;
        };
        let meta = toml::from_str::<toml::Table>(&file.content)
            .ok()
            .map(|tbl| TomlMeta::from_table(&tbl))
            .filter(|m| m.present);
        (
            file.toml_mode,
            file.dirty,
            file.load_failed,
            file.error.clone(),
            meta,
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

    let bar_bg = if is_dark {
        Color::hex(0x1c2029)
    } else {
        Color::hex(0xfafbfc)
    };
    let seg_bg = if is_dark {
        Color::hex(0x252a36)
    } else {
        Color::hex(0xedeff3)
    };
    let seg_active_bg = if is_dark {
        Color::hex(0x323949)
    } else {
        Color::hex(0xffffff)
    };

    let default_icon = match section {
        SettingsSection::Ai => IconName::MessageSquare,
        SettingsSection::Proxy => IconName::Shield,
        SettingsSection::Workbench => IconName::Settings,
        SettingsSection::Plugins => IconName::Plug,
    };
    let header_icon = parsed_meta
        .as_ref()
        .and_then(|m| m.icon)
        .unwrap_or(default_icon);
    let header_subtitle = parsed_meta
        .as_ref()
        .and_then(|m| m.subtitle.as_deref())
        .unwrap_or("保存后自动热重载");

    let mut next_mode: Option<TomlEditMode> = None;
    let mut want_save = false;
    let mut dirty_update: Option<bool> = None;
    let mut open_reset_confirm = false;
    let mut editor_plugin_act: Option<(
        crate::views::plugin_menu::PluginMenuInvocation,
        Option<String>,
    )> = None;

    ui.column().fill().bg(t.background).children(|ui| {
        // Slim Winc top strip matching generic `.toml` tabs
        ui.row()
            .w_fill()
            .h(34)
            .px(12)
            .gap(8)
            .items_center()
            .bg(bar_bg)
            .children(|ui| {
                ui.icon(header_icon).text_color(t.muted_foreground);
                ui.text(title).text_size(12.5);
                ui.text(header_subtitle).text_size(11.5).muted();
                if dirty {
                    ui.badge("未保存").warning();
                }

                ui.spacer();

                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(7)
                    .bg(seg_bg)
                    .items_center()
                    .children(|ui| {
                        let vis_active = mode == TomlEditMode::Visual;
                        let src_active = mode == TomlEditMode::Source;

                        ui.row()
                            .rounded(5)
                            .when(vis_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("可视化")
                                    .small()
                                    .ghost()
                                    .aria_label("TOML 可视化模式")
                                    .clicked()
                                {
                                    next_mode = Some(TomlEditMode::Visual);
                                }
                            });

                        ui.row()
                            .rounded(5)
                            .when(src_active, |r| r.bg(seg_active_bg))
                            .children(|ui| {
                                if ui
                                    .button("源码")
                                    .small()
                                    .ghost()
                                    .aria_label("TOML 源码模式")
                                    .clicked()
                                {
                                    next_mode = Some(TomlEditMode::Source);
                                }
                            });
                    });

                if ui
                    .button("恢复默认")
                    .icon(IconName::Refresh)
                    .small()
                    .ghost()
                    .aria_label(format_args!("恢复全部默认 {title}"))
                    .tooltip("将该配置文件恢复为默认值")
                    .clicked()
                {
                    open_reset_confirm = true;
                }

                if mode == TomlEditMode::Source || dirty {
                    let save_btn = if dirty {
                        ui.button("保存")
                            .icon(IconName::Save)
                            .small()
                            .primary()
                            .aria_label(format_args!("保存 {title}"))
                    } else {
                        ui.button("保存")
                            .icon(IconName::Save)
                            .small()
                            .ghost()
                            .disabled(true)
                            .aria_label(format_args!("保存 {title}"))
                    };
                    if save_btn.clicked() {
                        want_save = true;
                    }
                }
            });

        ui.separator();

        match mode {
            TomlEditMode::Source => {
                let editor_plugin_actions =
                    app.plugin_actions_for_target(floatsuite_plugin::ActionTarget::Editor);
                if let Some(file) = app.files.get_mut(&file_id) {
                    let out = show_code_canvas(
                        file,
                        title,
                        &app.clipboard,
                        &editor_plugin_actions,
                        ui,
                    );
                    dirty_update = out.dirty_changed;
                    if out.save_clicked {
                        want_save = true;
                    }
                    editor_plugin_act = out.plugin_action;
                }
            }
            TomlEditMode::Visual => {
                let section_meta = parsed_meta
                    .as_ref()
                    .or_else(|| app.config_meta.get(&section))
                    .cloned();
                ui.scroll().fill().px(28).py(22).children(|ui| {
                    ui.column().w_fill().max_w(680).gap(16).children(|ui| {
                        if dirty {
                            ui.row()
                                .w_fill()
                                .px(12)
                                .py(8)
                                .gap(10)
                                .rounded(8)
                                .bg(t.warning.alpha(if is_dark { 0.16 } else { 0.10 }))
                                .items_center()
                                .children(|ui| {
                                    ui.text(format_args!(
                                        "{title} 在源码视图存在未保存修改，保存后将同步到下方表单"
                                    ))
                                    .text_size(11.5)
                                    .w_fill();
                                    if ui
                                        .button("保存并同步")
                                        .small()
                                        .primary()
                                        .clicked()
                                    {
                                        want_save = true;
                                    }
                                });
                        }
                        match section {
                            SettingsSection::Ai => {
                                show_ai_settings_section(app, section_meta.as_ref(), ui)
                            }
                            SettingsSection::Proxy => {
                                show_proxy_settings_section(app, section_meta.as_ref(), ui)
                            }
                            SettingsSection::Workbench => {
                                show_workbench_settings_section(app, section_meta.as_ref(), ui)
                            }
                            SettingsSection::Plugins => {
                                show_plugins_settings_section(app, section_meta.as_ref(), ui)
                            }
                        }
                    });
                });
            }
        }
    });

    let dialog_id = format!("reset_standalone_config_{file_id}");
    if open_reset_confirm {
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
        && let Err(err) = app.reset_settings_section_to_defaults(section)
    {
        app.status_message = Some(err);
    }

    if let Some(m) = next_mode
        && let Some(file) = app.files.get_mut(&file_id)
    {
        file.toml_mode = m;
    }
    if let Some(d) = dirty_update {
        app.set_tab_dirty(tab_id, d);
    }
    if want_save {
        app.save_active_tab();
    }
    if let Some((inv, selection)) = editor_plugin_act {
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

fn show_no_workspace_placeholder(
    app: &mut FloatSuiteApp,
    icon: IconName,
    message: &str,
    ui: &mut Ui<'_>,
) {
    let mut open_folder = false;
    ui.column().w_fill().py(48).gap(14).items_center().children(|ui| {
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

fn show_ai_settings_section(
    app: &mut FloatSuiteApp,
    meta: Option<&TomlMeta>,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    if app.workspace.is_none() {
        show_no_workspace_placeholder(
            app,
            IconName::MessageSquare,
            "打开一个工作区后即可配置 AI 助手（保存至 .floatsuite/config/ai.toml）",
            ui,
        );
        return;
    }

    app.sync_ai_settings_draft_from_workspace(false);

    let (saved_base_url, saved_api_key, current_model, current_max_tokens, current_reasoning) = {
        let ws = app.workspace.as_ref().expect("checked workspace");
        (
            ws.config.ai_base_url.clone(),
            ws.config.ai_api_key.clone(),
            ws.config.ai_model.clone(),
            ws.config.ai_max_tokens,
            ws.config.ai_reasoning_effort.clone(),
        )
    };
    let models = app.ai.models.clone();
    let model_info = app.ai.model_info.clone();
    let model_info_loading = app.ai.model_info_loading;
    let test_status = app.ai.settings_draft.test_status.clone();
    let dirty_conn = app.ai.settings_draft.dirty_connection;
    let host_changed = app.ai.settings_draft.host_changed_since_save;
    let save_notice = app.ai.settings_draft.save_notice.clone();

    let mut do_test_connection = false;
    let mut do_save_connection = false;
    let mut do_revert_connection = false;
    let mut do_refresh_models = false;
    let mut do_refresh_info = false;
    let mut new_model: Option<String> = None;
    let mut new_reasoning: Option<String> = None;
    let mut new_max_tokens: Option<u64> = None;
    let mut do_apply_models_dev = false;

    // Header (reads `[meta].title` / `[meta].description` from ai.toml for WYSIWYG parity)
    let page_title = meta.and_then(|m| m.title.as_deref()).unwrap_or("AI 助手");
    let page_desc = meta
        .and_then(|m| m.description.as_deref())
        .unwrap_or("配置 OpenAI 兼容对话接口、模型能力与推理强度，保存后立即生效");
    ui.row().w_fill().items_center().gap(10).children(|ui| {
        ui.column().gap(2).w_fill().children(|ui| {
            ui.text(page_title).text_size(16.0);
            ui.text(page_desc).text_size(12.0).muted();
        });
        if dirty_conn {
            ui.badge("有未保存变更").warning();
        } else if let Some(notice) = save_notice.as_deref() {
            ui.text(format_args!("{notice}")).text_size(11.0).muted();
        }
    });

    ui.separator();

    // Group 1: Provider & Connection (draft-protected so switching presets never leaks keys)
    ui.column().w_fill().gap(12).children(|ui| {
        ui.text("服务商与连接").text_size(13.0);

        // Quick provider presets
        ui.column().w_fill().gap(5).children(|ui| {
            ui.text("快捷预设").text_size(11.5).muted();
            let mut preset = AiProviderPreset::from_base_url(&app.ai.settings_draft.base_url);
            let changed = ui
                .segmented(&mut preset)
                .small()
                .aria_label("AI 服务商预设")
                .children(|s| {
                    for (val, label) in AiProviderPreset::ALL {
                        s.item(val, label);
                    }
                });
            if changed && let Some(url) = preset.default_base_url() {
                app.ai.settings_draft.base_url = url.to_owned();
                let new_host = normalized_host(url);
                let old_host = normalized_host(&saved_base_url);
                app.ai.settings_draft.dirty_connection =
                    app.ai.settings_draft.base_url.trim() != saved_base_url.trim()
                        || app.ai.settings_draft.api_key.trim() != saved_api_key.trim();
                app.ai.settings_draft.host_changed_since_save = !new_host.is_empty()
                    && new_host != old_host
                    && app.ai.settings_draft.api_key.trim() == saved_api_key.trim();
                app.ai.settings_draft.test_status = AiConnectionTestStatus::Idle;
                app.ai.settings_draft.save_notice = None;
            }
        });

        // Base URL
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text("接口地址 (Base URL)").text_sm();
            ui.text("请求将发往 {base_url}/chat/completions 与 {base_url}/models")
                .text_size(11.5)
                .muted();
            let resp = ui
                .text_input(&mut app.ai.settings_draft.base_url)
                .mono()
                .small()
                .w_fill()
                .placeholder("https://api.openai.com/v1")
                .aria_label("AI 接口地址")
                .response();
            if resp.changed() {
                let new_host = normalized_host(&app.ai.settings_draft.base_url);
                let old_host = normalized_host(&saved_base_url);
                app.ai.settings_draft.dirty_connection =
                    app.ai.settings_draft.base_url.trim() != saved_base_url.trim()
                        || app.ai.settings_draft.api_key.trim() != saved_api_key.trim();
                app.ai.settings_draft.host_changed_since_save = !new_host.is_empty()
                    && new_host != old_host
                    && app.ai.settings_draft.api_key.trim() == saved_api_key.trim();
                app.ai.settings_draft.save_notice = None;
            }
        });

        // API Key with native password masking + show/hide toggle
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text("API Key").text_sm();
            ui.text("仅保存在当前工作区的 .floatsuite/config/ai.toml；本地无鉴权网关可留空")
                .text_size(11.5)
                .muted();
            let show_key = app.ai.settings_draft.show_api_key;
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                let mut inp = ui
                    .text_input(&mut app.ai.settings_draft.api_key)
                    .mono()
                    .small()
                    .w_fill()
                    .placeholder("sk-...")
                    .aria_label("AI API Key");
                if !show_key {
                    inp = inp.password();
                }
                if inp.changed() {
                    app.ai.settings_draft.dirty_connection =
                        app.ai.settings_draft.base_url.trim() != saved_base_url.trim()
                            || app.ai.settings_draft.api_key.trim() != saved_api_key.trim();
                    app.ai.settings_draft.host_changed_since_save = false;
                    app.ai.settings_draft.save_notice = None;
                }
                if ui
                    .button(if show_key { "隐藏" } else { "显示" })
                    .small()
                    .outline()
                    .aria_label("切换 API Key 显隐")
                    .clicked()
                {
                    app.ai.settings_draft.show_api_key = !app.ai.settings_draft.show_api_key;
                }
            });
            if host_changed && !app.ai.settings_draft.api_key.trim().is_empty() {
                ui.text("已切换服务商，请确认或更新 API Key 后再测试或保存")
                    .text_size(11.0)
                    .text_color(t.warning);
            }
        });

        // Connection test & explicit commit action row
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let is_testing = matches!(test_status, AiConnectionTestStatus::Testing);
            let test_label = if dirty_conn {
                "测试连接并保存"
            } else {
                "测试连接并拉取模型"
            };
            if ui
                .button(test_label)
                .icon(IconName::Refresh)
                .small()
                .primary()
                .loading(is_testing)
                .aria_label("测试 AI 连接")
                .clicked()
            {
                do_test_connection = true;
            }
            if dirty_conn {
                if ui
                    .button("仅保存")
                    .small()
                    .outline()
                    .aria_label("保存 AI 连接配置")
                    .clicked()
                {
                    do_save_connection = true;
                }
                if ui
                    .button("撤销")
                    .small()
                    .ghost()
                    .aria_label("撤销 AI 连接修改")
                    .clicked()
                {
                    do_revert_connection = true;
                }
            }
            match &test_status {
                AiConnectionTestStatus::Idle => {}
                AiConnectionTestStatus::Testing => {
                    ui.text("正在连接…").text_size(11.5).muted();
                }
                AiConnectionTestStatus::Ok {
                    model_count,
                    latency_ms,
                } => {
                    ui.row().gap(5).items_center().children(|ui| {
                        ui.canvas(6, 6).pointer_events_none().paint(|p| {
                            p.rounded(cpui::Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, t.success);
                        });
                        ui.text(format_args!(
                            "已连通 · {model_count} 个模型 · {latency_ms}ms"
                        ))
                        .text_size(11.5)
                        .tabular_nums(true)
                        .text_color(t.success);
                    });
                }
                AiConnectionTestStatus::Err(err) => {
                    ui.text(format_args!("{err}"))
                        .text_size(11.5)
                        .text_color(t.danger)
                        .truncate();
                }
            }
        });
    });

    ui.separator();

    // Group 2: Model & Generation Parameters
    ui.column().w_fill().gap(12).children(|ui| {
        ui.text("模型与生成参数").text_size(13.0);

        // Default model: filterable & creatable combobox
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text("默认模型").text_sm();
            ui.text("可从接口返回的模型列表筛选，或直接输入任意模型 ID")
                .text_size(11.5)
                .muted();
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                let mut options: Vec<(String, String)> = models
                    .iter()
                    .map(|id| (id.clone(), id.clone()))
                    .collect();
                let mut picked = current_model.clone();
                if !picked.is_empty() && !options.iter().any(|(v, _)| v == &picked) {
                    options.insert(0, (picked.clone(), picked.clone()));
                }
                let mut created: Option<String> = None;
                let changed = ui
                    .combobox(&mut picked, &options)
                    .creatable(&mut created)
                    .placeholder("选择或输入模型 ID…")
                    .small()
                    .w_fill()
                    .aria_label("默认 AI 模型")
                    .changed();
                if let Some(custom_id) = created {
                    let trimmed = custom_id.trim();
                    if !trimmed.is_empty() {
                        new_model = Some(trimmed.to_owned());
                    }
                } else if changed && picked != current_model {
                    new_model = Some(picked);
                }
                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("刷新模型")
                        .icon(IconName::Refresh)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label("刷新设置模型列表")
                        .tooltip("重新获取 GET /models")
                        .clicked()
                    {
                        do_refresh_models = true;
                    }
                });
            });
        });

        // Compact model capability strip from models.dev
        let strip_bg = if is_dark {
            Color::hex(0x1e232d)
        } else {
            Color::hex(0xf5f6f9)
        };
        if let Some(info) = model_info.as_ref() {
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
                            .aria_label("刷新设置模型参数")
                            .tooltip("重新从 models.dev 匹配模型参数")
                            .clicked()
                        {
                            do_refresh_info = true;
                        }
                    });
                });
        } else if model_info_loading {
            ui.text("正在从 models.dev 匹配模型参数与推理档位…")
                .text_size(11.5)
                .muted();
        } else {
            ui.text("目录中未匹配到该模型参数，下方输出上限与推理强度将按手动值发送")
                .text_size(11.5)
                .muted();
        }

        // Reasoning effort segmented control
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("推理强度 (reasoning_effort)").text_sm();
                    ui.text("推理模型启用思考深度；不传则由服务端默认决定")
                        .text_size(11.5)
                        .muted();
                });
                let levels: Vec<(String, String)> = model_info
                    .as_ref()
                    .filter(|i| !i.reasoning_options.is_empty())
                    .map(|i| {
                        i.reasoning_options
                            .iter()
                            .map(|lvl| (lvl.clone(), reasoning_label(lvl).to_owned()))
                            .collect()
                    })
                    .unwrap_or_else(|| {
                        vec![
                            (String::new(), "不传".to_owned()),
                            ("low".to_owned(), "低".to_owned()),
                            ("medium".to_owned(), "中".to_owned()),
                            ("high".to_owned(), "高".to_owned()),
                        ]
                    });
                let mut selected_eff = current_reasoning.clone();
                if ui
                    .segmented(&mut selected_eff)
                    .small()
                    .aria_label("AI 推理强度")
                    .children(|s| {
                        for (val, label) in &levels {
                            s.item(val.clone(), label.as_str());
                        }
                    })
                {
                    new_reasoning = Some(selected_eff);
                }
            });

        // Max output tokens
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("最大输出 Tokens (max_tokens)").text_sm();
                    ui.text("0 表示不传；支持 models.dev 的模型会自动按输出上限填充")
                        .text_size(11.5)
                        .muted();
                });
                ui.row().gap(6).items_center().children(|ui| {
                    let resp = ui
                        .text_input(&mut app.ai.settings_draft.max_tokens_text)
                        .mono()
                        .small()
                        .w(120)
                        .placeholder("0")
                        .aria_label("AI 最大输出 Tokens")
                        .response();
                    if resp.submitted() || resp.lost_focus() {
                        let parsed = app
                            .ai
                            .settings_draft
                            .max_tokens_text
                            .trim()
                            .parse::<u64>()
                            .unwrap_or(0);
                        if parsed != current_max_tokens {
                            new_max_tokens = Some(parsed);
                        }
                    }
                    if ui
                        .button("自动")
                        .small()
                        .ghost()
                        .aria_label("重置最大输出 Tokens")
                        .tooltip("恢复为自动（0 或模型上限）")
                        .clicked()
                    {
                        let auto_val = model_info
                            .as_ref()
                            .and_then(|i| i.limit_output)
                            .unwrap_or(0);
                        app.ai.settings_draft.max_tokens_text = auto_val.to_string();
                        new_max_tokens = Some(auto_val);
                    }
                });
            });
    });

    ui.separator();

    // Group 3: Collapsible Advanced Settings (models.dev URL)
    ui.column().w_fill().gap(8).children(|ui| {
        let open = app.ai.settings_draft.advanced_open;
        let chev = if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        if ui
            .button("高级选项（models.dev 元数据目录）")
            .icon(chev)
            .small()
            .ghost()
            .aria_label("展开 AI 高级选项")
            .clicked()
        {
            app.ai.settings_draft.advanced_open = !open;
        }
        if app.ai.settings_draft.advanced_open {
            ui.column().w_fill().pl(14).gap(6).children(|ui| {
                ui.text("用于自动匹配上下文/输出上限与推理档位；留空可关闭查询")
                    .text_size(11.5)
                    .muted();
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.text_input(&mut app.ai.settings_draft.models_dev_url)
                        .mono()
                        .small()
                        .w_fill()
                        .placeholder("https://models.dev/api.json")
                        .aria_label("models.dev 目录地址");
                    if ui
                        .button("应用并匹配")
                        .small()
                        .outline()
                        .aria_label("应用 models.dev 地址")
                        .clicked()
                    {
                        do_apply_models_dev = true;
                    }
                });
            });
        }
    });

    // Apply emitted actions outside UI borrow
    if do_test_connection {
        app.test_ai_connection_from_draft();
    }
    if do_save_connection {
        app.commit_ai_settings_draft(true);
    }
    if do_revert_connection {
        app.sync_ai_settings_draft_from_workspace(true);
        app.ai.settings_draft.test_status = AiConnectionTestStatus::Idle;
    }
    if do_refresh_models {
        app.refresh_ai_models();
    }
    if do_refresh_info {
        app.lookup_ai_model_info();
    }
    if let Some(m) = new_model {
        app.select_ai_model(m);
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.ai_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
        app.ai.settings_draft.save_notice = Some("已同步到 ai.toml".to_owned());
    }
    if let Some(eff) = new_reasoning {
        app.set_ai_reasoning_effort(eff);
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.ai_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
        app.ai.settings_draft.save_notice = Some("已同步到 ai.toml".to_owned());
    }
    if let Some(max_tok) = new_max_tokens
        && let Some(ws) = app.workspace.as_mut()
    {
        ws.config.ai_max_tokens = max_tok;
        let ai_path = ws.ai_config_path();
        if let Err(err) = app.persist_ai_config() {
            app.ai.last_error = Some(err);
        } else {
            app.sync_open_config_file_tab(&ai_path);
            app.ai.settings_draft.save_notice = Some("已同步到 ai.toml".to_owned());
        }
    }
    if do_apply_models_dev {
        app.commit_ai_settings_draft(false);
    }
}

fn show_proxy_settings_section(
    app: &mut FloatSuiteApp,
    meta: Option<&TomlMeta>,
    ui: &mut Ui<'_>,
) {
    let has_workspace = app.workspace.is_some();
    let mut config_changed = false;
    let mut export_ca = false;

    let page_title = meta
        .and_then(|m| m.title.as_deref())
        .unwrap_or("代理与 TLS");
    let page_desc = if has_workspace {
        meta.and_then(|m| m.description.as_deref())
            .unwrap_or("代理监听地址、启动拦截与上游证书校验（同步至 .floatsuite/config/proxy.toml）")
    } else {
        "当前未打开工作区，修改仅在本次运行生效；打开工作区后持久化至 proxy.toml"
    };
    ui.column().w_fill().gap(2).children(|ui| {
        ui.text(page_title).text_size(16.0);
        ui.text(page_desc).text_size(12.0).muted();
    });

    ui.separator();

    ui.column().w_fill().gap(14).children(|ui| {
        // Default listen address — keeps exact `默认监听地址` accessible field label and submit/blur semantics
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("默认监听地址").text_sm();
                    ui.text("代理服务器绑定的本地 IP 与端口，按回车或失焦后保存")
                        .text_size(11.5)
                        .muted();
                });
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
                        .w(210)
                        .response();
                    if (input.submitted() || input.lost_focus())
                        && saved_addr
                            .is_some_and(|saved| saved != app.proxy.listen_addr_input.trim())
                    {
                        config_changed = true;
                    }
                });
            });

        ui.separator();

        // Intercept on start (workspace config)
        if let Some(ws) = app.workspace.as_mut() {
            let mut intercept_on_start = ws.config.intercept_on_start;
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(2).children(|ui| {
                        ui.text("启动时自动开启拦截").text_sm();
                        ui.text("打开工作区并启动代理后，立即拦截流经的 HTTP/HTTPS 请求")
                            .text_size(11.5)
                            .muted();
                    });
                    if ui
                        .switch(&mut intercept_on_start, "")
                        .aria_label("启动时自动开启拦截")
                        .changed()
                    {
                        ws.config.intercept_on_start = intercept_on_start;
                        config_changed = true;
                    }
                });
            ui.separator();
        }

        // Strict upstream TLS
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("严格校验上游 TLS 证书").text_sm();
                    ui.text("开启后拒绝自签名或证书无效的上游 HTTPS 目标站点")
                        .text_size(11.5)
                        .muted();
                });
                if ui
                    .switch(&mut app.proxy.strict_upstream_tls, "")
                    .aria_label("严格校验上游 TLS 证书")
                    .changed()
                {
                    config_changed = true;
                }
            });

        ui.separator();

        // Root CA export shortcut
        let ca_path = app.backend.ca_cert_path().display().to_string();
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).w_fill().children(|ui| {
                    ui.text("Root CA 证书").text_sm();
                    ui.text(format_args!("{ca_path}"))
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
                    export_ca = true;
                }
            });
    });

    if config_changed {
        app.persist_workspace_config();
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.proxy_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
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
}

fn show_workbench_settings_section(
    app: &mut FloatSuiteApp,
    meta: Option<&TomlMeta>,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let mut new_theme: Option<ThemeMode> = None;
    let mut new_preset: Option<KeymapPreset> = None;

    let page_title = meta
        .and_then(|m| m.title.as_deref())
        .unwrap_or("工作台与快捷键");
    let page_desc = meta
        .and_then(|m| m.description.as_deref())
        .unwrap_or("外观主题为即时切换，键位方案同步至 .floatsuite/config/workbench.toml");
    ui.column().w_fill().gap(2).children(|ui| {
        ui.text(page_title).text_size(16.0);
        ui.text(page_desc).text_size(12.0).muted();
    });

    ui.separator();

    ui.column().w_fill().gap(14).children(|ui| {
        // Appearance theme segmented switch (runtime-only, synced with status bar)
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
                let mut theme_val = app.theme_mode;
                if ui
                    .segmented(&mut theme_val)
                    .small()
                    .aria_label("界面外观")
                    .children(|s| {
                        s.item(ThemeMode::Light, "浅色");
                        s.item(ThemeMode::Dark, "深色");
                    })
                {
                    new_theme = Some(theme_val);
                }
            });

        ui.separator();

        // Keymap preset selector
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.text("键位方案").text_sm();
                    ui.text("切换 VS Code 或 IntelliJ IDEA (Winc) 风格快捷键")
                        .text_size(11.5)
                        .muted();
                });
                ui.field("键位方案").children(|ui| {
                    let mut preset = app.keymap_preset;
                    if ui
                        .select(&mut preset, &KeymapPreset::OPTIONS)
                        .small()
                        .changed()
                    {
                        new_preset = Some(preset);
                    }
                });
            });

        ui.separator();

        // Dynamic read-only shortcut cheat sheet
        let sheet_bg = if is_dark {
            Color::hex(0x1e232d)
        } else {
            Color::hex(0xf5f6f9)
        };
        ui.column().w_fill().gap(8).children(|ui| {
            ui.text("核心快捷键速查").text_size(13.0);
            let bindings: [(&str, Cmd); 8] = [
                ("开关 AI 助手面板", Cmd::ToggleAiPanel),
                ("打开统一设置", Cmd::OpenSettings),
                ("切换左侧栏", Cmd::ToggleSidebar),
                ("切换底部终端", Cmd::ToggleBottomTerminal),
                ("切换代理拦截状态", Cmd::ToggleIntercept),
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
        });
    });

    if let Some(mode) = new_theme {
        apply_theme_mode(app, mode, ui);
    }
    if let Some(preset) = new_preset {
        app.set_keymap_preset(preset);
        ui.set_keymap(build_keymap_for(preset));
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.workbench_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
    }
}

fn show_plugins_settings_section(
    app: &mut FloatSuiteApp,
    meta: Option<&TomlMeta>,
    ui: &mut Ui<'_>,
) {
    if app.workspace.is_none() {
        show_no_workspace_placeholder(
            app,
            IconName::Plug,
            "打开一个工作区后即可管理 QuickJS 插件启用状态（保存至 plugins.toml）",
            ui,
        );
        return;
    }

    let plugins: Vec<(String, String, String, bool)> = app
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
        .collect();
    let disabled_ids = app
        .workspace
        .as_ref()
        .map(|ws| ws.config.disabled_plugins.clone())
        .unwrap_or_default();

    let mut toggle_plugin: Option<(String, bool)> = None;
    let mut reload_plugins = false;

    let page_title = meta.and_then(|m| m.title.as_deref()).unwrap_or("插件控制");
    let page_desc = meta
        .and_then(|m| m.description.as_deref())
        .unwrap_or("启用或禁用已加载的 QuickJS 插件，状态同步至 .floatsuite/config/plugins.toml");
    ui.row().w_fill().items_center().gap(10).children(|ui| {
        ui.column().gap(2).w_fill().children(|ui| {
            ui.text(page_title).text_size(16.0);
            ui.text(page_desc).text_size(12.0).muted();
        });
        if ui
            .button("重新加载")
            .icon(IconName::Refresh)
            .small()
            .outline()
            .aria_label("设置页重新加载插件")
            .clicked()
        {
            reload_plugins = true;
        }
    });

    ui.separator();

    if plugins.is_empty() {
        ui.column().w_fill().py(28).items_center().children(|ui| {
            show_quiet_empty(
                ui,
                IconName::Plug,
                "当前工作区未发现插件，可让 AI 助手一键生成到 .floatsuite/plugins/",
            );
        });
    } else {
        ui.column().w_fill().gap(10).children(|ui| {
            for (idx, (id, name, desc, enabled)) in plugins.iter().enumerate() {
                if idx > 0 {
                    ui.separator();
                }
                ui.key(("settings_plugin_row", id.as_str()), |ui| {
                    let mut is_on = *enabled && !disabled_ids.iter().any(|d| d == id);
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(12)
                        .children(|ui| {
                            ui.column().gap(2).w_fill().children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.text(format_args!("{name}")).text_sm();
                                    ui.text(format_args!("{id}"))
                                        .text_size(11.0)
                                        .mono()
                                        .muted();
                                });
                                if !desc.is_empty() {
                                    ui.text(format_args!("{desc}"))
                                        .text_size(11.5)
                                        .muted();
                                }
                            });
                            if ui
                                .switch(&mut is_on, "")
                                .aria_label(format_args!("启用插件 {id}"))
                                .changed()
                            {
                                toggle_plugin = Some((id.clone(), is_on));
                            }
                        });
                });
            }
        });
    }

    if let Some((plugin_id, _enabled)) = toggle_plugin {
        app.toggle_plugin_enabled(&plugin_id);
        if let Some(p) = app.workspace.as_ref().map(|ws| ws.plugins_config_path()) {
            app.sync_open_config_file_tab(&p);
        }
    }
    if reload_plugins {
        app.reload_plugins();
    }
}
