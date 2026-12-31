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

use std::collections::HashMap;
use std::hash::Hasher as _;
use std::sync::Arc;

use cpui::{Color, IconName, Ui};
use floatsuite_plugin::ResolvedPluginMenuAction;
use toml::Value;

use crate::clipboard::Clipboard;
use crate::state::{EditorSnapshot, FileTabState, TomlEditMode};

use super::file_editor::{ContentFingerprint, EditorCanvasOutcome, show_code_canvas};
use super::toml_meta::{
    ActionVariant, FieldMeta, FieldWidget, LayoutGroup, LayoutItem, MetaTone, TomlMeta,
    get_value_by_path, remove_value_by_path, set_value_by_path, sort_keys_by_order,
};
use super::with_chrome_icons;

const MAX_TOML_UNDO: usize = 200;

/// Precomputed sorted key entry for a TOML scalar/array field (zero per-frame `format!`/`String` allocs).
pub(crate) struct CachedTomlKeyPlan {
    pub leaf_key: String,
    pub full_id: String,
}

/// Precomputed visibility + sorted key/child plan for a nested `[section]` table.
pub(crate) struct CachedTomlSectionPlan {
    pub prefix: String,
    pub scalar_keys: Vec<CachedTomlKeyPlan>,
    pub nested_sections: Vec<(String, CachedTomlSectionPlan)>,
}

/// Cached parsed TOML document + metadata keyed by content fingerprint so steady-state UI frames
/// perform zero `toml::from_str`, zero `TomlMeta::from_table`, zero `toml::Table` clones, and zero
/// per-frame key cloning/sorting.
pub(crate) struct CachedTomlDoc {
    pub parsed: Result<Arc<toml::Table>, String>,
    pub meta: Arc<TomlMeta>,
    pub has_defaults: bool,
    pub has_non_default: bool,
    pub uses_ai_models: bool,
    pub uses_plugins_slot: bool,
    pub uses_browser_slot: bool,
    pub top_scalar_keys: Vec<CachedTomlKeyPlan>,
    pub top_sections: Vec<(String, CachedTomlSectionPlan)>,
}

#[derive(Default)]
struct CachedTomlSlot {
    fp: ContentFingerprint,
    valid: bool,
    doc: Option<Arc<CachedTomlDoc>>,
}

#[derive(Default)]
struct CachedAiModelPairsSlot {
    key: Option<(usize, u64, String)>,
    pairs: Arc<Vec<(String, String)>>,
}

#[derive(Default)]
struct ScalarDraftState {
    last_canonical: String,
    text: String,
    error: Option<String>,
}

fn format_numeric_range(min_bound: Option<f64>, max_bound: Option<f64>, as_int: bool) -> Option<String> {
    let fmt = |v: f64| {
        if as_int {
            (v.round() as i64).to_string()
        } else {
            v.to_string()
        }
    };
    match (min_bound, max_bound) {
        (Some(lo), Some(hi)) => Some(format!("{} ~ {}", fmt(lo), fmt(hi))),
        (Some(lo), None) => Some(format!("≥ {}", fmt(lo))),
        (None, Some(hi)) => Some(format!("≤ {}", fmt(hi))),
        (None, None) => None,
    }
}

enum TomlMutation {
    SetPath {
        path: String,
        value: Value,
        create_missing: bool,
    },
    RemovePath {
        path: String,
    },
    InsertTop {
        key: String,
        value: Value,
    },
}

fn hash_key<T: std::hash::Hash>(v: &T) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

/// Returns an `Arc<CachedTomlDoc>` parsed from `content`, hitting an O(1) `ui.local_mut` cache
/// whenever `content` is unchanged.
pub(crate) fn get_or_parse_toml_cached(
    ui: &mut Ui<'_>,
    cache_salt: u64,
    content: &str,
) -> Arc<CachedTomlDoc> {
    let fp = ContentFingerprint::compute(content, 0, 0);
    ui.local_mut(("toml_doc_cache", cache_salt), CachedTomlSlot::default, |slot| {
        if !slot.valid || slot.fp != fp || slot.doc.is_none() {
            let parsed = match toml::from_str::<toml::Table>(content) {
                Ok(tbl) => Ok(Arc::new(tbl)),
                Err(err) => Err(err.to_string()),
            };
            let meta = parsed
                .as_ref()
                .map(|tbl| TomlMeta::from_table(tbl))
                .unwrap_or_default();
            let has_defaults = meta.has_any_defaults();
            let has_non_default = parsed
                .as_ref()
                .is_ok_and(|tbl| meta.has_non_default_values(tbl));
            let uses_ai_models = meta
                .fields
                .values()
                .any(|f| f.widget == Some(FieldWidget::AiModel))
                || meta.groups.iter().any(|g| {
                    g.items.iter().any(|it| {
                        matches!(it, LayoutItem::Slot { id, .. } if id.starts_with("ai."))
                    })
                });
            let uses_plugins_slot = meta.groups.iter().any(|g| {
                g.items
                    .iter()
                    .any(|it| matches!(it, LayoutItem::Slot { id, .. } if id == "plugins.list"))
            });
            let uses_browser_slot = meta.groups.iter().any(|g| {
                g.items.iter().any(|it| {
                    matches!(
                        it,
                        LayoutItem::Slot { id, .. }
                            if id == "browser.engines" || id == "workbench.browser"
                    )
                })
            });
            let (top_scalar_keys, top_sections) = match &parsed {
                Ok(tbl) => build_top_level_plans(tbl, &meta),
                Err(_) => (Vec::new(), Vec::new()),
            };
            slot.fp = fp;
            slot.valid = true;
            slot.doc = Some(Arc::new(CachedTomlDoc {
                parsed,
                meta: Arc::new(meta),
                has_defaults,
                has_non_default,
                uses_ai_models,
                uses_plugins_slot,
                uses_browser_slot,
                top_scalar_keys,
                top_sections,
            }));
        }
        Arc::clone(slot.doc.as_ref().expect("toml doc cache initialized"))
    })
}

fn build_top_level_plans(
    table: &toml::Table,
    meta: &TomlMeta,
) -> (Vec<CachedTomlKeyPlan>, Vec<(String, CachedTomlSectionPlan)>) {
    let scalar_raw: Vec<String> = table
        .iter()
        .filter(|(k, v)| {
            !meta.is_hidden_top_table(k)
                && !matches!(v, Value::Table(_))
                && !meta.field(k).is_some_and(|f| f.hidden)
                && !meta.is_field_in_groups(k)
        })
        .map(|(k, _)| k.clone())
        .collect();
    let top_scalar_keys: Vec<CachedTomlKeyPlan> = sort_keys_by_order(scalar_raw, &meta.order)
        .into_iter()
        .map(|leaf_key| CachedTomlKeyPlan {
            full_id: leaf_key.clone(),
            leaf_key,
        })
        .collect();

    let mut sec_map: HashMap<String, CachedTomlSectionPlan> = HashMap::new();
    let mut sec_raw: Vec<String> = Vec::new();
    for (k, v) in table {
        if meta.is_hidden_top_table(k) || meta.section(k).is_some_and(|s| s.hidden) {
            continue;
        }
        if let Value::Table(sub) = v
            && let Some(plan) = build_section_plan(k.clone(), sub, meta)
        {
            sec_raw.push(k.clone());
            sec_map.insert(k.clone(), plan);
        }
    }
    let top_sections: Vec<(String, CachedTomlSectionPlan)> =
        sort_keys_by_order(sec_raw, &meta.order)
            .into_iter()
            .filter_map(|k| sec_map.remove(&k).map(|plan| (k, plan)))
            .collect();

    (top_scalar_keys, top_sections)
}

fn build_section_plan(
    prefix: String,
    sub: &toml::Table,
    meta: &TomlMeta,
) -> Option<CachedTomlSectionPlan> {
    if meta.section(&prefix).is_some_and(|s| s.hidden) {
        return None;
    }
    let sec_order = meta.section(&prefix).map(|s| s.order.as_slice()).unwrap_or(&[]);
    let scalar_raw: Vec<String> = sub
        .iter()
        .filter(|(k, v)| {
            let full_id = format!("{prefix}.{k}");
            !matches!(v, Value::Table(_))
                && !meta.field(&full_id).is_some_and(|f| f.hidden)
                && !meta.is_field_in_groups(&full_id)
        })
        .map(|(k, _)| k.clone())
        .collect();
    let scalar_keys: Vec<CachedTomlKeyPlan> = sort_keys_by_order(scalar_raw, sec_order)
        .into_iter()
        .map(|leaf_key| {
            let full_id = format!("{prefix}.{leaf_key}");
            CachedTomlKeyPlan { leaf_key, full_id }
        })
        .collect();

    let mut nested_map: HashMap<String, CachedTomlSectionPlan> = HashMap::new();
    let mut nested_raw: Vec<String> = Vec::new();
    for (k, v) in sub {
        if let Value::Table(child) = v {
            let child_prefix = format!("{prefix}.{k}");
            if let Some(plan) = build_section_plan(child_prefix, child, meta) {
                nested_raw.push(k.clone());
                nested_map.insert(k.clone(), plan);
            }
        }
    }
    let nested_sections: Vec<(String, CachedTomlSectionPlan)> =
        sort_keys_by_order(nested_raw, sec_order)
            .into_iter()
            .filter_map(|k| nested_map.remove(&k).map(|plan| (k, plan)))
            .collect();

    // Avoid emitting bogus `（空表）` cards for non-empty tables whose keys are all placed in
    // `[[layout.groups]]` or hidden, while keeping explicitly empty user tables visible.
    if scalar_keys.is_empty() && nested_sections.is_empty() && !sub.is_empty() {
        return None;
    }

    Some(CachedTomlSectionPlan {
        prefix,
        scalar_keys,
        nested_sections,
    })
}

fn invalidate_toml_cache(ui: &mut Ui<'_>, cache_salt: u64) {
    ui.local_mut(("toml_doc_cache", cache_salt), CachedTomlSlot::default, |slot| {
        slot.valid = false;
    });
}

fn push_toml_undo(file: &mut FileTabState) {
    if file.undo_stack.len() >= MAX_TOML_UNDO {
        file.undo_stack.remove(0);
    }
    file.undo_stack.push(EditorSnapshot {
        content: file.content.clone(),
        cursor: file.cursor,
        anchor: file.anchor,
    });
    file.redo_stack.clear();
}

/// Serializes `table` via `toml::to_string_pretty` while preserving any leading `#` file-header
/// comment block from `prev_content`.
fn serialize_toml_preserving_header_comments(
    prev_content: &str,
    table: &toml::Table,
) -> Result<String, toml::ser::Error> {
    let serialized = toml::to_string_pretty(table)?;
    let mut header_end = 0usize;
    let mut has_comment = false;
    let mut offset = 0usize;
    for raw_line in prev_content.split_inclusive('\n') {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('#') {
            has_comment = true;
            offset += raw_line.len();
            header_end = offset;
        } else if trimmed.is_empty() {
            offset += raw_line.len();
            if has_comment {
                header_end = offset;
            }
        } else {
            break;
        }
    }
    if has_comment && header_end > 0 && !serialized.trim_start().starts_with('#') {
        let prefix = &prev_content[..header_end];
        let mut out = String::with_capacity(prefix.len() + serialized.len() + 1);
        out.push_str(prefix);
        if !prefix.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&serialized);
        Ok(out)
    } else {
        Ok(serialized)
    }
}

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
    let mut out = show_toml_editor_with_host(
        file,
        title,
        clipboard,
        editor_plugin_actions,
        None,
        false,
        ui,
    );
    if out.revert_clicked {
        push_toml_undo(file);
        file.content = file.saved_content.clone();
        file.dirty = false;
        file.clamp_offsets();
        invalidate_toml_cache(ui, hash_key(&file.path));
        out.canvas.dirty_changed = Some(false);
    }
    if out.auto_save_now {
        out.canvas.save_clicked = true;
    }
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

    let cache_salt = hash_key(&file.path);
    let cached = get_or_parse_toml_cached(ui, cache_salt, &file.content);
    let meta = &cached.meta;
    let has_defaults = cached.has_defaults;
    let has_non_default = cached.has_non_default;
    let mut want_reset_all = false;

    let header_icon = meta.icon.unwrap_or(IconName::FileConfig);
    let header_subtitle = meta.subtitle.as_deref().unwrap_or("TOML 配置文档");

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc dual-mode switcher bar (responsive so `保存` never clips on narrow panes)
        let header_w = ui.available_width();
        ui.row()
            .w_fill()
            .min_w(0)
            .h(34)
            .px(12)
            .gap(if header_w < 420.0 { 4 } else { 8 })
            .items_center()
            .overflow_hidden()
            .bg(t.background)
            .children(|ui| {
                ui.icon(header_icon).size(14).text_color(t.muted_foreground);
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .overflow_hidden()
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.text(title).text_size(12.5).truncate();
                        if meta.title.is_none()
                            && header_w >= 460.0
                            && let Some(badge) = meta.badge.as_deref()
                        {
                            ui.badge(badge).tone(meta.badge_tone.to_cpui());
                        }
                        if header_w >= 540.0 {
                            ui.text(header_subtitle).text_size(11.5).muted().truncate();
                        }
                        if file.dirty && header_w >= 400.0 {
                            ui.badge("未保存").warning();
                        }
                    });

                // Segmented pill aligned with native `ui.segmented` styling while preserving
                // explicit `Role::Button` aria labels (`TOML 可视化模式` / `TOML 源码模式`).
                let seg_active_bg = if is_dark { t.surface } else { t.background };
                ui.row()
                    .p(2)
                    .gap(2)
                    .rounded(t.radius)
                    .bg(t.muted)
                    .items_center()
                    .children(|ui| {
                        let vis_active = file.toml_mode == TomlEditMode::Visual;
                        let src_active = file.toml_mode == TomlEditMode::Source;

                        let mut active_btn_theme = ui.theme();
                        active_btn_theme.muted = Color::hex(0x000000).alpha(0.0);
                        let mut inactive_btn_theme = ui.theme();
                        inactive_btn_theme.foreground = t.muted_foreground;
                        inactive_btn_theme.muted = Color::hex(0x000000).alpha(0.0);

                        ui.row()
                            .rounded((t.radius - 2.0).max(4.0))
                            .when(vis_active, |r| {
                                let r = r.bg(seg_active_bg);
                                if !is_dark { r.shadow_sm() } else { r }
                            })
                            .children(|ui| {
                                let clicked = ui.with_theme(
                                    if vis_active { active_btn_theme } else { inactive_btn_theme },
                                    |ui| {
                                        ui.button("可视化")
                                            .small()
                                            .ghost()
                                            .aria_label("TOML 可视化模式")
                                            .clicked()
                                    },
                                );
                                if clicked {
                                    file.toml_mode = TomlEditMode::Visual;
                                }
                            });

                        ui.row()
                            .rounded((t.radius - 2.0).max(4.0))
                            .when(src_active, |r| {
                                let r = r.bg(seg_active_bg);
                                if !is_dark { r.shadow_sm() } else { r }
                            })
                            .children(|ui| {
                                let clicked = ui.with_theme(
                                    if src_active { active_btn_theme } else { inactive_btn_theme },
                                    |ui| {
                                        ui.button("源码")
                                            .small()
                                            .ghost()
                                            .aria_label("TOML 源码模式")
                                            .clicked()
                                    },
                                );
                                if clicked {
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
                        .when(header_w < 500.0, |b| b.icon_only())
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
                        .button("放弃修改")
                        .icon(IconName::Undo)
                        .small()
                        .ghost()
                        .when(header_w < 440.0, |b| b.icon_only())
                        .aria_label(format_args!("放弃 {title} 修改"))
                        .tooltip("放弃修改")
                        .clicked()
                {
                    outcome.revert_clicked = true;
                }

                let save_btn = if file.dirty {
                    ui.button("保存")
                        .icon(IconName::Save)
                        .small()
                        .primary()
                        .when(header_w < 380.0, |b| b.icon_only())
                        .aria_label(format_args!("保存 {title}"))
                        .tooltip("保存")
                } else {
                    ui.button("保存")
                        .icon(IconName::Save)
                        .small()
                        .ghost()
                        .when(header_w < 380.0, |b| b.icon_only())
                        .disabled(true)
                        .aria_label(format_args!("保存 {title}"))
                        .tooltip("保存")
                };
                if save_btn.clicked() {
                    outcome.canvas.save_clicked = true;
                }
            });

        ui.separator();

        if want_reset_all
            && let Ok(tbl_arc) = &cached.parsed
        {
            let mut tbl = (**tbl_arc).clone();
            if meta.reset_table_to_defaults(&mut tbl)
                && let Ok(serialized) = serialize_toml_preserving_header_comments(&file.content, &tbl)
            {
                push_toml_undo(file);
                file.content = serialized;
                file.dirty = file.content != file.saved_content;
                file.clamp_offsets();
                invalidate_toml_cache(ui, cache_salt);
                outcome.canvas.dirty_changed = Some(file.dirty);
                if meta.auto_save {
                    outcome.auto_save_now = true;
                }
            }
        }

        let effective_cached = if want_reset_all {
            get_or_parse_toml_cached(ui, cache_salt, &file.content)
        } else {
            Arc::clone(&cached)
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
                if out.ai_action.is_some() {
                    outcome.canvas.ai_action = out.ai_action;
                }
                if out.plugin_action.is_some() {
                    outcome.canvas.plugin_action = out.plugin_action;
                }
                if out.plugin_selection_range.is_some() {
                    outcome.canvas.plugin_selection_range = out.plugin_selection_range;
                }
            }
            TomlEditMode::Visual => {
                let vis = show_toml_visual_canvas_cached(
                    file,
                    &effective_cached,
                    cache_salt,
                    host,
                    false,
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
pub(crate) fn show_toml_visual_canvas_cached(
    file: &mut FileTabState,
    cached: &CachedTomlDoc,
    cache_salt: u64,
    mut host: Option<TomlHostBridge<'_>>,
    show_inline_save_bar: bool,
    force_readonly: bool,
    ui: &mut Ui<'_>,
) -> TomlEditorOutcome {
    let mut outcome = TomlEditorOutcome::default();
    let meta = cached.meta.as_ref();

    let table_arc = match &cached.parsed {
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
    let table: &toml::Table = table_arc.as_ref();

    let mut mutations: Vec<TomlMutation> = Vec::new();
    let mut immediate_commit = false;
    let file_was_dirty = file.dirty;

    // Left-aligned frameless Winc Settings aesthetic (`px(28) py(22)`)
    ui.scroll()
        .fill()
        .min_w(0)
        .px(28)
        .py(22)
        .scrollbar_gutter()
        .children(|ui| {
        ui.column()
            .w_fill()
            .min_w(0)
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
                if has_heading
                    || (show_inline_save_bar && file_was_dirty && !meta.auto_save && !force_readonly)
                {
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
                        if show_inline_save_bar
                            && file_was_dirty
                            && !meta.auto_save
                            && !force_readonly
                        {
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
                        table,
                        meta,
                        &mut file.toml_array_drafts,
                        &mut host,
                        file_was_dirty,
                        force_readonly,
                        &mut mutations,
                        ui,
                    );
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
                let scalar_keys = &cached.top_scalar_keys;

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
                            scalar_keys,
                            table,
                            meta,
                            meta.columns,
                            &mut file.toml_array_drafts,
                            &mut host,
                            file_was_dirty,
                            force_readonly,
                            &mut mutations,
                            ui,
                        );
                        if list_out.immediate_commit {
                            immediate_commit = true;
                        }
                        if list_out.refresh_ai_models {
                            outcome.refresh_ai_models = true;
                        }
                    });
                }

                // 3) Nested `[section]` tables not already hidden or placed in `[[layout.groups]]`
                let top_sections = &cached.top_sections;

                for (sec_idx, (sec_key, sec_plan)) in top_sections.iter().enumerate() {
                    if rendered_any_group || !scalar_keys.is_empty() || sec_idx > 0 {
                        ui.separator();
                    }
                    if let Some(Value::Table(sub)) = table.get(sec_key) {
                        let sec_out = show_toml_section_card(
                            sec_plan,
                            sub,
                            meta,
                            &mut file.toml_array_drafts,
                            &mut host,
                            file_was_dirty,
                            force_readonly,
                            &mut mutations,
                            ui,
                        );
                        if sec_out.immediate_commit {
                            immediate_commit = true;
                        }
                        if sec_out.refresh_ai_models {
                            outcome.refresh_ai_models = true;
                        }
                    }
                }

                // 4) Inline "Add Key" bar when `meta.allow_add` is enabled
                if meta.allow_add && !force_readonly {
                    if rendered_any_group || !scalar_keys.is_empty() || !top_sections.is_empty() {
                        ui.separator();
                    }
                    ui.column().w_fill().gap(8).children(|ui| {
                        ui.text("添加配置项").text_size(12.0).muted();
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            let key_resp = ui
                                .text_input(&mut file.toml_add_key)
                                .placeholder("键名 (例如 timeout)")
                                .mono()
                                .small()
                                .w(180)
                                .aria_label("新增 TOML 键名")
                                .response();
                            let val_resp = ui
                                .text_input(&mut file.toml_add_val)
                                .placeholder("值 (自动识别 true/false/数字/字符串)")
                                .mono()
                                .small()
                                .w_fill()
                                .aria_label("新增 TOML 值")
                                .response();
                            let can_add = !file.toml_add_key.trim().is_empty();
                            let btn_clicked = ui
                                .button("添加")
                                .icon(IconName::Plus)
                                .small()
                                .outline()
                                .disabled(!can_add)
                                .aria_label("添加 TOML 配置项")
                                .clicked();
                            if can_add
                                && (btn_clicked || key_resp.submitted() || val_resp.submitted())
                            {
                                let k = file.toml_add_key.trim().to_owned();
                                let v = parse_scalar_guess(file.toml_add_val.trim());
                                mutations.push(TomlMutation::InsertTop { key: k, value: v });
                                file.toml_add_key.clear();
                                file.toml_add_val.clear();
                                immediate_commit = true;
                            }
                        });
                    });
                }
            });
    });

    // Clone & re-serialize the TOML table ONLY when an actual mutation occurred!
    if !force_readonly && !mutations.is_empty() {
        let mut next_table = (**table_arc).clone();
        let mut actually_changed = false;
        for m in mutations {
            match m {
                TomlMutation::SetPath {
                    path,
                    value,
                    create_missing,
                } => {
                    if set_value_by_path(&mut next_table, &path, value, create_missing) {
                        actually_changed = true;
                    }
                }
                TomlMutation::RemovePath { path } => {
                    if remove_value_by_path(&mut next_table, &path) {
                        actually_changed = true;
                    }
                }
                TomlMutation::InsertTop { key, value } => {
                    next_table.insert(key, value);
                    actually_changed = true;
                }
            }
        }
        if actually_changed
            && let Ok(serialized) =
                serialize_toml_preserving_header_comments(&file.content, &next_table)
        {
            push_toml_undo(file);
            file.content = serialized;
            file.dirty = file.content != file.saved_content;
            file.clamp_offsets();
            invalidate_toml_cache(ui, cache_salt);
            outcome.canvas.dirty_changed = Some(file.dirty);
        }
    }

    if !force_readonly && meta.auto_save && immediate_commit && file.dirty {
        outcome.auto_save_now = true;
    }

    outcome
}

#[derive(Default)]
struct GroupRenderOut {
    immediate_commit: bool,
    action_clicked: Option<String>,
    refresh_ai_models: bool,
}

#[allow(clippy::too_many_arguments)]
fn show_layout_group(
    group: &LayoutGroup,
    table: &toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    force_readonly: bool,
    mutations: &mut Vec<TomlMutation>,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
    let open_key = ("toml_grp_open", hash_key(&group.id));
    let default_open = !group.collapsed;
    let is_open = if group.collapsible {
        ui.local(open_key, || default_open)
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
                // Filter out hidden fields BEFORE 2-column pairing so hidden fields never leak in
                // 2-col groups and visible fields pair cleanly without gaps.
                let visible_items: Vec<&LayoutItem> = group
                    .items
                    .iter()
                    .filter(|item| {
                        !matches!(item, LayoutItem::Field(p) if meta.field(p).is_some_and(|f| f.hidden))
                    })
                    .collect();

                let mut idx = 0usize;
                let mut rendered_row = 0usize;
                while idx < visible_items.len() {
                    if cols >= 2
                        && let LayoutItem::Field(path_a) = visible_items[idx]
                        && !is_wide_field(path_a, table, meta)
                        && idx + 1 < visible_items.len()
                        && let LayoutItem::Field(path_b) = visible_items[idx + 1]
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
                                            force_readonly,
                                            mutations,
                                            ui,
                                        );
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

                    let item = visible_items[idx];
                    match item {
                        LayoutItem::Field(path) => {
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
                                force_readonly,
                                mutations,
                                ui,
                            );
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
                                            seg.item(opt.value.clone(), opt.label.as_str())
                                                .disabled(force_readonly);
                                        }
                                        if let Some(cl) = custom_label.as_deref() {
                                            seg.item(custom_sentinel.clone(), cl)
                                                .disabled(force_readonly);
                                        }
                                    });
                                if changed && !force_readonly && picked != custom_sentinel {
                                    mutations.push(TomlMutation::SetPath {
                                        path: target.clone(),
                                        value: Value::String(picked),
                                        create_missing: true,
                                    });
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
                                    .disabled(force_readonly)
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
                                if clicked && !force_readonly {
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
    table: &toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    force_readonly: bool,
    mutations: &mut Vec<TomlMutation>,
    ui: &mut Ui<'_>,
) -> FieldRenderOut {
    let leaf_key = path.rsplit('.').next().unwrap_or(path);
    let Some(val) = get_value_by_path(table, path) else {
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
        force_readonly,
        mutations,
        ui,
    );
    if fo.delete && !force_readonly {
        mutations.push(TomlMutation::RemovePath {
            path: path.to_owned(),
        });
    }
    fo
}

#[allow(clippy::too_many_arguments)]
fn show_toml_section_card(
    plan: &CachedTomlSectionPlan,
    sub: &toml::Table,
    meta: &TomlMeta,
    array_drafts: &mut HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    force_readonly: bool,
    mutations: &mut Vec<TomlMutation>,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
    let prefix = plan.prefix.as_str();
    let sec_meta = meta.section(prefix);
    let scalar_keys = &plan.scalar_keys;
    let nested_sections = &plan.nested_sections;

    let collapsible = sec_meta.is_some_and(|s| s.collapsible);
    let default_open = sec_meta.map(|s| !s.collapsed).unwrap_or(true);
    let sec_open_key = ("toml_sec_open", hash_key(&prefix));
    let is_open = if collapsible {
        ui.local(sec_open_key, || default_open)
    } else {
        true
    };
    let mut toggle_sec_open = false;

    ui.key(("toml_section", prefix), |ui| {
        if !scalar_keys.is_empty() || (nested_sections.is_empty() && sub.is_empty()) {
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
                            scalar_keys,
                            sub,
                            meta,
                            sec_cols,
                            array_drafts,
                            host,
                            file_was_dirty,
                            force_readonly,
                            mutations,
                            ui,
                        );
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
            for (n_idx, (nested_key, child_plan)) in nested_sections.iter().enumerate() {
                if let Some(Value::Table(child)) = sub.get(nested_key) {
                    if !scalar_keys.is_empty() || n_idx > 0 {
                        ui.separator();
                    }
                    let child_out = show_toml_section_card(
                        child_plan,
                        child,
                        meta,
                        array_drafts,
                        host,
                        file_was_dirty,
                        force_readonly,
                        mutations,
                        ui,
                    );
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

    out
}

#[allow(clippy::too_many_arguments)]
fn render_field_list_in_columns(
    keys: &[CachedTomlKeyPlan],
    table: &toml::Table,
    meta: &TomlMeta,
    columns: u32,
    array_drafts: &mut HashMap<String, String>,
    host: &mut Option<TomlHostBridge<'_>>,
    file_was_dirty: bool,
    force_readonly: bool,
    mutations: &mut Vec<TomlMutation>,
    ui: &mut Ui<'_>,
) -> GroupRenderOut {
    let mut out = GroupRenderOut::default();
    if columns < 2 {
        for (idx, kp) in keys.iter().enumerate() {
            if idx > 0 && meta.present {
                ui.separator();
            }
            let full_id = kp.full_id.as_str();
            let leaf_key = kp.leaf_key.as_str();
            if let Some(val) = table.get(leaf_key) {
                let fo = show_generic_field(
                    full_id,
                    leaf_key,
                    val,
                    meta,
                    meta.field(full_id),
                    array_drafts,
                    host.as_ref(),
                    file_was_dirty,
                    force_readonly,
                    mutations,
                    ui,
                );
                if fo.immediate_commit {
                    out.immediate_commit = true;
                }
                if fo.refresh_ai_models {
                    out.refresh_ai_models = true;
                }
                if fo.delete && !force_readonly {
                    mutations.push(TomlMutation::RemovePath {
                        path: full_id.to_owned(),
                    });
                    out.immediate_commit = true;
                }
            }
        }
        return out;
    }

    let mut row_idx = 0usize;
    let mut pending: Option<&CachedTomlKeyPlan> = None;

    let flush_single = |kp: &CachedTomlKeyPlan,
                            row_idx: &mut usize,
                            out: &mut GroupRenderOut,
                            array_drafts: &mut HashMap<String, String>,
                            host: &mut Option<TomlHostBridge<'_>>,
                            mutations: &mut Vec<TomlMutation>,
                            ui: &mut Ui<'_>| {
        if *row_idx > 0 && meta.present {
            ui.separator();
        }
        *row_idx += 1;
        let full_id = kp.full_id.as_str();
        let leaf_key = kp.leaf_key.as_str();
        if let Some(val) = table.get(leaf_key) {
            let fo = show_generic_field(
                full_id,
                leaf_key,
                val,
                meta,
                meta.field(full_id),
                array_drafts,
                host.as_ref(),
                file_was_dirty,
                force_readonly,
                mutations,
                ui,
            );
            if fo.immediate_commit {
                out.immediate_commit = true;
            }
            if fo.refresh_ai_models {
                out.refresh_ai_models = true;
            }
            if fo.delete && !force_readonly {
                mutations.push(TomlMutation::RemovePath {
                    path: full_id.to_owned(),
                });
                out.immediate_commit = true;
            }
        }
    };

    for kp in keys {
        let fmeta = meta.field(&kp.full_id);
        let is_wide = fmeta
            .is_some_and(|f| f.full_width || f.widget == Some(FieldWidget::Textarea))
            || matches!(table.get(&kp.leaf_key), Some(Value::Array(_)));
        if is_wide {
            if let Some(prev) = pending.take() {
                flush_single(
                    prev,
                    &mut row_idx,
                    &mut out,
                    array_drafts,
                    host,
                    mutations,
                    ui,
                );
            }
            flush_single(
                kp,
                &mut row_idx,
                &mut out,
                array_drafts,
                host,
                mutations,
                ui,
            );
        } else if let Some(prev) = pending.take() {
            if row_idx > 0 && meta.present {
                ui.separator();
            }
            row_idx += 1;
            ui.grid_cols(2)
                .w_fill()
                .min_w(0)
                .gap(16)
                .items_start()
                .children(|ui| {
                    for pair_kp in [prev, kp] {
                        let full_id = pair_kp.full_id.as_str();
                        let leaf_key = pair_kp.leaf_key.as_str();
                        ui.column().w_fill().min_w(0).children(|ui| {
                            if let Some(val) = table.get(leaf_key) {
                                let fo = show_generic_field(
                                    full_id,
                                    leaf_key,
                                    val,
                                    meta,
                                    meta.field(full_id),
                                    array_drafts,
                                    host.as_ref(),
                                    file_was_dirty,
                                    force_readonly,
                                    mutations,
                                    ui,
                                );
                                if fo.immediate_commit {
                                    out.immediate_commit = true;
                                }
                                if fo.refresh_ai_models {
                                    out.refresh_ai_models = true;
                                }
                                if fo.delete && !force_readonly {
                                    mutations.push(TomlMutation::RemovePath {
                                        path: full_id.to_owned(),
                                    });
                                    out.immediate_commit = true;
                                }
                            }
                        });
                    }
                });
        } else {
            pending = Some(kp);
        }
    }
    if let Some(prev) = pending.take() {
        flush_single(
            prev,
            &mut row_idx,
            &mut out,
            array_drafts,
            host,
            mutations,
            ui,
        );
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
    with_chrome_icons(ui, |ui| {
        ui.button("删除")
            .icon(IconName::Close)
            .icon_only()
            .small()
            .ghost()
            .aria_label(format_args!("删除字段 {full_id}"))
            .tooltip("删除此字段")
            .clicked()
    })
}

#[derive(Default)]
struct FieldRenderOut {
    immediate_commit: bool,
    delete: bool,
    refresh_ai_models: bool,
}

#[allow(clippy::too_many_arguments)]
fn show_generic_field(
    full_id: &str,
    key: &str,
    val: &Value,
    meta: &TomlMeta,
    field_meta: Option<&FieldMeta>,
    array_drafts: &mut HashMap<String, String>,
    host: Option<&TomlHostBridge<'_>>,
    file_was_dirty: bool,
    force_readonly: bool,
    mutations: &mut Vec<TomlMutation>,
    ui: &mut Ui<'_>,
) -> FieldRenderOut {
    let mut out = FieldRenderOut::default();
    if field_meta.is_some_and(|f| f.hidden) {
        return out;
    }
    let readonly = force_readonly || field_meta.is_some_and(|f| f.readonly);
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
    let mut field_changed = false;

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
                                mutations.push(TomlMutation::SetPath {
                                    path: full_id.to_owned(),
                                    value: Value::Boolean(cur),
                                    create_missing: false,
                                });
                                field_changed = true;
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
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::String(cur),
                                                create_missing: false,
                                            });
                                            field_changed = true;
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
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::String(picked),
                                            create_missing: false,
                                        });
                                        field_changed = true;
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
                                    let reveal_key = ("toml_secret_vis", hash_key(&full_id));
                                    let revealed = ui.local(reveal_key, || false);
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
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::String(cur),
                                                create_missing: false,
                                            });
                                            field_changed = true;
                                        }
                                        if (resp.submitted() || resp.lost_focus())
                                            && (field_changed || file_was_dirty)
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
                                        let pairs: Arc<Vec<(String, String)>> = if readonly {
                                            Arc::new(Vec::new())
                                        } else {
                                            let mut hasher =
                                                std::collections::hash_map::DefaultHasher::new();
                                            std::hash::Hash::hash(&models.len(), &mut hasher);
                                            for m in models {
                                                std::hash::Hash::hash(m.as_str(), &mut hasher);
                                            }
                                            let models_hash = hasher.finish();
                                            ui.local_mut(
                                                ("toml_ai_model_pairs", hash_key(&full_id)),
                                                CachedAiModelPairsSlot::default,
                                                |slot| {
                                                    let hit = slot.key.as_ref().is_some_and(
                                                        |(len, h, c)| {
                                                            *len == models.len()
                                                                && *h == models_hash
                                                                && c == &cur
                                                        },
                                                    );
                                                    if !hit {
                                                        let need_cur = !cur.trim().is_empty()
                                                            && !models.iter().any(|m| m == &cur);
                                                        let mut built = Vec::with_capacity(
                                                            models.len() + usize::from(need_cur),
                                                        );
                                                        if need_cur {
                                                            built.push((cur.clone(), cur.clone()));
                                                        }
                                                        for m in models {
                                                            built.push((m.clone(), m.clone()));
                                                        }
                                                        slot.pairs = Arc::new(built);
                                                        slot.key = Some((
                                                            models.len(),
                                                            models_hash,
                                                            cur.clone(),
                                                        ));
                                                    }
                                                    Arc::clone(&slot.pairs)
                                                },
                                            )
                                        };
                                        if pairs.is_empty() || readonly {
                                            let mut inp = ui
                                                .text_input(&mut cur)
                                                .mono()
                                                .small()
                                                .w_fill()
                                                .placeholder(
                                                    placeholder.unwrap_or("输入模型 ID…"),
                                                )
                                                .aria_label(format_args!("TOML {full_id}"));
                                            if readonly {
                                                inp = inp.read_only();
                                            }
                                            let resp = inp.response();
                                            if resp.changed() && !readonly {
                                                mutations.push(TomlMutation::SetPath {
                                                    path: full_id.to_owned(),
                                                    value: Value::String(cur),
                                                    create_missing: false,
                                                });
                                                field_changed = true;
                                            }
                                            if (resp.submitted() || resp.lost_focus())
                                                && (field_changed || file_was_dirty)
                                            {
                                                out.immediate_commit = true;
                                            }
                                        } else {
                                            let resp = ui
                                                .combobox(&mut cur, pairs.as_slice())
                                                .small()
                                                .w_fill()
                                                .placeholder(
                                                    placeholder.unwrap_or("选择或输入模型 ID…"),
                                                )
                                                .aria_label(format_args!("TOML {full_id}"))
                                                .response();
                                            if resp.changed() && !readonly {
                                                mutations.push(TomlMutation::SetPath {
                                                    path: full_id.to_owned(),
                                                    value: Value::String(cur),
                                                    create_missing: false,
                                                });
                                                field_changed = true;
                                                out.immediate_commit = true;
                                            }
                                        }
                                        if host.is_some() && !readonly {
                                            with_chrome_icons(ui, |ui| {
                                                if ui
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
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::String(cur),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    if resp.lost_focus() && (field_changed || file_was_dirty) {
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
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::String(cur),
                                                create_missing: false,
                                            });
                                            field_changed = true;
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
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::String(cur),
                                                create_missing: false,
                                            });
                                            field_changed = true;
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
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::String(cur),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    if (resp.submitted() || resp.lost_focus())
                                        && (field_changed || file_was_dirty)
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
                        let mut inp = ui
                            .text_input(&mut cur)
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label(format_args!("TOML {full_id}"));
                        if readonly {
                            inp = inp.read_only();
                        }
                        let resp = inp.response();
                        if resp.changed() && !readonly {
                            mutations.push(TomlMutation::SetPath {
                                path: full_id.to_owned(),
                                value: Value::String(cur),
                                create_missing: false,
                            });
                            field_changed = true;
                        }
                        if (resp.submitted() || resp.lost_focus())
                            && (field_changed || file_was_dirty)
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
                let canonical = n.to_string();
                let draft_key = ("toml_int_draft", hash_key(&full_id));
                let (mut cur, prev_err) = ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                    if d.last_canonical != canonical {
                        d.last_canonical = canonical.clone();
                        d.text = canonical.clone();
                        d.error = None;
                    }
                    (d.text.clone(), d.error.clone())
                });
                let range_hint = format_numeric_range(min_bound, max_bound, true);
                let mut sync_draft: Option<(String, String, Option<String>)> = None;
                let mut render_int_ctrl =
                    |ui: &mut Ui<'_>, sync_draft: &mut Option<(String, String, Option<String>)>| {
                        ui.row().w_fill().min_w(0).gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .aria_label(format_args!("TOML {full_id}"));
                            inp = if stacked { inp.w_fill() } else { inp.w(160) };
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            let resp = inp.response();
                            if resp.changed() && !readonly {
                                let trimmed = cur.trim();
                                if let Ok(parsed) = trimmed.parse::<i64>() {
                                    let min_ok = min_bound.is_none_or(|m| parsed >= m.ceil() as i64);
                                    let max_ok = max_bound.is_none_or(|m| parsed <= m.floor() as i64);
                                    if min_ok && max_ok {
                                        if parsed != *n {
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::Integer(parsed),
                                                create_missing: false,
                                            });
                                            field_changed = true;
                                        }
                                        *sync_draft = Some((parsed.to_string(), cur.clone(), None));
                                    } else {
                                        let err = range_hint
                                            .as_deref()
                                            .map(|r| format!("超出允许范围（{r}）"))
                                            .unwrap_or_else(|| "数值超出允许范围".to_owned());
                                        *sync_draft = Some((canonical.clone(), cur.clone(), Some(err)));
                                    }
                                } else {
                                    let err = if trimmed.is_empty() || trimmed == "-" {
                                        "请输入有效整数".to_owned()
                                    } else {
                                        "格式错误：请输入整数".to_owned()
                                    };
                                    *sync_draft = Some((canonical.clone(), cur.clone(), Some(err)));
                                }
                            }
                            if (resp.submitted() || resp.lost_focus()) && !readonly {
                                if let Ok(raw_parsed) = cur.trim().parse::<i64>() {
                                    let mut parsed = raw_parsed;
                                    if let Some(min_v) = min_bound {
                                        parsed = parsed.max(min_v.ceil() as i64);
                                    }
                                    if let Some(max_v) = max_bound {
                                        parsed = parsed.min(max_v.floor() as i64);
                                    }
                                    if parsed != *n {
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::Integer(parsed),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    let norm = parsed.to_string();
                                    let clamp_err = (parsed != raw_parsed).then(|| {
                                        range_hint
                                            .as_deref()
                                            .map(|r| format!("已自动限制到范围 {r}"))
                                            .unwrap_or_else(|| format!("已自动调整为 {norm}"))
                                    });
                                    *sync_draft = Some((norm.clone(), norm, clamp_err));
                                    if field_changed || file_was_dirty {
                                        out.immediate_commit = true;
                                    }
                                } else {
                                    *sync_draft = Some((
                                        canonical.clone(),
                                        canonical.clone(),
                                        Some(format!("输入无效，已恢复为 {canonical}")),
                                    ));
                                }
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
                    };
                ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                    if stacked {
                        show_field_label_block(full_id, key, meta, field_meta, ui);
                        render_int_ctrl(ui, &mut sync_draft);
                    } else {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(12)
                            .children(|ui| {
                                ui.row().w(180).overflow_hidden().children(|ui| {
                                    ui.text(key).mono().text_sm().truncate();
                                });
                                render_int_ctrl(ui, &mut sync_draft);
                            });
                    }
                    let danger = ui.theme().danger;
                    let shown_err = sync_draft
                        .as_ref()
                        .and_then(|(_, _, e)| e.as_deref())
                        .or(prev_err.as_deref());
                    if let Some(err) = shown_err {
                        ui.text(err).text_size(11.0).text_color(danger);
                    } else if let Some(rh) = range_hint.as_deref() {
                        ui.text(format_args!("范围: {rh}")).text_size(10.5).muted();
                    }
                });
                if let Some((canon, text, err)) = sync_draft {
                    ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                        d.last_canonical = canon;
                        d.text = text;
                        d.error = err;
                    });
                }
            }
            Value::Float(f) => {
                let canonical = f.to_string();
                let draft_key = ("toml_flt_draft", hash_key(&full_id));
                let (mut cur, prev_err) = ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                    if d.last_canonical != canonical {
                        d.last_canonical = canonical.clone();
                        d.text = canonical.clone();
                        d.error = None;
                    }
                    (d.text.clone(), d.error.clone())
                });
                let range_hint = format_numeric_range(min_bound, max_bound, false);
                let mut sync_draft: Option<(String, String, Option<String>)> = None;
                let mut render_flt_ctrl =
                    |ui: &mut Ui<'_>, sync_draft: &mut Option<(String, String, Option<String>)>| {
                        ui.row().w_fill().min_w(0).gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .aria_label(format_args!("TOML {full_id}"));
                            inp = if stacked { inp.w_fill() } else { inp.w(160) };
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            let resp = inp.response();
                            if resp.changed() && !readonly {
                                let trimmed = cur.trim();
                                let trailing_dot = trimmed.ends_with('.');
                                if !trailing_dot
                                    && let Ok(parsed) = trimmed.parse::<f64>()
                                    && parsed.is_finite()
                                {
                                    let min_ok = min_bound.is_none_or(|m| parsed >= m);
                                    let max_ok = max_bound.is_none_or(|m| parsed <= m);
                                    if min_ok && max_ok {
                                        if parsed != *f {
                                            mutations.push(TomlMutation::SetPath {
                                                path: full_id.to_owned(),
                                                value: Value::Float(parsed),
                                                create_missing: false,
                                            });
                                            field_changed = true;
                                        }
                                        *sync_draft = Some((parsed.to_string(), cur.clone(), None));
                                    } else {
                                        let err = range_hint
                                            .as_deref()
                                            .map(|r| format!("超出允许范围（{r}）"))
                                            .unwrap_or_else(|| "数值超出允许范围".to_owned());
                                        *sync_draft = Some((canonical.clone(), cur.clone(), Some(err)));
                                    }
                                } else if trailing_dot {
                                    *sync_draft = Some((canonical.clone(), cur.clone(), None));
                                } else {
                                    *sync_draft = Some((
                                        canonical.clone(),
                                        cur.clone(),
                                        Some("格式错误：请输入有效数字".to_owned()),
                                    ));
                                }
                            }
                            if (resp.submitted() || resp.lost_focus()) && !readonly {
                                if let Ok(raw_parsed) = cur.trim().parse::<f64>()
                                    && raw_parsed.is_finite()
                                {
                                    let mut parsed = raw_parsed;
                                    if let Some(min_v) = min_bound {
                                        parsed = parsed.max(min_v);
                                    }
                                    if let Some(max_v) = max_bound {
                                        parsed = parsed.min(max_v);
                                    }
                                    if parsed != *f {
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::Float(parsed),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    let norm = parsed.to_string();
                                    let clamp_err = ((parsed - raw_parsed).abs() > f64::EPSILON)
                                        .then(|| {
                                            range_hint
                                                .as_deref()
                                                .map(|r| format!("已自动限制到范围 {r}"))
                                                .unwrap_or_else(|| format!("已自动调整为 {norm}"))
                                        });
                                    *sync_draft = Some((norm.clone(), norm, clamp_err));
                                    if field_changed || file_was_dirty {
                                        out.immediate_commit = true;
                                    }
                                } else {
                                    *sync_draft = Some((
                                        canonical.clone(),
                                        canonical.clone(),
                                        Some(format!("输入无效，已恢复为 {canonical}")),
                                    ));
                                }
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
                    };
                ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                    if stacked {
                        show_field_label_block(full_id, key, meta, field_meta, ui);
                        render_flt_ctrl(ui, &mut sync_draft);
                    } else {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(12)
                            .children(|ui| {
                                ui.row().w(180).overflow_hidden().children(|ui| {
                                    ui.text(key).mono().text_sm().truncate();
                                });
                                render_flt_ctrl(ui, &mut sync_draft);
                            });
                    }
                    let danger = ui.theme().danger;
                    let shown_err = sync_draft
                        .as_ref()
                        .and_then(|(_, _, e)| e.as_deref())
                        .or(prev_err.as_deref());
                    if let Some(err) = shown_err {
                        ui.text(err).text_size(11.0).text_color(danger);
                    } else if let Some(rh) = range_hint.as_deref() {
                        ui.text(format_args!("范围: {rh}")).text_size(10.5).muted();
                    }
                });
                if let Some((canon, text, err)) = sync_draft {
                    ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                        d.last_canonical = canon;
                        d.text = text;
                        d.error = err;
                    });
                }
            }
            Value::Array(arr) => {
                let prefer_string = (!arr.is_empty()
                    && arr.iter().all(|v| matches!(v, Value::String(_))))
                    || (arr.is_empty()
                        && (meta.present
                            || field_meta
                                .and_then(|f| f.default.as_ref())
                                .is_some_and(|d| {
                                    matches!(d, Value::Array(v) if v.is_empty() || v.iter().all(|x| matches!(x, Value::String(_))))
                                })));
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
                    if let Some(next_arr) = show_string_array_editor_with_readonly(
                        full_id,
                        arr,
                        array_drafts,
                        placeholder.unwrap_or("输入新元素..."),
                        readonly,
                        prefer_string,
                        ui,
                    ) {
                        mutations.push(TomlMutation::SetPath {
                            path: full_id.to_owned(),
                            value: Value::Array(next_arr),
                            create_missing: false,
                        });
                        out.immediate_commit = true;
                    }
                });
            }
            Value::Datetime(dt) => {
                let canonical = dt.to_string();
                let draft_key = ("toml_dt_draft", hash_key(&full_id));
                let (mut cur, prev_err) = ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                    if d.last_canonical != canonical {
                        d.last_canonical = canonical.clone();
                        d.text = canonical.clone();
                        d.error = None;
                    }
                    (d.text.clone(), d.error.clone())
                });
                let mut sync_draft: Option<(String, String, Option<String>)> = None;
                let mut render_dt_ctrl =
                    |ui: &mut Ui<'_>, sync_draft: &mut Option<(String, String, Option<String>)>| {
                        ui.row().w_fill().min_w(0).gap(6).items_center().children(|ui| {
                            let mut inp = ui
                                .text_input(&mut cur)
                                .mono()
                                .small()
                                .aria_label(format_args!("TOML {full_id}"));
                            inp = if stacked { inp.w_fill() } else { inp.w(220) };
                            if let Some(ph) = placeholder {
                                inp = inp.placeholder(ph);
                            }
                            if readonly {
                                inp = inp.read_only();
                            }
                            let resp = inp.response();
                            if resp.changed() && !readonly {
                                if let Ok(parsed) = cur.trim().parse::<toml::value::Datetime>() {
                                    if parsed != *dt {
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::Datetime(parsed),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    *sync_draft = Some((parsed.to_string(), cur.clone(), None));
                                } else {
                                    *sync_draft = Some((
                                        canonical.clone(),
                                        cur.clone(),
                                        Some("日期时间格式无效（例如 2026-01-01T00:00:00Z）".to_owned()),
                                    ));
                                }
                            }
                            if (resp.submitted() || resp.lost_focus()) && !readonly {
                                if let Ok(parsed) = cur.trim().parse::<toml::value::Datetime>() {
                                    if parsed != *dt {
                                        mutations.push(TomlMutation::SetPath {
                                            path: full_id.to_owned(),
                                            value: Value::Datetime(parsed),
                                            create_missing: false,
                                        });
                                        field_changed = true;
                                    }
                                    let norm = parsed.to_string();
                                    *sync_draft = Some((norm.clone(), norm, None));
                                    if field_changed || file_was_dirty {
                                        out.immediate_commit = true;
                                    }
                                } else {
                                    *sync_draft = Some((
                                        canonical.clone(),
                                        canonical.clone(),
                                        Some(format!("格式无效，已恢复为 {canonical}")),
                                    ));
                                }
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
                    };
                ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                    if stacked {
                        show_field_label_block(full_id, key, meta, field_meta, ui);
                        render_dt_ctrl(ui, &mut sync_draft);
                    } else {
                        ui.row()
                            .w_fill()
                            .items_center()
                            .justify_between()
                            .gap(12)
                            .children(|ui| {
                                ui.row().w(180).overflow_hidden().children(|ui| {
                                    ui.text(key).mono().text_sm().truncate();
                                });
                                render_dt_ctrl(ui, &mut sync_draft);
                            });
                    }
                    let danger = ui.theme().danger;
                    let shown_err = sync_draft
                        .as_ref()
                        .and_then(|(_, _, e)| e.as_deref())
                        .or(prev_err.as_deref());
                    if let Some(err) = shown_err {
                        ui.text(err).text_size(11.0).text_color(danger);
                    }
                });
                if let Some((canon, text, err)) = sync_draft {
                    ui.local_mut(draft_key, ScalarDraftState::default, |d| {
                        d.last_canonical = canon;
                        d.text = text;
                        d.error = err;
                    });
                }
            }
            Value::Table(_) => {}
        }
    });

    if want_reset_field
        && !readonly
        && let Some(def) = field_meta.and_then(|f| f.default.as_ref())
    {
        mutations.push(TomlMutation::SetPath {
            path: full_id.to_owned(),
            value: def.clone(),
            create_missing: false,
        });
        out.immediate_commit = true;
    }

    out
}

fn show_string_array_editor_with_readonly(
    field_id: &str,
    arr: &[Value],
    drafts: &mut HashMap<String, String>,
    placeholder: &str,
    readonly: bool,
    prefer_string: bool,
    ui: &mut Ui<'_>,
) -> Option<Vec<Value>> {
    let t = ui.theme();
    let mut remove_idx: Option<usize> = None;
    let mut append_val: Option<Value> = None;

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
                    let dup_occ = arr[..idx]
                        .iter()
                        .filter(|prev| match prev {
                            Value::String(s) => s == &label,
                            other => other.to_string() == label,
                        })
                        .count();
                    ui.key((field_id, label.as_str(), dup_occ), |ui| {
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
                                if !readonly {
                                    with_chrome_icons(ui, |ui| {
                                        if ui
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
                    let trimmed = draft.trim();
                    let next_item = if prefer_string {
                        Value::String(trimmed.to_owned())
                    } else {
                        parse_scalar_guess(trimmed)
                    };
                    append_val = Some(next_item);
                    draft.clear();
                }
            });
        }
    });

    if remove_idx.is_some() || append_val.is_some() {
        let mut next = arr.to_vec();
        if let Some(idx) = remove_idx
            && idx < next.len()
        {
            next.remove(idx);
        }
        if let Some(v) = append_val {
            next.push(v);
        }
        Some(next)
    } else {
        None
    }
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
