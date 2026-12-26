//! Visual TOML form editor with live `可视化 | 源码` dual-mode toggle driven by `[_meta]`.
//!
//! Any `.toml` file—including FloatSuite's built-in `.floatsuite/config/{proxy,plugins,workbench,ai}.toml`
//! files and custom plugin/project `.toml` files—can declare a `[_meta]` block to control page
//! titles, subtitles, descriptions, notices, section cards, widgets, locks, and default values
//! WYSIWYG, keeping `file.content` bidirectionally synchronized with the syntax-highlighted editor.

use cpui::{Color, IconName, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;
use toml::Value;

use crate::clipboard::Clipboard;
use crate::state::{FileTabState, TomlEditMode};

use super::file_editor::{EditorCanvasOutcome, show_code_canvas};
use super::toml_meta::{
    FieldMeta, FieldWidget, MetaTone, TomlMeta, sort_keys_by_order,
};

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

    let header_icon = meta.icon.unwrap_or(IconName::FileConfig);
    let header_subtitle = meta.subtitle.as_deref().unwrap_or("TOML 配置文档");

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
                if show_toml_visual_form(file, effective_parsed, &meta, ui) {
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
            ui.column()
                .w_fill()
                .max_w(meta.effective_max_width())
                .gap(14)
                .children(|ui| {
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

                // 1) Top-level scalar/array keys (respecting `[layout]` columns, ordering, labels,
                //    descriptions, widgets, locks, defaults, and hidden flags)
                let scalar_keys: Vec<String> = sort_keys_by_order(
                    table
                        .iter()
                        .filter(|(k, v)| {
                            !meta.is_hidden_top_table(k)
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
                            }
                            if render_field_list_in_columns(
                                None,
                                &scalar_keys,
                                &mut table,
                                meta,
                                meta.columns,
                                &mut file.toml_array_drafts,
                                &mut remove_keys,
                                ui,
                            ) {
                                changed = true;
                            }
                        });
                }

                // 2) Nested `[section]` tables rendered as clean Winc section cards (skip UI `[meta]` / `[layout]`)
                let table_keys: Vec<String> = sort_keys_by_order(
                    table
                        .iter()
                        .filter(|(k, v)| {
                            !meta.is_hidden_top_table(k)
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

                // 3) Inline "Add Key" bar when `meta.allow_add` is enabled
                //    (defaults to `true` without `[_meta]`, `false` when `[_meta]` authors a fixed form).
                if meta.allow_add {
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
                        } else {
                            let sec_cols = sec_meta.and_then(|s| s.columns).unwrap_or(meta.columns);
                            if render_field_list_in_columns(
                                Some(prefix),
                                &scalar_keys,
                                sub,
                                meta,
                                sec_cols,
                                array_drafts,
                                &mut remove_keys,
                                ui,
                            ) {
                                changed = true;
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

#[allow(clippy::too_many_arguments)]
fn render_field_list_in_columns(
    section_prefix: Option<&str>,
    keys: &[String],
    table: &mut toml::Table,
    meta: &TomlMeta,
    columns: u32,
    array_drafts: &mut std::collections::HashMap<String, String>,
    remove_keys: &mut Vec<String>,
    ui: &mut Ui<'_>,
) -> bool {
    let mut changed = false;
    if columns < 2 {
        for (idx, key) in keys.iter().enumerate() {
            if idx > 0 && meta.present {
                ui.separator();
            }
            let full_id = match section_prefix {
                Some(prefix) => format!("{prefix}.{key}"),
                None => key.clone(),
            };
            if let Some(val) = table.get_mut(key) {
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
        return changed;
    }

    // 2-column grid layout: group compact fields into balanced 2-column rows while letting
    // explicitly `full_width`/`span = 2` fields, textareas, and arrays span the full row width.
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut pending_pair: Vec<String> = Vec::with_capacity(2);
    for key in keys {
        let full_id = match section_prefix {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key.clone(),
        };
        let fmeta = meta.field(&full_id);
        let is_wide = fmeta.is_some_and(|f| {
            f.full_width || f.widget == Some(FieldWidget::Textarea)
        }) || matches!(table.get(key), Some(Value::Array(_)));
        if is_wide {
            if !pending_pair.is_empty() {
                rows.push(std::mem::take(&mut pending_pair));
            }
            rows.push(vec![key.clone()]);
        } else {
            pending_pair.push(key.clone());
            if pending_pair.len() == 2 {
                rows.push(std::mem::take(&mut pending_pair));
            }
        }
    }
    if !pending_pair.is_empty() {
        rows.push(pending_pair);
    }

    for (row_idx, row_keys) in rows.iter().enumerate() {
        if row_idx > 0 && meta.present {
            ui.separator();
        }
        if row_keys.len() == 2 {
            ui.grid_cols(2)
                .w_fill()
                .min_w(0)
                .gap(16)
                .items_start()
                .children(|ui| {
                    for key in row_keys {
                        let full_id = match section_prefix {
                            Some(prefix) => format!("{prefix}.{key}"),
                            None => key.clone(),
                        };
                        ui.column().w_fill().min_w(0).children(|ui| {
                            if let Some(val) = table.get_mut(key) {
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
                        });
                    }
                });
        } else if let Some(key) = row_keys.first() {
            let full_id = match section_prefix {
                Some(prefix) => format!("{prefix}.{key}"),
                None => key.clone(),
            };
            if let Some(val) = table.get_mut(key) {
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
