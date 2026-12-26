//! Unified WYSIWYG TOML visual form & source editor driven 100% by `[meta]` + `[layout]`.
//!
//! Used identically for:
//! - Embedded `.floatsuite/config` Settings (`TabKind::Settings`)
//! - Standalone `.floatsuite/config/{ai,proxy,workbench,plugins}.toml` (and custom config TOMLs)
//! - Any project or `.plugin/` bundle `.toml` file
//!
//! Nothing is hardcoded outside the `.toml` file: groups, headings, presets, fields, widgets,
//! locks, defaults, and optional host actions/slots render strictly from what `[meta]` + `[layout]`
//! declares.

use cpui::{Color, IconName, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;
use toml::Value;

use crate::clipboard::Clipboard;
use crate::state::{FileTabState, TomlEditMode};

use super::file_editor::{EditorCanvasOutcome, show_code_canvas};
use super::toml_meta::{
    ActionVariant, FieldMeta, FieldWidget, LayoutGroup, LayoutItem, MetaTone, TomlMeta,
    get_value_by_path, get_value_by_path_mut, remove_value_by_path, set_value_by_path,
    sort_keys_by_order,
};

/// Callback type for rendering a `{ type = "slot", id = "..." }` / `"@slot:id"` block.
pub type HostSlotRenderer<'a> = &'a mut dyn FnMut(&str, Option<&str>, Option<&str>, &mut Ui<'_>);

/// Optional host bridge connecting declarative `[layout]` actions, slots, and dynamic comboboxes
/// to live FloatSuite runtime state.
pub struct TomlHostBridge<'a> {
    pub ai_models: &'a [String],
    pub ai_models_loading: bool,
    pub render_slot: HostSlotRenderer<'a>,
}

/// Interactive signals emitted by [`show_toml_visual_canvas`] and [`show_toml_editor_with_host`].
#[derive(Debug, Default)]
pub struct TomlEditorOutcome {
    pub canvas: EditorCanvasOutcome,
    /// True when `[meta].auto_save` is enabled and an immediate-commit edit (switch/segmented/preset
    /// or text submit/blur on a dirty field) just occurred.
    pub auto_save_now: bool,
    /// Host action button ID clicked from a `{ type = "action", id = "..." }` item.
    pub action_clicked: Option<String>,
    /// True when the user clicked the refresh icon next to an `ai_model` combobox.
    pub refresh_ai_models: bool,
    /// True when the user clicked the revert/discard button on a dirty document.
    pub revert_clicked: bool,
    /// True when the user clicked the reset-to-defaults button in the header.
    pub reset_defaults_clicked: bool,
}

/// Renders a standalone `.toml` file tab without host slots (used for generic project/plugin TOMLs).
pub fn show_toml_editor(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
) -> EditorCanvasOutcome {
    let out = show_toml_editor_with_host(
        file,
        title,
        clipboard,
        editor_plugin_actions,
        None,
        false,
        ui,
    );
    out.canvas
}

/// Renders a standalone `.toml` file tab with an optional [`TomlHostBridge`] (used for built-in
/// `.floatsuite/config/*.toml` files and any custom `.floatsuite/config/*.toml` files).
pub fn show_toml_editor_with_host(
    file: &mut FileTabState,
    title: &str,
    clipboard: &Clipboard,
    editor_plugin_actions: &[ResolvedPluginMenuAction],
    host: Option<TomlHostBridge<'_>>,
    external_reset_confirm: bool,
    ui: &mut Ui<'_>,
) -> TomlEditorOutcome {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let mut outcome = TomlEditorOutcome::default();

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
                        .disabled(!has_non_default && !external_reset_confirm)
                        .aria_label(format_args!("恢复全部默认 {title}"))
                        .tooltip("将所有配置项恢复为声明的默认值");
                    if reset_btn.clicked() {
                        if external_reset_confirm {
                            outcome.reset_defaults_clicked = true;
                        } else {
                            want_reset_all = true;
                        }
                    }
                }

                if file.dirty
                    && !meta.auto_save
                    && ui
                        .button("撤销")
                        .small()
                        .ghost()
                        .aria_label(format_args!("撤销 {title} 修改"))
                        .clicked()
                {
                    outcome.revert_clicked = true;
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
                    outcome.canvas.save_clicked = true;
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
            outcome.canvas.dirty_changed = Some(file.dirty);
            if meta.auto_save {
                outcome.auto_save_now = true;
            }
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
                    outcome.canvas.dirty_changed = out.dirty_changed;
                }
                if out.save_clicked {
                    outcome.canvas.save_clicked = true;
                }
                if out.plugin_action.is_some() {
                    outcome.canvas.plugin_action = out.plugin_action;
                }
            }
            TomlEditMode::Visual => {
                let vis = show_toml_visual_canvas(
                    file,
                    effective_parsed,
                    &meta,
                    host,
                    false,
                    ui,
                );
                if vis.canvas.dirty_changed.is_some() {
                    outcome.canvas.dirty_changed = vis.canvas.dirty_changed;
                }
                if vis.canvas.save_clicked {
                    outcome.canvas.save_clicked = true;
                }
                if vis.auto_save_now {
                    outcome.auto_save_now = true;
                }
                if vis.action_clicked.is_some() {
                    outcome.action_clicked = vis.action_clicked;
                }
                if vis.refresh_ai_models {
                    outcome.refresh_ai_models = true;
                }
                if vis.revert_clicked {
                    outcome.revert_clicked = true;
                }
            }
        }
    });

    outcome
}

/// Renders ONLY the scrollable frameless Winc visual form canvas for a TOML document.
///
/// Called both inside [`show_toml_editor_with_host`] (standalone `.toml` tab) and directly inside
/// the unified Settings tab (`TabKind::Settings`) so embedded and standalone views are 100%
/// identical pixel-for-pixel.
pub fn show_toml_visual_canvas(
    file: &mut FileTabState,
    parsed: Result<toml::Table, toml::de::Error>,
    meta: &TomlMeta,
    mut host: Option<TomlHostBridge<'_>>,
    show_inline_save_bar: bool,
    ui: &mut Ui<'_>,
) -> TomlEditorOutcome {
    let mut outcome = TomlEditorOutcome::default();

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
            return outcome;
        }
    };

    let mut changed = false;
    let mut immediate_commit = false;
    let mut remove_paths: Vec<String> = Vec::new();
    let file_was_dirty = file.dirty;

    // Left-aligned frameless Winc Settings aesthetic (`px(28) py(22)`)
    ui.scroll().fill().px(28).py(22).children(|ui| {
        ui.column()
            .w_fill()
            .max_w(meta.effective_max_width())
            .gap(16)
            .children(|ui| {
                // 0) Optional `[meta]` page heading, inline save/revert controls (when embedded in
                //    Settings without a top bar), and notice banner
                let has_heading = meta.present
                    && (meta.title.is_some()
                        || meta.description.is_some()
                        || meta.notice.is_some()
                        || meta.locked);
                if has_heading || (show_inline_save_bar && file_was_dirty && !meta.auto_save) {
                    ui.row().w_fill().items_center().gap(10).children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            if meta.title.is_some() || meta.locked {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if let Some(page_title) = meta.title.as_deref() {
                                        ui.text(page_title).text_size(16.0);
                                    }
                                    if let Some(badge) = meta.badge.as_deref() {
                                        ui.badge(badge).tone(meta.badge_tone.to_cpui());
                                    }
                                    if meta.locked && !show_inline_save_bar {
                                        ui.badge("已锁定").tone(cpui::Tone::Neutral);
                                    }
                                });
                            }
                            if let Some(desc) = meta.description.as_deref() {
                                ui.text(desc).text_size(12.0).muted();
                            }
                        });
                        if show_inline_save_bar && file_was_dirty && !meta.auto_save {
                            ui.row().gap(6).items_center().children(|ui| {
                                ui.badge("有未保存变更").warning();
                                if ui
                                    .button("保存")
                                    .icon(IconName::Save)
                                    .small()
                                    .primary()
                                    .aria_label("保存当前配置")
                                    .clicked()
                                {
                                    outcome.canvas.save_clicked = true;
                                }
                                if ui
                                    .button("撤销")
                                    .small()
                                    .ghost()
                                    .aria_label("撤销当前配置修改")
                                    .clicked()
                                {
                                    outcome.revert_clicked = true;
                                }
                            });
                        }
                    });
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
                    ui.separator();
                }

                // 1) Explicit `[[layout.groups]]` (100% declarative sections with fields, presets,
                //    host actions, and host slots)
                let mut rendered_any_group = false;
                for (grp_idx, group) in meta.groups.iter().enumerate() {
                    if grp_idx > 0 {
                        ui.separator();
                    }
                    let grp_out = show_layout_group(
                        group,
                        &mut table,
                        meta,
                        &mut file.toml_array_drafts,
                        &mut host,
                        file_was_dirty,
                        &mut remove_paths,
                        ui,
                    );
                    if grp_out.changed {
                        changed = true;
                    }
                    if grp_out.immediate_commit {
                        immediate_commit = true;
                    }
                    if grp_out.action_clicked.is_some() {
                        outcome.action_clicked = grp_out.action_clicked;
                    }
                    if grp_out.refresh_ai_models {
                        outcome.refresh_ai_models = true;
                    }
                    rendered_any_group = true;
                }

                // 2) Remaining top-level scalar/array keys not already placed in `[[layout.groups]]`
                let scalar_keys: Vec<String> = sort_keys_by_order(
                    table
                        .iter()
                        .filter(|(k, v)| {
                            !meta.is_hidden_top_table(k)
                                && !matches!(v, Value::Table(_))
                                && !meta.field(k).is_some_and(|f| f.hidden)
                                && !meta.is_field_in_groups(k)
                        })
                        .map(|(k, _)| k.clone())
                        .collect(),
                    &meta.order,
                );

                if !scalar_keys.is_empty() {
                    if rendered_any_group {
                        ui.separator();
                    }
                    ui.column().w_fill().gap(12).children(|ui| {
                        if let Some(gt) = meta.general_title.as_deref() {
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.text(gt).text_size(13.0);
                                if let Some(gd) = meta.general_description.as_deref() {
                                    ui.text(gd).text_size(11.5).muted();
                                }
                            });
                        } else if let Some(gd) = meta.general_description.as_deref() {
                            ui.text(gd).text_size(11.5).muted();
                        } else if rendered_any_group {
                            ui.text("其他配置项").text_size(13.0);
                        }
                        let list_out = render_field_list_in_columns(
                            None,
                            &scalar_keys,
                            &mut table,
                            meta,
                            meta.columns,
                            &mut file.toml_array_drafts,
                            &mut host,
                            file_was_dirty,
                            &mut remove_paths,
                            ui,
                        );
                        if list_out.changed {
                            changed = true;
                        }
                        if list_out.immediate_commit {
                            immediate_commit = true;
                        }
                        if list_out.refresh_ai_models {
                            outcome.refresh_ai_models = true;
                        }
                    });
                }

                // 3) Nested `[section]` tables not already hidden or placed in `[[layout.groups]]`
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

                for (sec_idx, sec_key) in table_keys.iter().enumerate() {
                    if rendered_any_group || !scalar_keys.is_empty() || sec_idx > 0 {
                        ui.separator();
                    }
                    if let Some(Value::Table(sub)) = table.get_mut(sec_key) {
                        let sec_out = show_toml_section_card(
                            sec_key,
                            sub,
                            meta,
                            &mut file.toml_array_drafts,
                            &mut host,
                            file_was_dirty,
                            ui,
                        );
                        if sec_out.changed {
                            changed = true;
                        }
                        if sec_out.immediate_commit {
                            immediate_commit = true;
                        }
                        if sec_out.refresh_ai_models {
                            outcome.refresh_ai_models = true;
                        }
                    }
                }

                // 4) Inline "Add Key" bar when `meta.allow_add` is enabled
                if meta.allow_add {
                    if rendered_any_group || !scalar_keys.is_empty() || !table_keys.is_empty() {
                        ui.separator();
                    }
                    ui.column().w_fill().gap(8).children(|ui| {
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
                                immediate_commit = true;
                            }
                        });
                    });
                }
            });
    });

    for path in remove_paths {
        if remove_value_by_path(&mut table, &path) {
            changed = true;
            immediate_commit = true;
        }
    }

    if changed && let Ok(serialized) = toml::to_string_pretty(&table) {
        file.content = serialized;
        file.dirty = file.content != file.saved_content;
        file.clamp_offsets();
        outcome.canvas.dirty_changed = Some(file.dirty);
    }

    if meta.auto_save && immediate_commit && file.dirty {
        outcome.auto_save_now = true;
    }

    outcome
}

#[derive(Default)]
struct GroupRenderOut {
    changed: bool,
    immediate_commit: bool,
    action_clicked: Option<String>,
    refresh_ai_models: bool,
}

#[allow(clippy::too_many_arguments)]
fn show_layout_group(
    group: &LayoutGroup,
    table: &mut toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut std::collections::HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    remove_paths: &mut Vec<String>,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
    let open_key = ("toml_grp_open", group.id.clone());
    let default_open = !group.collapsed;
    let is_open = if group.collapsible {
        ui.local(open_key.clone(), || default_open)
    } else {
        true
    };
    let mut toggle_open = false;

    ui.key(("toml_group", group.id.as_str()), |ui| {
        ui.column().w_fill().gap(12).children(|ui| {
            if group.collapsible {
                let heading = group.title.as_deref().unwrap_or(group.id.as_str());
                ui.row().w_fill().items_center().children(|ui| {
                    if ui
                        .button(heading)
                        .icon(if is_open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .small()
                        .ghost()
                        .aria_label(format_args!("展开或收起分组 {}", group.id))
                        .clicked()
                    {
                        toggle_open = true;
                    }
                });
                if is_open && let Some(desc) = group.description.as_deref() {
                    ui.text(desc).text_size(11.5).muted();
                }
            } else if group.title.is_some() || group.description.is_some() {
                ui.column().w_fill().gap(2).children(|ui| {
                    if let Some(title) = group.title.as_deref() {
                        ui.text(title).text_size(13.0);
                    }
                    if let Some(desc) = group.description.as_deref() {
                        ui.text(desc).text_size(11.5).muted();
                    }
                });
            }

            if is_open {
                let cols = group.columns.unwrap_or(meta.columns);
                let mut idx = 0usize;
                let mut rendered_row = 0usize;
                while idx < group.items.len() {
                    // When in 2-column mode, pair consecutive compact field items into a 2-col row.
                    if cols >= 2
                        && let LayoutItem::Field(path_a) = &group.items[idx]
                        && !is_wide_field(path_a, table, meta)
                        && idx + 1 < group.items.len()
                        && let LayoutItem::Field(path_b) = &group.items[idx + 1]
                        && !is_wide_field(path_b, table, meta)
                    {
                        if rendered_row > 0 {
                            ui.separator();
                        }
                        ui.grid_cols(2)
                            .w_fill()
                            .min_w(0)
                            .gap(16)
                            .items_start()
                            .children(|ui| {
                                for path in [path_a, path_b] {
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        let fo = render_group_field(
                                            path,
                                            table,
                                            meta,
                                            array_drafts,
                                            host,
                                            file_was_dirty,
                                            remove_paths,
                                            ui,
                                        );
                                        if fo.changed {
                                            out.changed = true;
                                        }
                                        if fo.immediate_commit {
                                            out.immediate_commit = true;
                                        }
                                        if fo.refresh_ai_models {
                                            out.refresh_ai_models = true;
                                        }
                                    });
                                }
                            });
                        rendered_row += 1;
                        idx += 2;
                        continue;
                    }

                    let item = &group.items[idx];
                    match item {
                        LayoutItem::Field(path) => {
                            if meta.field(path).is_some_and(|f| f.hidden) {
                                idx += 1;
                                continue;
                            }
                            if rendered_row > 0 {
                                ui.separator();
                            }
                            let fo = render_group_field(
                                path,
                                table,
                                meta,
                                array_drafts,
                                host,
                                file_was_dirty,
                                remove_paths,
                                ui,
                            );
                            if fo.changed {
                                out.changed = true;
                            }
                            if fo.immediate_commit {
                                out.immediate_commit = true;
                            }
                            if fo.refresh_ai_models {
                                out.refresh_ai_models = true;
                            }
                            rendered_row += 1;
                        }
                        LayoutItem::Presets {
                            label,
                            target,
                            options,
                            custom_label,
                        } => {
                            let cur_val = get_value_by_path(table, target)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let matched = options.iter().any(|o| o.value == cur_val);
                            let custom_sentinel = "__custom__".to_owned();
                            let mut picked = if matched {
                                cur_val
                            } else if custom_label.is_some() {
                                custom_sentinel.clone()
                            } else {
                                String::new()
                            };
                            ui.column().w_fill().gap(5).children(|ui| {
                                if let Some(lbl) = label.as_deref() {
                                    ui.text(lbl).text_size(11.5).muted();
                                }
                                let aria = label.as_deref().unwrap_or(target.as_str());
                                let changed = ui
                                    .segmented(&mut picked)
                                    .small()
                                    .aria_label(aria)
                                    .children(|seg| {
                                        for opt in options {
                                            seg.item(opt.value.clone(), opt.label.as_str());
                                        }
                                        if let Some(cl) = custom_label.as_deref() {
                                            seg.item(custom_sentinel.clone(), cl);
                                        }
                                    });
                                if changed
                                    && picked != custom_sentinel
                                    && set_value_by_path(
                                        table,
                                        target,
                                        Value::String(picked),
                                        true,
                                    )
                                {
                                    out.changed = true;
                                    out.immediate_commit = true;
                                }
                            });
                            rendered_row += 1;
                        }
                        LayoutItem::Action {
                            id,
                            label,
                            variant,
                            icon,
                        } => {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                let mut btn = ui
                                    .button(label.as_str())
                                    .small()
                                    .aria_label(label.as_str());
                                if let Some(ic) = *icon {
                                    btn = btn.icon(ic);
                                }
                                let clicked = match variant {
                                    ActionVariant::Primary => btn.primary().clicked(),
                                    ActionVariant::Outline => btn.outline().clicked(),
                                    ActionVariant::Ghost => btn.ghost().clicked(),
                                    ActionVariant::Danger => btn.danger().clicked(),
                                };
                                if clicked {
                                    out.action_clicked = Some(id.clone());
                                }
                            });
                            rendered_row += 1;
                        }
                        LayoutItem::Slot {
                            id,
                            label,
                            description,
                        } => {
                            if let Some(h) = host.as_mut() {
                                (h.render_slot)(
                                    id.as_str(),
                                    label.as_deref(),
                                    description.as_deref(),
                                    ui,
                                );
                                rendered_row += 1;
                            }
                        }
                    }
                    idx += 1;
                }
            }
        });
    });

    if toggle_open {
        ui.local_mut(open_key, || default_open, |v| *v = !*v);
    }
    out
}

fn is_wide_field(path: &str, table: &toml::Table, meta: &TomlMeta) -> bool {
    meta.field(path)
        .is_some_and(|f| f.full_width || f.widget == Some(FieldWidget::Textarea))
        || matches!(get_value_by_path(table, path), Some(Value::Array(_)))
}

#[allow(clippy::too_many_arguments)]
fn render_group_field(
    path: &str,
    table: &mut toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut std::collections::HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    remove_paths: &mut Vec<String>,
    ui: &mut Ui<'_>,
) -> FieldRenderOut {
    let leaf_key = path.rsplit('.').next().unwrap_or(path);
    let Some(val) = get_value_by_path_mut(table, path) else {
        return FieldRenderOut::default();
    };
    let fo = show_generic_field(
        path,
        leaf_key,
        val,
        meta,
        meta.field(path),
        array_drafts,
        host.as_ref(),
        file_was_dirty,
        ui,
    );
    if fo.delete {
        remove_paths.push(path.to_owned());
    }
    fo
}

#[allow(clippy::too_many_arguments)]
fn show_toml_section_card(
    prefix: &str,
    sub: &mut toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut std::collections::HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
    let sec_meta = meta.section(prefix);
    if sec_meta.is_some_and(|s| s.hidden) {
        return out;
    }

    let sec_order = sec_meta.map(|s| s.order.as_slice()).unwrap_or(&[]);
    let mut remove_keys: Vec<String> = Vec::new();
    let scalar_keys: Vec<String> = sort_keys_by_order(
        sub.iter()
            .filter(|(k, v)| {
                let full_id = format!("{prefix}.{k}");
                !matches!(v, Value::Table(_))
                    && !meta.field(&full_id).is_some_and(|f| f.hidden)
                    && !meta.is_field_in_groups(&full_id)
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
            ui.column().w_fill().gap(12).children(|ui| {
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
                                    ui.text(custom_title).text_size(13.0);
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
                            if let Some(desc) = sec_meta.and_then(|s| s.description.as_deref()) {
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
                        let list_out = render_field_list_in_columns(
                            Some(prefix),
                            &scalar_keys,
                            sub,
                            meta,
                            sec_cols,
                            array_drafts,
                            host,
                            file_was_dirty,
                            &mut remove_keys,
                            ui,
                        );
                        if list_out.changed {
                            out.changed = true;
                        }
                        if list_out.immediate_commit {
                            out.immediate_commit = true;
                        }
                        if list_out.refresh_ai_models {
                            out.refresh_ai_models = true;
                        }
                    }
                }
            });
        }

        if is_open {
            for nested in &nested_keys {
                if let Some(Value::Table(child)) = sub.get_mut(nested) {
                    let child_prefix = format!("{prefix}.{nested}");
                    ui.separator();
                    let child_out = show_toml_section_card(
                        &child_prefix,
                        child,
                        meta,
                        array_drafts,
                        host,
                        file_was_dirty,
                        ui,
                    );
                    if child_out.changed {
                        out.changed = true;
                    }
                    if child_out.immediate_commit {
                        out.immediate_commit = true;
                    }
                    if child_out.refresh_ai_models {
                        out.refresh_ai_models = true;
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
        out.changed = true;
        out.immediate_commit = true;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_field_list_in_columns(
    section_prefix: Option<&str>,
    keys: &[String],
    table: &mut toml::Table,
    meta: &TomlMeta,
    columns: u32,
    array_drafts: &mut std::collections::HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    remove_keys: &mut Vec<String>,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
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
                let fo = show_generic_field(
                    &full_id,
                    key,
                    val,
                    meta,
                    meta.field(&full_id),
                    array_drafts,
                    host.as_ref(),
                    file_was_dirty,
                    ui,
                );
                if fo.changed {
                    out.changed = true;
                }
                if fo.immediate_commit {
                    out.immediate_commit = true;
                }
                if fo.refresh_ai_models {
                    out.refresh_ai_models = true;
                }
                if fo.delete {
                    remove_keys.push(key.clone());
                }
            }
        }
        return out;
    }

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut pending_pair: Vec<String> = Vec::with_capacity(2);
    for key in keys {
        let full_id = match section_prefix {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key.clone(),
        };
        let fmeta = meta.field(&full_id);
        let is_wide = fmeta
            .is_some_and(|f| f.full_width || f.widget == Some(FieldWidget::Textarea))
            || matches!(table.get(key), Some(Value::Array(_)));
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
                                let fo = show_generic_field(
                                    &full_id,
                                    key,
                                    val,
                                    meta,
                                    meta.field(&full_id),
                                    array_drafts,
                                    host.as_ref(),
                                    file_was_dirty,
                                    ui,
                                );
                                if fo.changed {
                                    out.changed = true;
                                }
                                if fo.immediate_commit {
                                    out.immediate_commit = true;
                                }
                                if fo.refresh_ai_models {
                                    out.refresh_ai_models = true;
                                }
                                if fo.delete {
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
                let fo = show_generic_field(
                    &full_id,
                    key,
                    val,
                    meta,
                    meta.field(&full_id),
                    array_drafts,
                    host.as_ref(),
                    file_was_dirty,
                    ui,
                );
                if fo.changed {
                    out.changed = true;
                }
                if fo.immediate_commit {
                    out.immediate_commit = true;
                }
                if fo.refresh_ai_models {
                    out.refresh_ai_models = true;
                }
                if fo.delete {
                    remove_keys.push(key.clone());
                }
            }
        }
    }
    out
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

#[derive(Default)]
struct FieldRenderOut {
    changed: bool,
    immediate_commit: bool,
    delete: bool,
    refresh_ai_models: bool,
}

#[allow(clippy::too_many_arguments)]
fn show_generic_field(
    full_id: &str,
    key: &str,
    val: &mut Value,
    meta: &TomlMeta,
    field_meta: Option<&FieldMeta>,
    array_drafts: &mut std::collections::HashMap<String, String>,
    host: Option<&TomlHostBridge<'_>>,
    file_was_dirty: bool,
    ui: &mut Ui<'_>,
) -> FieldRenderOut {
    let mut out = FieldRenderOut::default();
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
                                out.changed = true;
                                out.immediate_commit = true;
                            }
                            if show_field_delete_button(full_id, allow_delete, ui) {
                                out.delete = true;
                            }
                        });
                    });
            }
            Value::String(s) => {
                let options = field_meta.map(|f| f.options.as_slice()).unwrap_or(&[]);
                let effective_widget = match widget {
                    Some(w) => w,
                    None if !options.is_empty() => FieldWidget::Select,
                    None => FieldWidget::Text,
                };

                if stacked {
                    // Single-column Segmented renders compact inline (label left, pills right)
                    // matching Winc Settings `推理强度` / `键位方案`!
                    if effective_widget == FieldWidget::Segmented
                        && !options.is_empty()
                        && meta.columns == 1
                    {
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
                                        let label = options
                                            .iter()
                                            .find(|o| o.value == *s)
                                            .map(|o| o.label.as_str())
                                            .unwrap_or(s.as_str());
                                        ui.badge(label).tone(cpui::Tone::Neutral);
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
                                            out.changed = true;
                                            out.immediate_commit = true;
                                        }
                                    }
                                    if show_field_delete_button(full_id, allow_delete, ui) {
                                        out.delete = true;
                                    }
                                });
                            });
                    } else {
                        ui.column().w_fill().gap(5).children(|ui| {
                            // Optional field-level quick presets declared via `presets = ["Label | value", ...]`
                            if let Some(presets) =
                                field_meta.map(|f| f.presets.as_slice()).filter(|p| !p.is_empty())
                                && !readonly
                            {
                                let custom_sentinel = "__custom__".to_owned();
                                let matched = presets.iter().any(|o| o.value == *s);
                                let mut picked = if matched {
                                    s.clone()
                                } else {
                                    custom_sentinel.clone()
                                };
                                let preset_lbl = field_meta
                                    .and_then(|f| f.presets_label.as_deref())
                                    .unwrap_or("快捷预设");
                                let custom_lbl = field_meta
                                    .and_then(|f| f.presets_custom.as_deref())
                                    .unwrap_or("自定义");
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.text(preset_lbl).text_size(11.5).muted();
                                    let changed = ui
                                        .segmented(&mut picked)
                                        .small()
                                        .aria_label(format_args!("TOML {full_id} 预设"))
                                        .children(|seg| {
                                            for opt in presets {
                                                seg.item(opt.value.clone(), opt.label.as_str());
                                            }
                                            seg.item(custom_sentinel.clone(), custom_lbl);
                                        });
                                    if changed && picked != custom_sentinel && *s != picked {
                                        *s = picked;
                                        out.changed = true;
                                        out.immediate_commit = true;
                                    }
                                });
                            }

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
                                            out.delete = true;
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
                                        let resp = inp.response();
                                        if resp.changed() && !readonly {
                                            *s = cur;
                                            out.changed = true;
                                        }
                                        if (resp.submitted() || resp.lost_focus())
                                            && (out.changed || file_was_dirty)
                                        {
                                            out.immediate_commit = true;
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
                                FieldWidget::AiModel => {
                                    let mut cur = s.clone();
                                    let models = host.map(|h| h.ai_models).unwrap_or(&[]);
                                    let loading = host.is_some_and(|h| h.ai_models_loading);
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        let mut pairs: Vec<(String, String)> = models
                                            .iter()
                                            .map(|m| (m.clone(), m.clone()))
                                            .collect();
                                        if !cur.trim().is_empty()
                                            && !pairs.iter().any(|(v, _)| v == &cur)
                                        {
                                            pairs.insert(0, (cur.clone(), cur.clone()));
                                        }
                                        if pairs.is_empty() {
                                            let resp = ui
                                                .text_input(&mut cur)
                                                .mono()
                                                .small()
                                                .w_fill()
                                                .placeholder(
                                                    placeholder.unwrap_or("输入模型 ID…"),
                                                )
                                                .aria_label(format_args!("TOML {full_id}"))
                                                .response();
                                            if resp.changed() && !readonly {
                                                *s = cur;
                                                out.changed = true;
                                            }
                                            if (resp.submitted() || resp.lost_focus())
                                                && (out.changed || file_was_dirty)
                                            {
                                                out.immediate_commit = true;
                                            }
                                        } else {
                                            let resp = ui
                                                .combobox(&mut cur, &pairs)
                                                .small()
                                                .w_fill()
                                                .placeholder(
                                                    placeholder.unwrap_or("选择或输入模型 ID…"),
                                                )
                                                .aria_label(format_args!("TOML {full_id}"))
                                                .response();
                                            if resp.changed() && !readonly {
                                                *s = cur;
                                                out.changed = true;
                                                out.immediate_commit = true;
                                            }
                                        }
                                        if host.is_some()
                                            && ui
                                                .button("刷新模型")
                                                .icon(IconName::Refresh)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .loading(loading)
                                                .aria_label("刷新设置模型列表")
                                                .tooltip("从 /models 刷新模型列表")
                                                .clicked()
                                        {
                                            out.refresh_ai_models = true;
                                        }
                                    });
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
                                    let resp = area.response();
                                    if resp.changed() && !readonly {
                                        *s = cur;
                                        out.changed = true;
                                    }
                                    if resp.lost_focus() && (out.changed || file_was_dirty) {
                                        out.immediate_commit = true;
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
                                            out.changed = true;
                                            out.immediate_commit = true;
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
                                            out.changed = true;
                                            out.immediate_commit = true;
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
                                    let resp = inp.response();
                                    if resp.changed() && !readonly {
                                        *s = cur;
                                        out.changed = true;
                                    }
                                    if (resp.submitted() || resp.lost_focus())
                                        && (out.changed || file_was_dirty)
                                    {
                                        out.immediate_commit = true;
                                    }
                                }
                            }
                        });
                    }
                } else {
                    let mut cur = s.clone();
                    ui.row().w_fill().items_center().gap(10).children(|ui| {
                        ui.row().w(180).overflow_hidden().children(|ui| {
                            ui.text(key).mono().text_sm().truncate();
                        });
                        let resp = ui
                            .text_input(&mut cur)
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label(format_args!("TOML {full_id}"))
                            .response();
                        if resp.changed() {
                            *s = cur;
                            out.changed = true;
                        }
                        if (resp.submitted() || resp.lost_focus())
                            && (out.changed || file_was_dirty)
                        {
                            out.immediate_commit = true;
                        }
                        if show_field_delete_button(full_id, allow_delete, ui) {
                            out.delete = true;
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
                            let resp = inp.response();
                            if resp.changed()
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
                                out.changed = true;
                            }
                            if (resp.submitted() || resp.lost_focus())
                                && (out.changed || file_was_dirty)
                            {
                                out.immediate_commit = true;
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
                                out.delete = true;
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
                            let resp = inp.response();
                            if resp.changed()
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
                                out.changed = true;
                            }
                            if (resp.submitted() || resp.lost_focus())
                                && (out.changed || file_was_dirty)
                            {
                                out.immediate_commit = true;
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
                                out.delete = true;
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
                                    out.delete = true;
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
                        out.changed = true;
                        out.immediate_commit = true;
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
                            let resp = inp.response();
                            if resp.changed()
                                && !readonly
                                && let Ok(parsed) = cur.trim().parse::<toml::value::Datetime>()
                            {
                                *dt = parsed;
                                out.changed = true;
                            }
                            if (resp.submitted() || resp.lost_focus())
                                && (out.changed || file_was_dirty)
                            {
                                out.immediate_commit = true;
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
                                out.delete = true;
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
        out.changed = true;
        out.immediate_commit = true;
    }

    out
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
