//! Visual TOML form editor with live `可视化 | 源码` dual-mode toggle.
//!
//! Renders specialized Winc-style forms for `.floatsuite/config/{proxy,plugins,workbench,ai}.toml`
//! and a clean recursive table/section editor for any `.toml` file in the workspace, keeping
//! `file.content` bidirectionally synchronized with the Winc syntax-highlighted source editor.

use cpui::{Color, IconName, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;
use toml::Value;

use crate::actions::KeymapPreset;
use crate::clipboard::Clipboard;
use crate::state::{FileTabState, TomlEditMode};

use super::file_editor::{EditorCanvasOutcome, show_code_canvas};
use super::settings::AiProviderPreset;
use super::toml_meta::{
    FieldMeta, FieldWidget, MetaTone, TOML_META_KEY, TomlMeta, sort_keys_by_order,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownConfigKind {
    Proxy,
    Plugins,
    Workbench,
    Ai,
    Generic,
}

fn detect_config_kind(file: &FileTabState) -> KnownConfigKind {
    let mut comps = file.path.components().rev();
    let name = comps
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    let parent = comps
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    let grandparent = comps
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    if grandparent == ".floatsuite" && parent == "config" {
        match name {
            "proxy.toml" => return KnownConfigKind::Proxy,
            "plugins.toml" => return KnownConfigKind::Plugins,
            "workbench.toml" => return KnownConfigKind::Workbench,
            "ai.toml" => return KnownConfigKind::Ai,
            _ => {}
        }
    }
    KnownConfigKind::Generic
}

/// Renders a `.toml` file with a slim `可视化 | 源码` header strip and the selected editor mode.
pub fn show_toml_editor(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let kind = detect_config_kind(file);
    let mut want_save = false;
    let mut dirty_update: Option<bool> = None;
    let mut plugin_action = None;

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

    let parsed_doc = toml::from_str::<toml::Table>(&file.content);
    let meta = parsed_doc
        .as_ref()
        .map(TomlMeta::from_table)
        .unwrap_or_default();
    let has_defaults = meta.has_any_defaults();
    let has_non_default = parsed_doc
        .as_ref()
        .is_ok_and(|tbl| meta.has_non_default_values(tbl));
    let mut want_reset_all = false;

    let default_subtitle = match kind {
        KnownConfigKind::Proxy => "代理配置 · 保存后自动热重载",
        KnownConfigKind::Plugins => "插件配置 · 保存后自动热重载",
        KnownConfigKind::Workbench => "工作台配置 · 保存后自动热重载",
        KnownConfigKind::Ai => "AI 助手配置 · OpenAI 兼容接口，保存后自动热重载",
        KnownConfigKind::Generic => "TOML 配置文档",
    };
    let header_icon = meta.icon.unwrap_or(IconName::FileConfig);
    let header_subtitle = meta.subtitle.as_deref().unwrap_or(default_subtitle);

    ui.column().fill().bg(t.background).children(|ui| {
        // Slim Winc dual-mode switcher bar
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
                if meta.title.is_none()
                    && let Some(badge) = meta.badge.as_deref()
                {
                    ui.badge(badge).tone(meta.badge_tone.to_cpui());
                }
                ui.text(header_subtitle).text_size(11.5).muted();
                if file.dirty {
                    ui.badge("未保存").warning();
                }

                ui.spacer();

                // Segmented pill: 可视化 | 源码
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(7)
                    .bg(seg_bg)
                    .items_center()
                    .children(|ui| {
                        let vis_active = file.toml_mode == TomlEditMode::Visual;
                        let src_active = file.toml_mode == TomlEditMode::Source;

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
                                    file.toml_mode = TomlEditMode::Visual;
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
                                    file.toml_mode = TomlEditMode::Source;
                                }
                            });
                    });

                if has_defaults {
                    let reset_btn = ui
                        .button("恢复默认")
                        .icon(IconName::Refresh)
                        .small()
                        .ghost()
                        .disabled(!has_non_default)
                        .aria_label(format_args!("恢复全部默认 {title}"))
                        .tooltip("将所有配置项恢复为声明的默认值");
                    if reset_btn.clicked() {
                        want_reset_all = true;
                    }
                }

                let save_btn = if file.dirty {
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
            });

        ui.separator();

        if want_reset_all
            && let Ok(mut tbl) = parsed_doc.clone()
            && meta.reset_table_to_defaults(&mut tbl)
            && let Ok(serialized) = toml::to_string_pretty(&tbl)
        {
            file.content = serialized;
            file.dirty = file.content != file.saved_content;
            file.clamp_offsets();
            dirty_update = Some(file.dirty);
        }

        let effective_parsed = if want_reset_all {
            toml::from_str::<toml::Table>(&file.content)
        } else {
            parsed_doc
        };

        match file.toml_mode {
            TomlEditMode::Source => {
                let out = show_code_canvas(file, title, clipboard, editor_plugin_actions, ui);
                if out.dirty_changed.is_some() {
                    dirty_update = out.dirty_changed;
                }
                if out.save_clicked {
                    want_save = true;
                }
                if out.plugin_action.is_some() {
                    plugin_action = out.plugin_action;
                }
            }
            TomlEditMode::Visual => {
                if show_toml_visual_form(file, kind, effective_parsed, &meta, ui) {
                    dirty_update = Some(file.content != file.saved_content);
                }
            }
        }
    });

    EditorCanvasOutcome {
        dirty_changed: dirty_update,
        save_clicked: want_save,
        plugin_action,
    }
}

fn show_toml_visual_form(
    file: &mut FileTabState,
    kind: KnownConfigKind,
    parsed: Result<toml::Table, toml::de::Error>,
    meta: &TomlMeta,
    ui: &mut Ui<'_>,
) -> bool {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let mut table = match parsed {
        Ok(tbl) => tbl,
        Err(err) => {
            ui.column().fill().center().p(24).gap(12).children(|ui| {
                ui.column().w_fill().max_w(480).gap(10).children(|ui| {
                    ui.alert(format_args!("{err}"))
                        .title("TOML 语法解析失败")
                        .danger();
                    ui.row().children(|ui| {
                        if ui
                            .button("切换到源码模式修复")
                            .icon(IconName::FileCode)
                            .primary()
                            .small()
                            .clicked()
                        {
                            file.toml_mode = TomlEditMode::Source;
                        }
                    });
                });
            });
            return false;
        }
    };

    let card_bg = if is_dark {
        Color::hex(0x1d222c)
    } else {
        Color::hex(0xffffff)
    };
    let card_border = if is_dark {
        Color::hex(0x2a303d)
    } else {
        Color::hex(0xe5e8ee)
    };

    let mut changed = false;
    let mut remove_keys: Vec<String> = Vec::new();

    ui.scroll().fill().p(20).children(|ui| {
        ui.column().w_fill().center().children(|ui| {
            ui.column().w_fill().max_w(720).gap(14).children(|ui| {
                // 0) Optional `[_meta]` page heading & notice banner
                if meta.present
                    && (meta.title.is_some()
                        || meta.description.is_some()
                        || meta.notice.is_some()
                        || meta.locked)
                {
                    if meta.title.is_some() || meta.description.is_some() || meta.locked {
                        ui.column().w_fill().gap(4).children(|ui| {
                            if meta.title.is_some() || meta.locked {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if let Some(page_title) = meta.title.as_deref() {
                                        ui.text(page_title).text_size(16.0);
                                    }
                                    if let Some(badge) = meta.badge.as_deref() {
                                        ui.badge(badge).tone(meta.badge_tone.to_cpui());
                                    }
                                    if meta.locked {
                                        ui.badge("已锁定").tone(cpui::Tone::Neutral);
                                    }
                                });
                            }
                            if let Some(desc) = meta.description.as_deref() {
                                ui.text(desc).text_sm().muted();
                            }
                        });
                    }
                    if let Some(notice) = meta.notice.as_ref() {
                        let mut alert = ui.alert(notice.text.as_str());
                        if let Some(nt) = notice.title.as_deref() {
                            alert = alert.title(nt);
                        }
                        match notice.tone {
                            MetaTone::Danger => {
                                alert.danger();
                            }
                            MetaTone::Warning => {
                                alert.warning();
                            }
                            MetaTone::Success => {
                                alert.success();
                            }
                            MetaTone::Neutral | MetaTone::Accent => {}
                        }
                    }
                }

                // 1) Specialized friendly controls for FloatSuite's built-in config files
                let mut handled_keys: Vec<&'static str> = Vec::new();
                match kind {
                    KnownConfigKind::Proxy => {
                        handled_keys.extend([
                            "listen_addr",
                            "intercept_on_start",
                            "strict_upstream_tls",
                        ]);
                        ui.column()
                            .w_fill()
                            .p(16)
                            .gap(14)
                            .rounded(10)
                            .bg(card_bg)
                            .border(1, card_border)
                            .children(|ui| {
                                ui.text("代理监听与拦截").text_size(13.5);

                                // listen_addr
                                let mut addr = table
                                    .get("listen_addr")
                                    .and_then(Value::as_str)
                                    .unwrap_or("127.0.0.1:8080")
                                    .to_owned();
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("监听地址 (listen_addr)").text_sm();
                                    ui.text("代理服务器绑定的本地 IP 与端口，例如 127.0.0.1:8080")
                                        .text_size(11.5)
                                        .muted();
                                    if ui
                                        .text_input(&mut addr)
                                        .mono()
                                        .small()
                                        .w(280)
                                        .aria_label("TOML listen_addr")
                                        .changed()
                                    {
                                        table.insert(
                                            "listen_addr".to_owned(),
                                            Value::String(addr),
                                        );
                                        changed = true;
                                    }
                                });

                                ui.separator();

                                // intercept_on_start
                                let mut intercept = table
                                    .get("intercept_on_start")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .gap(12)
                                    .children(|ui| {
                                        ui.column().gap(2).children(|ui| {
                                            ui.text("启动时自动开启拦截 (intercept_on_start)")
                                                .text_sm();
                                            ui.text("打开工作区并启动代理后，立即拦截流经的 HTTP/HTTPS 请求")
                                                .text_size(11.5)
                                                .muted();
                                        });
                                        if ui
                                            .switch(&mut intercept, "")
                                            .aria_label("TOML intercept_on_start")
                                            .changed()
                                        {
                                            table.insert(
                                                "intercept_on_start".to_owned(),
                                                Value::Boolean(intercept),
                                            );
                                            changed = true;
                                        }
                                    });

                                ui.separator();

                                // strict_upstream_tls
                                let mut strict_tls = table
                                    .get("strict_upstream_tls")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .gap(12)
                                    .children(|ui| {
                                        ui.column().gap(2).children(|ui| {
                                            ui.text("严格校验上游 TLS 证书 (strict_upstream_tls)")
                                                .text_sm();
                                            ui.text("开启后拒绝自签名或证书无效的上游 HTTPS 目标站点")
                                                .text_size(11.5)
                                                .muted();
                                        });
                                        if ui
                                            .switch(&mut strict_tls, "")
                                            .aria_label("TOML strict_upstream_tls")
                                            .changed()
                                        {
                                            table.insert(
                                                "strict_upstream_tls".to_owned(),
                                                Value::Boolean(strict_tls),
                                            );
                                            changed = true;
                                        }
                                    });
                            });
                    }
                    KnownConfigKind::Workbench => {
                        handled_keys.extend(["keymap_preset", "open_tabs"]);
                        ui.column()
                            .w_fill()
                            .p(16)
                            .gap(14)
                            .rounded(10)
                            .bg(card_bg)
                            .border(1, card_border)
                            .children(|ui| {
                                ui.text("工作台与快捷键").text_size(13.5);

                                let mut preset = KeymapPreset::from_key(
                                    table
                                        .get("keymap_preset")
                                        .and_then(Value::as_str)
                                        .unwrap_or("vscode"),
                                );
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("键位方案 (keymap_preset)").text_sm();
                                    ui.text("切换 VS Code 或 IntelliJ IDEA (Winc) 风格快捷键")
                                        .text_size(11.5)
                                        .muted();
                                    if ui
                                        .select(&mut preset, &KeymapPreset::OPTIONS)
                                        .small()
                                        .aria_label("TOML keymap_preset")
                                        .changed()
                                    {
                                        table.insert(
                                            "keymap_preset".to_owned(),
                                            Value::String(preset.as_key().to_owned()),
                                        );
                                        changed = true;
                                    }
                                });

                                ui.separator();

                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text("恢复标签页列表 (open_tabs)").text_sm();
                                    let entry = table
                                        .entry("open_tabs".to_owned())
                                        .or_insert_with(|| Value::Array(Vec::new()));
                                    if let Value::Array(arr) = entry
                                        && show_string_array_editor(
                                            "open_tabs",
                                            arr,
                                            &mut file.toml_array_drafts,
                                            "输入标签路径或名称...",
                                            ui,
                                        )
                                    {
                                        changed = true;
                                    }
                                });
                            });
                    }
                    KnownConfigKind::Plugins => {
                        handled_keys.push("disabled");
                        ui.column()
                            .w_fill()
                            .p(16)
                            .gap(12)
                            .rounded(10)
                            .bg(card_bg)
                            .border(1, card_border)
                            .children(|ui| {
                                ui.text("插件启用控制").text_size(13.5);
                                ui.text("下方列出的插件 ID 将被禁用，不会在 Proxy 或右键菜单中执行")
                                    .text_size(11.5)
                                    .muted();
                                let entry = table
                                    .entry("disabled".to_owned())
                                    .or_insert_with(|| Value::Array(Vec::new()));
                                if let Value::Array(arr) = entry
                                    && show_string_array_editor(
                                        "disabled",
                                        arr,
                                        &mut file.toml_array_drafts,
                                        "输入要禁用的插件 ID...",
                                        ui,
                                    )
                                {
                                    changed = true;
                                }
                            });
                    }
                    KnownConfigKind::Ai => {
                        handled_keys.extend([
                            "base_url",
                            "api_key",
                            "model",
                            "max_tokens",
                            "reasoning_effort",
                            "models_dev_url",
                        ]);
                        ui.column()
                            .w_fill()
                            .p(18)
                            .gap(14)
                            .rounded(10)
                            .bg(card_bg)
                            .border(1, card_border)
                            .children(|ui| {
                                ui.text("AI 对话接口（OpenAI 兼容 Chat Completions）")
                                    .text_size(13.5);

                                let mut base_url = table
                                    .get("base_url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("https://api.openai.com/v1")
                                    .to_owned();

                                // Quick provider preset segmented selector
                                ui.column().w_fill().gap(5).children(|ui| {
                                    ui.text("服务商预设").text_size(11.5).muted();
                                    let mut preset = AiProviderPreset::from_base_url(&base_url);
                                    let picked = ui
                                        .segmented(&mut preset)
                                        .small()
                                        .aria_label("TOML AI 服务商预设")
                                        .children(|s| {
                                            for (val, label) in AiProviderPreset::ALL {
                                                s.item(val, label);
                                            }
                                        });
                                    if picked && let Some(url) = preset.default_base_url() {
                                        base_url = url.to_owned();
                                        table.insert(
                                            "base_url".to_owned(),
                                            Value::String(base_url.clone()),
                                        );
                                        changed = true;
                                    }
                                });

                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("接口地址 (base_url)").text_sm();
                                    ui.text("请求会发往 {base_url}/chat/completions，可指向任意 OpenAI 兼容服务或本地网关")
                                        .text_size(11.5)
                                        .muted();
                                    if ui
                                        .text_input(&mut base_url)
                                        .mono()
                                        .small()
                                        .w_fill()
                                        .placeholder("https://api.openai.com/v1")
                                        .aria_label("TOML base_url")
                                        .changed()
                                    {
                                        table.insert(
                                            "base_url".to_owned(),
                                            Value::String(base_url),
                                        );
                                        changed = true;
                                    }
                                });

                                ui.separator();

                                let mut api_key = table
                                    .get("api_key")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let show_key = ui.local("toml_ai_show_api_key", || false);
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("API Key (api_key)").text_sm();
                                    ui.text("仅保存在当前工作区的 ai.toml；本地无鉴权网关可留空")
                                        .text_size(11.5)
                                        .muted();
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        let mut inp = ui
                                            .text_input(&mut api_key)
                                            .mono()
                                            .small()
                                            .w_fill()
                                            .placeholder("sk-...")
                                            .aria_label("TOML api_key");
                                        if !show_key {
                                            inp = inp.password();
                                        }
                                        if inp.changed() {
                                            table.insert(
                                                "api_key".to_owned(),
                                                Value::String(api_key),
                                            );
                                            changed = true;
                                        }
                                        if ui
                                            .button(if show_key { "隐藏" } else { "显示" })
                                            .small()
                                            .outline()
                                            .aria_label("TOML 切换 API Key 显隐")
                                            .clicked()
                                        {
                                            ui.local_mut(
                                                "toml_ai_show_api_key",
                                                || false,
                                                |v| *v = !*v,
                                            );
                                        }
                                    });
                                });

                                ui.separator();

                                let mut model = table
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .unwrap_or("gpt-4.1-mini")
                                    .to_owned();
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("模型名称 (model)").text_sm();
                                    ui.text("例如 gpt-4.1-mini、deepseek-chat 或本地模型 ID")
                                        .text_size(11.5)
                                        .muted();
                                    if ui
                                        .text_input(&mut model)
                                        .mono()
                                        .small()
                                        .w_fill()
                                        .placeholder("gpt-4.1-mini")
                                        .aria_label("TOML model")
                                        .changed()
                                    {
                                        table.insert("model".to_owned(), Value::String(model));
                                        changed = true;
                                    }
                                });

                                ui.separator();

                                let mut reasoning_effort = table
                                    .get("reasoning_effort")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text("推理档位 (reasoning_effort)").text_sm();
                                    ui.text("留空不传；可点选常用档位或手动输入自定义档位名")
                                        .text_size(11.5)
                                        .muted();
                                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                                        let mut seg_val = reasoning_effort.clone();
                                        if ui
                                            .segmented(&mut seg_val)
                                            .small()
                                            .aria_label("TOML 推理档位快捷选择")
                                            .children(|s| {
                                                s.item(String::new(), "不传");
                                                s.item("low".to_owned(), "低");
                                                s.item("medium".to_owned(), "中");
                                                s.item("high".to_owned(), "高");
                                            })
                                        {
                                            reasoning_effort = seg_val;
                                            table.insert(
                                                "reasoning_effort".to_owned(),
                                                Value::String(reasoning_effort.clone()),
                                            );
                                            changed = true;
                                        }
                                        if ui
                                            .text_input(&mut reasoning_effort)
                                            .mono()
                                            .small()
                                            .w(140)
                                            .placeholder("自定义 / 留空")
                                            .aria_label("TOML reasoning_effort")
                                            .changed()
                                        {
                                            table.insert(
                                                "reasoning_effort".to_owned(),
                                                Value::String(reasoning_effort),
                                            );
                                            changed = true;
                                        }
                                    });
                                });

                                ui.separator();

                                let mut max_tokens_text = table
                                    .get("max_tokens")
                                    .and_then(Value::as_integer)
                                    .map(|v| v.max(0).to_string())
                                    .unwrap_or_else(|| "0".to_owned());
                                ui.row()
                                    .w_fill()
                                    .items_center()
                                    .justify_between()
                                    .gap(12)
                                    .children(|ui| {
                                        ui.column().gap(2).children(|ui| {
                                            ui.text("最大输出 Tokens (max_tokens)").text_sm();
                                            ui.text("0 表示不传；选择模型后会按 models.dev 输出上限自动填写")
                                                .text_size(11.5)
                                                .muted();
                                        });
                                        if ui
                                            .text_input(&mut max_tokens_text)
                                            .mono()
                                            .small()
                                            .w(140)
                                            .placeholder("0")
                                            .aria_label("TOML max_tokens")
                                            .changed()
                                        {
                                            let parsed = max_tokens_text
                                                .trim()
                                                .parse::<i64>()
                                                .ok()
                                                .filter(|v| *v >= 0)
                                                .unwrap_or(0);
                                            table.insert(
                                                "max_tokens".to_owned(),
                                                Value::Integer(parsed),
                                            );
                                            changed = true;
                                        }
                                    });

                                ui.separator();

                                let mut models_dev_url = table
                                    .get("models_dev_url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("https://models.dev/api.json")
                                    .to_owned();
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text("模型元数据目录 (models_dev_url)").text_sm();
                                    ui.text("用于自动匹配上下文/输出上限与推理档位；留空可关闭 models.dev 查询")
                                        .text_size(11.5)
                                        .muted();
                                    if ui
                                        .text_input(&mut models_dev_url)
                                        .mono()
                                        .small()
                                        .w_fill()
                                        .placeholder("https://models.dev/api.json")
                                        .aria_label("TOML models_dev_url")
                                        .changed()
                                    {
                                        table.insert(
                                            "models_dev_url".to_owned(),
                                            Value::String(models_dev_url),
                                        );
                                        changed = true;
                                    }
                                });
                            });
                    }
                    KnownConfigKind::Generic => {}
                }

                // 2) Generic visual editor for top-level scalar/array keys (respecting `[_meta]`
                //    ordering, labels, descriptions, widgets, and hidden flags)
                let scalar_keys: Vec<String> = sort_keys_by_order(
                    table
                        .iter()
                        .filter(|(k, v)| {
                            k.as_str() != TOML_META_KEY
                                && !handled_keys.contains(&k.as_str())
                                && !matches!(v, Value::Table(_))
                                && !meta.field(k).is_some_and(|f| f.hidden)
                        })
                        .map(|(k, _)| k.clone())
                        .collect(),
                    &meta.order,
                );

                if !scalar_keys.is_empty() {
                    ui.column()
                        .w_fill()
                        .p(16)
                        .gap(12)
                        .rounded(10)
                        .bg(card_bg)
                        .border(1, card_border)
                        .children(|ui| {
                            if let Some(gt) = meta.general_title.as_deref() {
                                ui.column().w_fill().gap(2).children(|ui| {
                                    ui.text(gt).text_size(13.5);
                                    if let Some(gd) = meta.general_description.as_deref() {
                                        ui.text(gd).text_size(11.5).muted();
                                    }
                                });
                            } else if let Some(gd) = meta.general_description.as_deref() {
                                ui.text(gd).text_size(11.5).muted();
                            } else if kind != KnownConfigKind::Generic {
                                ui.text("其他配置项").text_size(13.0);
                            }
                            for (idx, key) in scalar_keys.iter().enumerate() {
                                if idx > 0 && meta.present {
                                    ui.separator();
                                }
                                if let Some(val) = table.get_mut(key) {
                                    let (field_changed, field_delete) = show_generic_field(
                                        key,
                                        key,
                                        val,
                                        meta,
                                        meta.field(key),
                                        &mut file.toml_array_drafts,
                                        ui,
                                    );
                                    if field_changed {
                                        changed = true;
                                    }
                                    if field_delete {
                                        remove_keys.push(key.clone());
                                    }
                                }
                            }
                        });
                }

                // 3) Nested `[section]` tables rendered as clean Winc section cards (skip `[_meta]`)
                let table_keys: Vec<String> = sort_keys_by_order(
                    table
                        .iter()
                        .filter(|(k, v)| {
                            k.as_str() != TOML_META_KEY
                                && matches!(v, Value::Table(_))
                                && !meta.section(k).is_some_and(|s| s.hidden)
                        })
                        .map(|(k, _)| k.clone())
                        .collect(),
                    &meta.order,
                );

                for sec_key in &table_keys {
                    if let Some(Value::Table(sub)) = table.get_mut(sec_key)
                        && show_toml_section_card(
                            sec_key,
                            sub,
                            meta,
                            &mut file.toml_array_drafts,
                            card_bg,
                            card_border,
                            ui,
                        )
                    {
                        changed = true;
                    }
                }

                // 4) Inline "Add Key" bar for generic TOML files when `meta.allow_add` is enabled
                //    (defaults to `true` without `[_meta]`, `false` when `[_meta]` authors a fixed form).
                if kind == KnownConfigKind::Generic && meta.allow_add {
                    ui.column()
                        .w_fill()
                        .p(14)
                        .gap(8)
                        .rounded(10)
                        .bg(card_bg)
                        .border(1, card_border)
                        .children(|ui| {
                            ui.text("添加配置项").text_size(12.0).muted();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text_input(&mut file.toml_add_key)
                                    .placeholder("键名 (例如 timeout)")
                                    .mono()
                                    .small()
                                    .w(180)
                                    .aria_label("新增 TOML 键名");
                                ui.text_input(&mut file.toml_add_val)
                                    .placeholder("值 (自动识别 true/false/数字/字符串)")
                                    .mono()
                                    .small()
                                    .w_fill()
                                    .aria_label("新增 TOML 值");
                                let can_add = !file.toml_add_key.trim().is_empty();
                                if ui
                                    .button("添加")
                                    .icon(IconName::Plus)
                                    .small()
                                    .outline()
                                    .disabled(!can_add)
                                    .aria_label("添加 TOML 配置项")
                                    .clicked()
                                {
                                    let k = file.toml_add_key.trim().to_owned();
                                    let v = parse_scalar_guess(file.toml_add_val.trim());
                                    table.insert(k, v);
                                    file.toml_add_key.clear();
                                    file.toml_add_val.clear();
                                    changed = true;
                                }
                            });
                        });
                }
            });
        });
    });

    for k in remove_keys {
        table.remove(&k);
        changed = true;
    }

    if changed && let Ok(serialized) = toml::to_string_pretty(&table) {
        file.content = serialized;
        file.dirty = true;
        file.clamp_offsets();
        return true;
    }

    false
}

fn show_toml_section_card(
    prefix: &str,
    sub: &mut toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut std::collections::HashMap<String, String>,
    card_bg: Color,
    card_border: Color,
    ui: &mut Ui<'_>,
) -> bool {
    let sec_meta = meta.section(prefix);
    if sec_meta.is_some_and(|s| s.hidden) {
        return false;
    }

    let sec_order = sec_meta.map(|s| s.order.as_slice()).unwrap_or(&[]);
    let mut changed = false;
    let mut remove_keys: Vec<String> = Vec::new();
    let scalar_keys: Vec<String> = sort_keys_by_order(
        sub.iter()
            .filter(|(k, v)| {
                let full_id = format!("{prefix}.{k}");
                !matches!(v, Value::Table(_)) && !meta.field(&full_id).is_some_and(|f| f.hidden)
            })
            .map(|(k, _)| k.clone())
            .collect(),
        sec_order,
    );
    let nested_keys: Vec<String> = sort_keys_by_order(
        sub.iter()
            .filter(|(k, v)| {
                let child_prefix = format!("{prefix}.{k}");
                matches!(v, Value::Table(_))
                    && !meta.section(&child_prefix).is_some_and(|s| s.hidden)
            })
            .map(|(k, _)| k.clone())
            .collect(),
        sec_order,
    );

    let collapsible = sec_meta.is_some_and(|s| s.collapsible);
    let default_open = sec_meta.map(|s| !s.collapsed).unwrap_or(true);
    let sec_open_key = ("toml_sec_open", prefix.to_owned());
    let is_open = if collapsible {
        ui.local(sec_open_key.clone(), || default_open)
    } else {
        true
    };
    let mut toggle_sec_open = false;

    ui.key(("toml_section", prefix), |ui| {
        if !scalar_keys.is_empty() || nested_keys.is_empty() {
            ui.column()
                .w_fill()
                .p(16)
                .gap(12)
                .rounded(10)
                .bg(card_bg)
                .border(1, card_border)
                .children(|ui| {
                    // Section header (supports custom `[_meta.sections.<path>]` title/description/collapsible)
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    if let Some(custom_title) =
                                        sec_meta.and_then(|s| s.title.as_deref())
                                    {
                                        ui.text(custom_title).text_size(13.5);
                                        if meta.show_keys {
                                            ui.text(format_args!("[{prefix}]"))
                                                .mono()
                                                .text_size(11.5)
                                                .muted();
                                        }
                                    } else {
                                        ui.text(format_args!("[{prefix}]")).mono().text_size(12.5);
                                    }
                                    if sec_meta.is_some_and(|s| s.locked) && !meta.locked {
                                        ui.badge("锁定").tone(cpui::Tone::Neutral);
                                    }
                                });
                                if let Some(desc) = sec_meta.and_then(|s| s.description.as_deref())
                                {
                                    ui.text(desc).text_size(11.5).muted();
                                }
                            });
                            if collapsible {
                                let toggle_label = if is_open { "收起" } else { "展开" };
                                if ui
                                    .button(toggle_label)
                                    .icon(if is_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("折叠分组 {prefix}"))
                                    .clicked()
                                {
                                    toggle_sec_open = true;
                                }
                            }
                        });

                    if is_open {
                        if scalar_keys.is_empty() {
                            ui.text("（空表）").text_size(11.5).muted();
                        }
                        for (idx, key) in scalar_keys.iter().enumerate() {
                            if idx > 0 && meta.present {
                                ui.separator();
                            }
                            if let Some(val) = sub.get_mut(key) {
                                let full_id = format!("{prefix}.{key}");
                                let (field_changed, field_delete) = show_generic_field(
                                    &full_id,
                                    key,
                                    val,
                                    meta,
                                    meta.field(&full_id),
                                    array_drafts,
                                    ui,
                                );
                                if field_changed {
                                    changed = true;
                                }
                                if field_delete {
                                    remove_keys.push(key.clone());
                                }
                            }
                        }
                    }
                });
        }

        if is_open {
            for nested in &nested_keys {
                if let Some(Value::Table(child)) = sub.get_mut(nested) {
                    let child_prefix = format!("{prefix}.{nested}");
                    if show_toml_section_card(
                        &child_prefix,
                        child,
                        meta,
                        array_drafts,
                        card_bg,
                        card_border,
                        ui,
                    ) {
                        changed = true;
                    }
                }
            }
        }
    });

    if toggle_sec_open {
        ui.local_mut(sec_open_key, || default_open, |v| *v = !*v);
    }

    for k in remove_keys {
        sub.remove(&k);
        changed = true;
    }
    changed
}

fn show_field_label_block(
    full_id: &str,
    key: &str,
    meta: &TomlMeta,
    field_meta: Option<&FieldMeta>,
    ui: &mut Ui<'_>,
) {
    let custom_label = field_meta.and_then(|f| f.label.as_deref());
    let description = field_meta.and_then(|f| f.description.as_deref());
    let show_lock_badge =
        !meta.locked && field_meta.is_some_and(|f| f.locked) && meta.is_field_locked(full_id);
    ui.column().gap(2).children(|ui| {
        ui.row().gap(6).items_center().children(|ui| {
            if let Some(lbl) = custom_label {
                ui.text(lbl).text_sm();
                if meta.show_keys {
                    ui.text(format_args!("({key})"))
                        .mono()
                        .text_size(11.0)
                        .muted();
                }
            } else {
                ui.text(key).mono().text_sm();
            }
            if show_lock_badge {
                ui.badge("锁定").tone(cpui::Tone::Neutral);
            }
            if field_meta.is_some_and(|f| f.readonly) {
                ui.badge("只读").tone(cpui::Tone::Neutral);
            }
        });
        if let Some(desc) = description {
            ui.text(desc).text_size(11.5).muted();
        }
    });
}

fn show_field_delete_button(full_id: &str, allow_delete: bool, ui: &mut Ui<'_>) -> bool {
    if !allow_delete {
        return false;
    }
    ui.button("删除")
        .icon(IconName::Close)
        .icon_only()
        .small()
        .ghost()
        .aria_label(format_args!("删除字段 {full_id}"))
        .tooltip("删除此字段")
        .clicked()
}

fn show_generic_field(
    full_id: &str,
    key: &str,
    val: &mut Value,
    meta: &TomlMeta,
    field_meta: Option<&FieldMeta>,
    array_drafts: &mut std::collections::HashMap<String, String>,
    ui: &mut Ui<'_>,
) -> (bool, bool) {
    let mut changed = false;
    let mut delete = false;
    let readonly = field_meta.is_some_and(|f| f.readonly);
    let allow_delete = !readonly && meta.can_delete_field(full_id);
    let placeholder = field_meta.and_then(|f| f.placeholder.as_deref());
    let widget = field_meta.and_then(|f| f.widget);
    let unit = field_meta.and_then(|f| f.unit.as_deref());
    let min_bound = field_meta.and_then(|f| f.min);
    let max_bound = field_meta.and_then(|f| f.max);
    let stacked = meta.present
        || field_meta.is_some_and(|f| {
            f.label.is_some()
                || f.description.is_some()
                || f.widget.is_some()
                || f.readonly
                || f.locked
                || f.default.is_some()
        });
    let use_mono = field_meta.and_then(|f| f.mono).unwrap_or(!meta.present);
    let can_reset = !readonly
        && field_meta
            .and_then(|f| f.default.as_ref())
            .is_some_and(|def| val != def);
    let mut want_reset_field = false;

    ui.key(("toml_field", full_id), |ui| {
        match val {
            Value::Boolean(b) => {
                let mut cur = *b;
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        show_field_label_block(full_id, key, meta, field_meta, ui);
                        ui.row().gap(6).items_center().children(|ui| {
                            if can_reset
                                && ui
                                    .button("恢复默认")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("恢复默认 {full_id}"))
                                    .tooltip("恢复为默认值")
                                    .clicked()
                            {
                                want_reset_field = true;
                            }
                            if readonly {
                                ui.badge(if cur { "开启" } else { "关闭" })
                                    .tone(cpui::Tone::Neutral);
                            } else if ui
                                .switch(&mut cur, "")
                                .aria_label(format_args!("TOML {full_id}"))
                                .changed()
                            {
                                *b = cur;
                                changed = true;
                            }
                            if show_field_delete_button(full_id, allow_delete, ui) {
                                delete = true;
                            }
                        });
                    });
            }
            Value::String(s) => {
                let options = field_meta
                    .map(|f| f.options.as_slice())
                    .unwrap_or(&[]);
                let effective_widget = match widget {
                    Some(w) => w,
                    None if !options.is_empty() => FieldWidget::Select,
                    None => FieldWidget::Text,
                };

                if stacked {
                    ui.column().w_fill().gap(5).children(|ui| {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(8)
                            .children(|ui| {
                                show_field_label_block(full_id, key, meta, field_meta, ui);
                                ui.row().gap(4).items_center().children(|ui| {
                                    if can_reset
                                        && ui
                                            .button("恢复默认")
                                            .icon(IconName::Refresh)
                                            .small()
                                            .ghost()
                                            .aria_label(format_args!("恢复默认 {full_id}"))
                                            .tooltip("恢复为默认值")
                                            .clicked()
                                    {
                                        want_reset_field = true;
                                    }
                                    if show_field_delete_button(full_id, allow_delete, ui) {
                                        delete = true;
                                    }
                                });
                            });

                        match effective_widget {
                            FieldWidget::Password => {
                                let reveal_key = ("toml_secret_vis", full_id.to_owned());
                                let revealed = ui.local(reveal_key.clone(), || false);
                                let mut toggle_reveal = false;
                                let mut cur = s.clone();
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    let mut inp = ui
                                        .text_input(&mut cur)
                                        .mono()
                                        .small()
                                        .w_fill()
                                        .aria_label(format_args!("TOML {full_id}"));
                                    if let Some(ph) = placeholder {
                                        inp = inp.placeholder(ph);
                                    }
                                    if !revealed {
                                        inp = inp.password();
                                    }
                                    if readonly {
                                        inp = inp.read_only();
                                    }
                                    if inp.changed() && !readonly {
                                        *s = cur;
                                        changed = true;
                                    }
                                    if ui
                                        .button(if revealed { "隐藏" } else { "显示" })
                                        .small()
                                        .outline()
                                        .aria_label(format_args!("切换 {full_id} 显隐"))
                                        .clicked()
                                    {
                                        toggle_reveal = true;
                                    }
                                });
                                if toggle_reveal {
                                    ui.local_mut(reveal_key, || false, |v| *v = !*v);
                                }
                            }
                            FieldWidget::Textarea => {
                                let mut cur = s.clone();
                                let rows = field_meta.and_then(|f| f.rows).unwrap_or(4);
                                let height = (rows as f32 * 20.0 + 12.0).clamp(64.0, 260.0);
                                let mut area = ui
                                    .textarea(&mut cur)
                                    .w_fill()
                                    .h(height)
                                    .aria_label(format_args!("TOML {full_id}"));
                                if use_mono {
                                    area = area.mono();
                                }
                                if let Some(ph) = placeholder {
                                    area = area.placeholder(ph);
                                }
                                if readonly {
                                    area = area.read_only();
                                }
                                if area.changed() && !readonly {
                                    *s = cur;
                                    changed = true;
                                }
                            }
                            FieldWidget::Segmented if !options.is_empty() => {
                                if readonly {
                                    let label = options
                                        .iter()
                                        .find(|o| o.value == *s)
                                        .map(|o| o.label.as_str())
                                        .unwrap_or(s.as_str());
                                    ui.row().children(|ui| {
                                        ui.badge(label).tone(cpui::Tone::Neutral);
                                    });
                                } else {
                                    let mut cur = s.clone();
                                    if ui
                                        .segmented(&mut cur)
                                        .small()
                                        .aria_label(format_args!("TOML {full_id}"))
                                        .children(|seg| {
                                            for opt in options {
                                                seg.item(opt.value.clone(), opt.label.as_str());
                                            }
                                        })
                                    {
                                        *s = cur;
                                        changed = true;
                                    }
                                }
                            }
                            FieldWidget::Select if !options.is_empty() => {
                                if readonly {
                                    let label = options
                                        .iter()
                                        .find(|o| o.value == *s)
                                        .map(|o| o.label.as_str())
                                        .unwrap_or(s.as_str());
                                    ui.row().children(|ui| {
                                        ui.badge(label).tone(cpui::Tone::Neutral);
                                    });
                                } else {
                                    let mut cur = s.clone();
                                    let pairs: Vec<(String, String)> = options
                                        .iter()
                                        .map(|o| (o.value.clone(), o.label.clone()))
                                        .collect();
                                    if ui
                                        .select(&mut cur, &pairs)
                                        .small()
                                        .aria_label(format_args!("TOML {full_id}"))
                                        .changed()
                                    {
                                        *s = cur;
                                        changed = true;
                                    }
                                }
                            }
                            _ => {
                                let mut cur = s.clone();
                                let mut inp = ui
                                    .text_input(&mut cur)
                                    .small()
                                    .w_fill()
                                    .aria_label(format_args!("TOML {full_id}"));
                                if use_mono {
                                    inp = inp.mono();
                                }
                                if let Some(ph) = placeholder {
                                    inp = inp.placeholder(ph);
                                }
                                if readonly {
                                    inp = inp.read_only();
                                }
                                if inp.changed() && !readonly {
                                    *s = cur;
                                    changed = true;
                                }
                            }
                        }
                    });
                } else {
                    let mut cur = s.clone();
                    ui.row().w_fill().items_center().gap(10).children(|ui| {
                        ui.row().w(180).overflow_hidden().children(|ui| {
                            ui.text(key).mono().text_sm().truncate();
                        });
                        if ui
                            .text_input(&mut cur)
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label(format_args!("TOML {full_id}"))
                            .changed()
                        {
                            *s = cur;
                            changed = true;
                        }
                        if show_field_delete_button(full_id, allow_delete, ui) {
                            delete = true;
                        }
                    });
                }
            }
            Value::Integer(n) => {
                let mut cur = n.to_string();
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        if stacked {
                            show_field_label_block(full_id, key, meta, field_meta, ui);
                        } else {
                            ui.row().w(180).overflow_hidden().children(|ui| {
                                ui.text(key).mono().text_sm().truncate();
                            });
                        }
                        ui.row().gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .w(160)
                                .aria_label(format_args!("TOML {full_id}"));
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            if inp.changed()
                                && !readonly
                                && let Ok(mut parsed) = cur.trim().parse::<i64>()
                            {
                                if let Some(min_v) = min_bound {
                                    parsed = parsed.max(min_v.ceil() as i64);
                                }
                                if let Some(max_v) = max_bound {
                                    parsed = parsed.min(max_v.floor() as i64);
                                }
                                *n = parsed;
                                changed = true;
                            }
                            if let Some(u) = unit {
                                ui.text(u).text_size(11.5).muted();
                            }
                            if can_reset
                                && ui
                                    .button("恢复默认")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("恢复默认 {full_id}"))
                                    .tooltip("恢复为默认值")
                                    .clicked()
                            {
                                want_reset_field = true;
                            }
                            if show_field_delete_button(full_id, allow_delete, ui) {
                                delete = true;
                            }
                        });
                    });
            }
            Value::Float(f) => {
                let mut cur = f.to_string();
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        if stacked {
                            show_field_label_block(full_id, key, meta, field_meta, ui);
                        } else {
                            ui.row().w(180).overflow_hidden().children(|ui| {
                                ui.text(key).mono().text_sm().truncate();
                            });
                        }
                        ui.row().gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .w(160)
                                .aria_label(format_args!("TOML {full_id}"));
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            if inp.changed()
                                && !readonly
                                && let Ok(mut parsed) = cur.trim().parse::<f64>()
                                && parsed.is_finite()
                            {
                                if let Some(min_v) = min_bound {
                                    parsed = parsed.max(min_v);
                                }
                                if let Some(max_v) = max_bound {
                                    parsed = parsed.min(max_v);
                                }
                                *f = parsed;
                                changed = true;
                            }
                            if let Some(u) = unit {
                                ui.text(u).text_size(11.5).muted();
                            }
                            if can_reset
                                && ui
                                    .button("恢复默认")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("恢复默认 {full_id}"))
                                    .tooltip("恢复为默认值")
                                    .clicked()
                            {
                                want_reset_field = true;
                            }
                            if show_field_delete_button(full_id, allow_delete, ui) {
                                delete = true;
                            }
                        });
                    });
            }
            Value::Array(arr) => {
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            show_field_label_block(full_id, key, meta, field_meta, ui);
                            ui.row().gap(4).items_center().children(|ui| {
                                if can_reset
                                    && ui
                                        .button("恢复默认")
                                        .icon(IconName::Refresh)
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("恢复默认 {full_id}"))
                                        .tooltip("恢复为默认值")
                                        .clicked()
                                {
                                    want_reset_field = true;
                                }
                                if show_field_delete_button(full_id, allow_delete, ui) {
                                    delete = true;
                                }
                            });
                        });
                    if show_string_array_editor_with_readonly(
                        full_id,
                        arr,
                        array_drafts,
                        placeholder.unwrap_or("输入新元素..."),
                        readonly,
                        ui,
                    ) {
                        changed = true;
                    }
                });
            }
            Value::Datetime(dt) => {
                let mut cur = dt.to_string();
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(12)
                    .children(|ui| {
                        if stacked {
                            show_field_label_block(full_id, key, meta, field_meta, ui);
                        } else {
                            ui.row().w(180).overflow_hidden().children(|ui| {
                                ui.text(key).mono().text_sm().truncate();
                            });
                        }
                        ui.row().gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .w(220)
                                .aria_label(format_args!("TOML {full_id}"));
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            if inp.changed()
                                && !readonly
                                && let Ok(parsed) = cur.trim().parse::<toml::value::Datetime>()
                            {
                                *dt = parsed;
                                changed = true;
                            }
                            if can_reset
                                && ui
                                    .button("恢复默认")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("恢复默认 {full_id}"))
                                    .tooltip("恢复为默认值")
                                    .clicked()
                            {
                                want_reset_field = true;
                            }
                            if show_field_delete_button(full_id, allow_delete, ui) {
                                delete = true;
                            }
                        });
                    });
            }
            Value::Table(_) => {}
        }
    });

    if want_reset_field
        && let Some(def) = field_meta.and_then(|f| f.default.as_ref())
    {
        *val = def.clone();
        changed = true;
    }

    (changed, delete)
}

fn show_string_array_editor(
    field_id: &str,
    arr: &mut Vec<Value>,
    drafts: &mut std::collections::HashMap<String, String>,
    placeholder: &str,
    ui: &mut Ui<'_>,
) -> bool {
    show_string_array_editor_with_readonly(field_id, arr, drafts, placeholder, false, ui)
}

fn show_string_array_editor_with_readonly(
    field_id: &str,
    arr: &mut Vec<Value>,
    drafts: &mut std::collections::HashMap<String, String>,
    placeholder: &str,
    readonly: bool,
    ui: &mut Ui<'_>,
) -> bool {
    let t = ui.theme();
    let mut changed = false;
    let mut remove_idx: Option<usize> = None;

    ui.column().w_fill().gap(6).children(|ui| {
        if arr.is_empty() {
            ui.text("暂无条目").text_size(11.5).muted();
        } else {
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                for (idx, item) in arr.iter().enumerate() {
                    let label = match item {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    ui.key((field_id, idx), |ui| {
                        ui.row()
                            .pl(8)
                            .pr(if readonly { 8 } else { 4 })
                            .py(2)
                            .gap(4)
                            .items_center()
                            .rounded(6)
                            .bg(t.muted)
                            .children(|ui| {
                                ui.text(label.clone()).mono().text_size(11.5);
                                if !readonly
                                    && ui
                                        .button("移除")
                                        .icon(IconName::Close)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("移除 {field_id} {label}"))
                                        .tooltip("移除此项")
                                        .clicked()
                                {
                                    remove_idx = Some(idx);
                                }
                            });
                    });
                }
            });
        }

        if !readonly {
            let draft = drafts.entry(field_id.to_owned()).or_default();
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                let input = ui
                    .text_input(draft)
                    .placeholder(placeholder)
                    .mono()
                    .small()
                    .w(240)
                    .aria_label(format_args!("新增 {field_id} 项"))
                    .response();
                let clicked = ui
                    .button("添加")
                    .icon(IconName::Plus)
                    .small()
                    .outline()
                    .disabled(draft.trim().is_empty())
                    .aria_label(format_args!("添加 {field_id} 项"))
                    .clicked();
                if (clicked || input.submitted()) && !draft.trim().is_empty() {
                    arr.push(parse_scalar_guess(draft.trim()));
                    draft.clear();
                    changed = true;
                }
            });
        }
    });

    if let Some(idx) = remove_idx {
        arr.remove(idx);
        changed = true;
    }

    changed
}

fn parse_scalar_guess(raw: &str) -> Value {
    if raw == "true" {
        return Value::Boolean(true);
    }
    if raw == "false" {
        return Value::Boolean(false);
    }
    if let Ok(i) = raw.parse::<i64>() {
        return Value::Integer(i);
    }
    if raw.contains('.')
        && let Ok(f) = raw.parse::<f64>()
    {
        return Value::Float(f);
    }
    Value::String(raw.to_owned())
}
