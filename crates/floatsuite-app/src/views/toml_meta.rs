//! Declarative `[meta]` + `[layout]` UI metadata parser for `.toml` visual form pages.
//!
//! Any `.toml` file can include top-level `[meta]` and/or `[layout]` tables to control its visual
//! page 100% WYSIWYG:
//! - `[meta]`: page identity & policy (`title`, `subtitle`, `description`, `badge`, `badge_tone`,
//!   `icon`, `notice`, `locked`, `auto_save`, `allow_add`, `allow_delete`, `show_keys`).
//! - `[layout]`: page layout & controls (`columns`, `max_width`, `general_title`,
//!   `general_description`, `order`, `[[layout.groups]]`, `[layout.sections.<path>]`,
//!   `[layout.fields.<path>]`).
//!
//! Inside `[[layout.groups]]`, items can explicitly declare:
//! - `{ field = "base_url" }`: render a bound TOML field using `[layout.fields.<path>]`
//! - `{ type = "presets", label = "快捷预设", target = "base_url", options = [...] }`: segmented preset bar
//! - `{ type = "action", id = "ai.test_connection", label = "测试连接并拉取模型", variant = "primary" }`: host action button
//! - `{ type = "slot", id = "proxy.ca_export" }`: host-provided interactive slot
//!
//! Collision safety: for arbitrary external `.toml` files, `[meta]` or `[layout]` is treated as
//! FloatSuite UI metadata only when every key inside it belongs to the FloatSuite schema.

use std::collections::HashMap;

use cpui::{IconName, Tone};
use toml::Value;

/// Top-level TOML table name carrying page identity & edit-policy metadata.
pub const TOML_META_KEY: &str = "meta";
/// Top-level TOML table name carrying page layout, groups, section, and field widget metadata.
pub const TOML_LAYOUT_KEY: &str = "layout";

const KNOWN_META_TOP_KEYS: &[&str] = &[
    "title",
    "subtitle",
    "description",
    "badge",
    "badge_tone",
    "icon",
    "notice",
    "locked",
    "auto_save",
    "allow_add",
    "allow_delete",
    "show_keys",
];

const KNOWN_LAYOUT_TOP_KEYS: &[&str] = &[
    "columns",
    "max_width",
    "general_title",
    "general_description",
    "order",
    "group_order",
    "groups",
    "sections",
    "fields",
];

const KNOWN_FIELD_META_KEYS: &[&str] = &[
    "label",
    "description",
    "placeholder",
    "widget",
    "options",
    "presets",
    "presets_label",
    "presets_custom",
    "unit",
    "min",
    "max",
    "rows",
    "mono",
    "span",
    "full_width",
    "readonly",
    "hidden",
    "locked",
    "required",
    "default",
    "allow_delete",
];

/// Semantic visual tone for badges and notice banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetaTone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

impl MetaTone {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "accent" | "primary" | "info" | "blue" => Self::Accent,
            "success" | "ok" | "green" => Self::Success,
            "warning" | "warn" | "amber" | "yellow" => Self::Warning,
            "danger" | "error" | "red" => Self::Danger,
            _ => Self::Neutral,
        }
    }

    pub fn to_cpui(self) -> Tone {
        match self {
            Self::Neutral => Tone::Neutral,
            Self::Accent => Tone::Accent,
            Self::Success => Tone::Success,
            Self::Warning => Tone::Warning,
            Self::Danger => Tone::Danger,
        }
    }
}

/// Optional notice / callout banner displayed above the form sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaNotice {
    pub title: Option<String>,
    pub text: String,
    pub tone: MetaTone,
}

/// Explicit UI widget override for a TOML field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldWidget {
    Text,
    Password,
    Textarea,
    Select,
    Segmented,
    Switch,
    /// Host-backed AI model combobox (falls back to plain text input when no host is attached).
    AiModel,
}

impl FieldWidget {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "input" => Some(Self::Text),
            "password" | "secret" => Some(Self::Password),
            "textarea" | "multiline" => Some(Self::Textarea),
            "select" | "dropdown" => Some(Self::Select),
            "segmented" | "radio" | "pills" => Some(Self::Segmented),
            "switch" | "toggle" | "checkbox" => Some(Self::Switch),
            "ai_model" | "model_combobox" => Some(Self::AiModel),
            _ => None,
        }
    }
}

/// Choice item for `select` / `segmented` / `presets` widgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
}

/// Visual button style for `{ type = "action", ... }` items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActionVariant {
    Primary,
    #[default]
    Outline,
    Ghost,
    Danger,
}

impl ActionVariant {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "primary" => Self::Primary,
            "ghost" => Self::Ghost,
            "danger" => Self::Danger,
            _ => Self::Outline,
        }
    }
}

/// One declarative item inside a `[[layout.groups]]` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutItem {
    /// Renders a bound TOML data field using its `[layout.fields.<path>]` metadata.
    Field(String),
    /// Renders an inline segmented preset picker that writes the chosen option into `target`.
    Presets {
        label: Option<String>,
        target: String,
        options: Vec<FieldOption>,
        custom_label: Option<String>,
    },
    /// Renders a host-provided interactive action button (e.g. `ai.test_connection`).
    Action {
        id: String,
        label: String,
        variant: ActionVariant,
        icon: Option<IconName>,
    },
    /// Renders a host-provided dynamic widget slot (e.g. `ai.model_info`, `proxy.ca_export`).
    Slot {
        id: String,
        label: Option<String>,
        description: Option<String>,
    },
}

/// Explicit visual group declared via `[[layout.groups]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutGroup {
    pub id: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub columns: Option<u32>,
    pub collapsible: bool,
    pub collapsed: bool,
    pub items: Vec<LayoutItem>,
}

/// Section-level layout metadata (`[layout.sections.<path>]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SectionMeta {
    pub title: Option<String>,
    pub description: Option<String>,
    pub columns: Option<u32>,
    pub hidden: bool,
    pub locked: bool,
    pub collapsible: bool,
    pub collapsed: bool,
    pub order: Vec<String>,
}

/// Field-level layout metadata (`[layout.fields.<path>]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FieldMeta {
    pub label: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub widget: Option<FieldWidget>,
    pub options: Vec<FieldOption>,
    /// Optional quick-preset pills displayed directly above the field input (e.g. AI provider presets).
    pub presets: Vec<FieldOption>,
    /// Optional caption above the preset pills (defaults to `"快捷预设"`).
    pub presets_label: Option<String>,
    /// Optional label for the custom/unmatched preset pill (defaults to `"自定义"`).
    pub presets_custom: Option<String>,
    pub unit: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub rows: Option<u32>,
    pub mono: Option<bool>,
    /// Forces full-row width in multi-column layouts (`full_width = true` or `span >= 2`).
    pub full_width: bool,
    pub readonly: bool,
    pub hidden: bool,
    /// When `true` (via `locked = true` or `required = true`), this field cannot be deleted
    /// even if page-level `allow_delete = true`.
    pub locked: bool,
    /// Optional default value used by per-field and page-level "Reset to Default" controls.
    pub default: Option<Value>,
    pub allow_delete: Option<bool>,
}

/// Parsed page metadata (`[meta]`) and layout metadata (`[layout]`) extracted from a TOML document.
#[derive(Debug, Clone, PartialEq)]
pub struct TomlMeta {
    /// Whether either a recognized `[meta]` or `[layout]` block was present.
    pub present: bool,
    /// Whether top-level `[meta]` was recognized as FloatSuite UI metadata.
    pub meta_is_ui: bool,
    /// Whether top-level `[layout]` was recognized as FloatSuite UI layout metadata.
    pub layout_is_ui: bool,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub description: Option<String>,
    pub badge: Option<String>,
    pub badge_tone: MetaTone,
    pub icon: Option<IconName>,
    pub notice: Option<MetaNotice>,
    pub columns: u32,
    pub max_width: Option<f32>,
    pub general_title: Option<String>,
    pub general_description: Option<String>,
    /// When `true`, locks the entire schema against deleting any field/section.
    pub locked: bool,
    /// When `true`, visual edits auto-save immediately (switches/presets on click, text inputs on submit/blur).
    pub auto_save: bool,
    /// Whether the inline "Add Key" card is shown (defaults to `false` when `[meta]`/`[layout]` exists, `true` otherwise).
    pub allow_add: bool,
    /// Whether per-field delete buttons are shown (defaults to `false` when `[meta]`/`[layout]` exists, `true` otherwise).
    pub allow_delete: bool,
    /// Whether raw TOML keys are appended beside custom labels (defaults to `false`).
    pub show_keys: bool,
    /// Preferred ordering of top-level fields and sections.
    pub order: Vec<String>,
    /// Explicit visual groups declared via `[[layout.groups]]`.
    pub groups: Vec<LayoutGroup>,
    pub sections: HashMap<String, SectionMeta>,
    pub fields: HashMap<String, FieldMeta>,
}

impl Default for TomlMeta {
    fn default() -> Self {
        Self {
            present: false,
            meta_is_ui: false,
            layout_is_ui: false,
            title: None,
            subtitle: None,
            description: None,
            badge: None,
            badge_tone: MetaTone::Neutral,
            icon: None,
            notice: None,
            columns: 1,
            max_width: None,
            general_title: None,
            general_description: None,
            locked: false,
            auto_save: false,
            allow_add: true,
            allow_delete: true,
            show_keys: false,
            order: Vec::new(),
            groups: Vec::new(),
            sections: HashMap::new(),
            fields: HashMap::new(),
        }
    }
}

/// Returns whether a top-level `[meta]` table contains exclusively recognized FloatSuite metadata keys.
pub fn is_ui_meta_table(tbl: &toml::Table) -> bool {
    !tbl.is_empty()
        && tbl
            .keys()
            .all(|k| KNOWN_META_TOP_KEYS.contains(&k.as_str()))
}

/// Returns whether a top-level `[layout]` table contains exclusively recognized FloatSuite layout keys.
pub fn is_ui_layout_table(tbl: &toml::Table) -> bool {
    !tbl.is_empty()
        && tbl
            .keys()
            .all(|k| KNOWN_LAYOUT_TOP_KEYS.contains(&k.as_str()))
}

impl TomlMeta {
    /// Extracts `[meta]` and `[layout]` from a parsed top-level TOML table. Returns
    /// `TomlMeta::default()` (preserving legacy generic behavior) when neither UI block is present.
    pub fn from_table(root: &toml::Table) -> Self {
        let meta_tbl = match root.get(TOML_META_KEY) {
            Some(Value::Table(tbl)) if is_ui_meta_table(tbl) => Some(tbl),
            _ => None,
        };
        let layout_tbl = match root.get(TOML_LAYOUT_KEY) {
            Some(Value::Table(tbl)) if is_ui_layout_table(tbl) => Some(tbl),
            _ => None,
        };

        if meta_tbl.is_none() && layout_tbl.is_none() {
            return Self::default();
        }

        let mut meta = Self {
            present: true,
            meta_is_ui: meta_tbl.is_some(),
            layout_is_ui: layout_tbl.is_some(),
            title: meta_tbl.and_then(|t| get_non_empty_str(t, "title")),
            subtitle: meta_tbl.and_then(|t| get_non_empty_str(t, "subtitle")),
            description: meta_tbl.and_then(|t| get_non_empty_str(t, "description")),
            badge: meta_tbl.and_then(|t| get_non_empty_str(t, "badge")),
            badge_tone: meta_tbl
                .and_then(|t| get_non_empty_str(t, "badge_tone"))
                .map(|s| MetaTone::parse(&s))
                .unwrap_or(MetaTone::Neutral),
            icon: meta_tbl
                .and_then(|t| get_non_empty_str(t, "icon"))
                .and_then(|s| parse_icon_name(&s)),
            notice: meta_tbl.and_then(|t| t.get("notice")).and_then(parse_notice),
            columns: layout_tbl
                .and_then(|t| t.get("columns"))
                .and_then(Value::as_integer)
                .map(|c| c.clamp(1, 2) as u32)
                .unwrap_or(1),
            max_width: layout_tbl
                .and_then(|t| parse_number(t.get("max_width")))
                .map(|w| (w as f32).clamp(480.0, 1200.0)),
            general_title: layout_tbl.and_then(|t| get_non_empty_str(t, "general_title")),
            general_description: layout_tbl
                .and_then(|t| get_non_empty_str(t, "general_description")),
            locked: meta_tbl
                .and_then(|t| t.get("locked"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            auto_save: meta_tbl
                .and_then(|t| t.get("auto_save"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            allow_add: meta_tbl
                .and_then(|t| t.get("allow_add"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            allow_delete: meta_tbl
                .and_then(|t| t.get("allow_delete"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            show_keys: meta_tbl
                .and_then(|t| t.get("show_keys"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            order: layout_tbl
                .map(|t| parse_string_list(t.get("order")))
                .unwrap_or_default(),
            groups: layout_tbl
                .map(|t| {
                    let g_order = parse_string_list(t.get("group_order"));
                    t.get("groups")
                        .map(|v| parse_layout_groups(v, &g_order))
                        .unwrap_or_default()
                })
                .unwrap_or_default(),
            sections: HashMap::new(),
            fields: HashMap::new(),
        };

        if let Some(lt) = layout_tbl {
            if let Some(Value::Table(sections_tbl)) = lt.get("sections") {
                parse_sections_recursive("", sections_tbl, &mut meta.sections);
            }
            if let Some(Value::Table(fields_tbl)) = lt.get("fields") {
                parse_fields_recursive("", fields_tbl, &mut meta.fields);
            }
        }

        meta
    }

    /// Returns whether top-level key `k` is a reserved UI metadata/layout block that should be
    /// hidden from the rendered data form.
    pub fn is_hidden_top_table(&self, key: &str) -> bool {
        (self.meta_is_ui && key == TOML_META_KEY) || (self.layout_is_ui && key == TOML_LAYOUT_KEY)
    }

    /// Effective container max width for the scrollable visual canvas.
    pub fn effective_max_width(&self) -> f32 {
        self.max_width
            .unwrap_or(if self.columns >= 2 { 860.0 } else { 680.0 })
    }

    pub fn section(&self, path: &str) -> Option<&SectionMeta> {
        self.sections.get(path)
    }

    pub fn field(&self, path: &str) -> Option<&FieldMeta> {
        self.fields.get(path)
    }

    /// Returns whether a field path is explicitly placed inside any `[[layout.groups]]`.
    pub fn is_field_in_groups(&self, path: &str) -> bool {
        self.groups.iter().any(|g| {
            g.items
                .iter()
                .any(|item| matches!(item, LayoutItem::Field(f) if f == path))
        })
    }

    /// Returns whether a section (or any of its ancestor sections, or the whole page) is locked.
    pub fn is_section_locked(&self, section_path: &str) -> bool {
        if self.locked {
            return true;
        }
        let mut prefix = String::new();
        for seg in section_path.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(seg);
            if self.section(&prefix).is_some_and(|s| s.locked) {
                return true;
            }
        }
        false
    }

    /// Returns whether a field is locked against deletion (either directly via `locked`/`required`,
    /// via a locked ancestor section, or via page-level `locked`).
    pub fn is_field_locked(&self, full_id: &str) -> bool {
        if self.locked || self.field(full_id).is_some_and(|f| f.locked) {
            return true;
        }
        if let Some((sec_path, _)) = full_id.rsplit_once('.') {
            return self.is_section_locked(sec_path);
        }
        false
    }

    /// Returns whether a field at `full_id` allows deletion.
    pub fn can_delete_field(&self, full_id: &str) -> bool {
        if self.is_field_locked(full_id) {
            return false;
        }
        self.field(full_id)
            .and_then(|f| f.allow_delete)
            .unwrap_or(self.allow_delete)
    }

    /// Returns whether any visible, editable field declares a `default` value.
    pub fn has_any_defaults(&self) -> bool {
        self.fields
            .values()
            .any(|f| !f.hidden && !f.readonly && f.default.is_some())
    }

    /// Returns whether any visible, editable field with a declared `default` currently differs
    /// from its default (or is missing while locked).
    pub fn has_non_default_values(&self, root: &toml::Table) -> bool {
        for (path, fmeta) in &self.fields {
            if fmeta.hidden || fmeta.readonly {
                continue;
            }
            let Some(def) = fmeta.default.as_ref() else {
                continue;
            };
            match get_value_by_path(root, path) {
                Some(cur) if cur != def => return true,
                None if self.is_field_locked(path) => return true,
                _ => {}
            }
        }
        false
    }

    /// Resets every visible, editable field with a declared `default` back to its default value
    /// (and restores missing locked fields that have defaults). Returns `true` if any value changed.
    pub fn reset_table_to_defaults(&self, root: &mut toml::Table) -> bool {
        let mut changed = false;
        for (path, fmeta) in &self.fields {
            if fmeta.hidden || fmeta.readonly {
                continue;
            }
            let Some(def) = fmeta.default.as_ref() else {
                continue;
            };
            let locked = self.is_field_locked(path);
            if set_value_by_path(root, path, def.clone(), locked) {
                changed = true;
            }
        }
        changed
    }
}

/// Looks up a value inside `root` by dot-separated key path (e.g. `"base_url"` or `"target.host"`).
pub fn get_value_by_path<'a>(root: &'a toml::Table, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut cur = root.get(first)?;
    for seg in parts {
        cur = cur.as_table()?.get(seg)?;
    }
    Some(cur)
}

/// Mutably looks up a value inside `root` by dot-separated key path.
pub fn get_value_by_path_mut<'a>(root: &'a mut toml::Table, path: &str) -> Option<&'a mut Value> {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.is_empty() {
        return None;
    }
    let mut cur_tbl = root;
    for &seg in &parts[..parts.len() - 1] {
        cur_tbl = cur_tbl.get_mut(seg)?.as_table_mut()?;
    }
    cur_tbl.get_mut(parts[parts.len() - 1])
}

/// Writes `val` at dot-separated `path` inside `root`, returning `true` if the value changed.
pub fn set_value_by_path(
    root: &mut toml::Table,
    path: &str,
    val: Value,
    create_if_missing: bool,
) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.is_empty() {
        return false;
    }
    let mut cur_tbl = root;
    for &seg in &parts[..parts.len() - 1] {
        if !cur_tbl.contains_key(seg) {
            if !create_if_missing {
                return false;
            }
            cur_tbl.insert(seg.to_owned(), Value::Table(toml::Table::new()));
        }
        match cur_tbl.get_mut(seg) {
            Some(Value::Table(next)) => cur_tbl = next,
            _ => return false,
        }
    }
    let leaf = parts[parts.len() - 1];
    match cur_tbl.get(leaf) {
        Some(existing) if existing == &val => false,
        Some(_) => {
            cur_tbl.insert(leaf.to_owned(), val);
            true
        }
        None if create_if_missing => {
            cur_tbl.insert(leaf.to_owned(), val);
            true
        }
        None => false,
    }
}

/// Removes a key at dot-separated `path` from `root`. Returns `true` if removed.
pub fn remove_value_by_path(root: &mut toml::Table, path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.is_empty() {
        return false;
    }
    let mut cur_tbl = root;
    for &seg in &parts[..parts.len() - 1] {
        match cur_tbl.get_mut(seg) {
            Some(Value::Table(next)) => cur_tbl = next,
            _ => return false,
        }
    }
    cur_tbl.remove(parts[parts.len() - 1]).is_some()
}

/// Orders `keys` according to `preferred_order`, appending any unlisted keys in their original order.
pub fn sort_keys_by_order(keys: Vec<String>, preferred_order: &[String]) -> Vec<String> {
    if preferred_order.is_empty() {
        return keys;
    }
    let mut ordered = Vec::with_capacity(keys.len());
    for wanted in preferred_order {
        if let Some(found) = keys.iter().find(|k| k.as_str() == wanted.as_str())
            && !ordered.iter().any(|existing| existing == found)
        {
            ordered.push(found.clone());
        }
    }
    for key in keys {
        if !ordered.iter().any(|existing| existing == &key) {
            ordered.push(key);
        }
    }
    ordered
}

fn get_non_empty_str(tbl: &toml::Table, key: &str) -> Option<String> {
    tbl.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = val else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_number(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Integer(n) => Some(*n as f64),
        Value::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn parse_notice(val: &Value) -> Option<MetaNotice> {
    match val {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(MetaNotice {
                    title: None,
                    text: trimmed.to_owned(),
                    tone: MetaTone::Accent,
                })
            }
        }
        Value::Table(tbl) => {
            let text = get_non_empty_str(tbl, "text")?;
            let title = get_non_empty_str(tbl, "title");
            let tone = get_non_empty_str(tbl, "tone")
                .map(|s| MetaTone::parse(&s))
                .unwrap_or(MetaTone::Accent);
            Some(MetaNotice { title, text, tone })
        }
        _ => None,
    }
}

fn parse_icon_name(raw: &str) -> Option<IconName> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "settings" | "gear" | "config" => Some(IconName::Settings),
        "message" | "chat" | "ai" => Some(IconName::MessageSquare),
        "plug" | "plugin" => Some(IconName::Plug),
        "shield" | "security" => Some(IconName::Shield),
        "shield-check" | "shield_check" => Some(IconName::ShieldCheck),
        "globe" | "browser" | "web" => Some(IconName::Globe),
        "zap" | "proxy" | "bolt" => Some(IconName::Zap),
        "database" | "db" => Some(IconName::Database),
        "code" | "script" => Some(IconName::FileCode),
        "file" | "toml" => Some(IconName::FileConfig),
        "terminal" | "shell" => Some(IconName::Terminal),
        "send" | "http" | "repeater" => Some(IconName::Send),
        "search" => Some(IconName::Search),
        "refresh" | "reload" => Some(IconName::Refresh),
        "info" => Some(IconName::Info),
        "modules" | "grid" => Some(IconName::Modules),
        "folder" => Some(IconName::Folder),
        "history" => Some(IconName::History),
        _ => None,
    }
}

fn parse_layout_groups(val: &Value, group_order: &[String]) -> Vec<LayoutGroup> {
    match val {
        Value::Array(groups_arr) => {
            let mut out = Vec::with_capacity(groups_arr.len());
            for (idx, entry) in groups_arr.iter().enumerate() {
                let Value::Table(tbl) = entry else {
                    continue;
                };
                let id = get_non_empty_str(tbl, "id").unwrap_or_else(|| format!("group_{idx}"));
                out.push(parse_one_group(id, tbl));
            }
            out
        }
        Value::Table(groups_map) => {
            let raw_keys: Vec<String> = groups_map
                .iter()
                .filter(|(_, v)| matches!(v, Value::Table(_)))
                .map(|(k, _)| k.clone())
                .collect();
            let ordered_keys = sort_keys_by_order(raw_keys, group_order);
            let mut out = Vec::with_capacity(ordered_keys.len());
            for id in ordered_keys {
                if let Some(Value::Table(tbl)) = groups_map.get(&id) {
                    out.push(parse_one_group(id, tbl));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn parse_one_group(id: String, tbl: &toml::Table) -> LayoutGroup {
    let items = tbl
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_layout_item).collect())
        .unwrap_or_default();
    LayoutGroup {
        id,
        title: get_non_empty_str(tbl, "title"),
        description: get_non_empty_str(tbl, "description"),
        columns: tbl
            .get("columns")
            .and_then(Value::as_integer)
            .map(|c| c.clamp(1, 2) as u32),
        collapsible: tbl
            .get("collapsible")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        collapsed: tbl
            .get("collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        items,
    }
}

fn parse_layout_item(val: &Value) -> Option<LayoutItem> {
    match val {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(rest) = trimmed.strip_prefix("@action:") {
                let mut parts = rest.split('|').map(str::trim);
                let id = parts.next()?.to_owned();
                if id.is_empty() {
                    return None;
                }
                let label = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| id.clone());
                let variant = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(ActionVariant::parse)
                    .unwrap_or_default();
                let icon = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .and_then(parse_icon_name);
                return Some(LayoutItem::Action {
                    id,
                    label,
                    variant,
                    icon,
                });
            }
            if let Some(rest) = trimmed.strip_prefix("@slot:") {
                let mut parts = rest.split('|').map(str::trim);
                let id = parts.next()?.to_owned();
                if id.is_empty() {
                    return None;
                }
                let label = parts.next().filter(|s| !s.is_empty()).map(str::to_owned);
                let description = parts.next().filter(|s| !s.is_empty()).map(str::to_owned);
                return Some(LayoutItem::Slot {
                    id,
                    label,
                    description,
                });
            }
            Some(LayoutItem::Field(trimmed.to_owned()))
        }
        Value::Table(tbl) => {
            if let Some(field) = get_non_empty_str(tbl, "field") {
                return Some(LayoutItem::Field(field));
            }
            let kind = get_non_empty_str(tbl, "type")?.to_ascii_lowercase();
            match kind.as_str() {
                "field" => get_non_empty_str(tbl, "name")
                    .or_else(|| get_non_empty_str(tbl, "target"))
                    .map(LayoutItem::Field),
                "presets" | "preset" => {
                    let target = get_non_empty_str(tbl, "target")?;
                    let options = tbl
                        .get("options")
                        .map(parse_field_options)
                        .unwrap_or_default();
                    if options.is_empty() {
                        return None;
                    }
                    Some(LayoutItem::Presets {
                        label: get_non_empty_str(tbl, "label"),
                        target,
                        options,
                        custom_label: get_non_empty_str(tbl, "custom_label"),
                    })
                }
                "action" | "button" => {
                    let id = get_non_empty_str(tbl, "id")?;
                    let label = get_non_empty_str(tbl, "label").unwrap_or_else(|| id.clone());
                    let variant = get_non_empty_str(tbl, "variant")
                        .map(|v| ActionVariant::parse(&v))
                        .unwrap_or_default();
                    let icon = get_non_empty_str(tbl, "icon").and_then(|s| parse_icon_name(&s));
                    Some(LayoutItem::Action {
                        id,
                        label,
                        variant,
                        icon,
                    })
                }
                "slot" => {
                    let id = get_non_empty_str(tbl, "id")?;
                    Some(LayoutItem::Slot {
                        id,
                        label: get_non_empty_str(tbl, "label"),
                        description: get_non_empty_str(tbl, "description"),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse_sections_recursive(
    prefix: &str,
    tbl: &toml::Table,
    out: &mut HashMap<String, SectionMeta>,
) {
    for (k, v) in tbl {
        let Value::Table(sub) = v else {
            continue;
        };
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        let has_section_attrs = sub.contains_key("title")
            || sub.contains_key("description")
            || sub.contains_key("columns")
            || sub.contains_key("hidden")
            || sub.contains_key("locked")
            || sub.contains_key("collapsible")
            || sub.contains_key("collapsed")
            || sub.contains_key("order");
        if has_section_attrs {
            out.insert(
                path.clone(),
                SectionMeta {
                    title: get_non_empty_str(sub, "title"),
                    description: get_non_empty_str(sub, "description"),
                    columns: sub
                        .get("columns")
                        .and_then(Value::as_integer)
                        .map(|c| c.clamp(1, 2) as u32),
                    hidden: sub.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                    locked: sub.get("locked").and_then(Value::as_bool).unwrap_or(false),
                    collapsible: sub
                        .get("collapsible")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    collapsed: sub
                        .get("collapsed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    order: parse_string_list(sub.get("order")),
                },
            );
        }
        parse_sections_recursive(&path, sub, out);
    }
}

fn parse_fields_recursive(
    prefix: &str,
    tbl: &toml::Table,
    out: &mut HashMap<String, FieldMeta>,
) {
    for (k, v) in tbl {
        let Value::Table(sub) = v else {
            continue;
        };
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        let has_field_attrs = KNOWN_FIELD_META_KEYS
            .iter()
            .any(|attr| sub.contains_key(*attr));
        if has_field_attrs {
            out.insert(path.clone(), parse_field_meta(sub));
        }
        let mut nested_only = toml::Table::new();
        for (child_k, child_v) in sub {
            if matches!(child_v, Value::Table(_)) && !KNOWN_FIELD_META_KEYS.contains(&child_k.as_str())
            {
                nested_only.insert(child_k.clone(), child_v.clone());
            }
        }
        if !nested_only.is_empty() {
            parse_fields_recursive(&path, &nested_only, out);
        }
    }
}

fn parse_field_meta(tbl: &toml::Table) -> FieldMeta {
    let locked = tbl.get("locked").and_then(Value::as_bool).unwrap_or(false)
        || tbl
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let full_width = tbl
        .get("full_width")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || tbl
            .get("span")
            .and_then(Value::as_integer)
            .is_some_and(|s| s >= 2);
    FieldMeta {
        label: get_non_empty_str(tbl, "label"),
        description: get_non_empty_str(tbl, "description"),
        placeholder: get_non_empty_str(tbl, "placeholder"),
        widget: get_non_empty_str(tbl, "widget").and_then(|s| FieldWidget::parse(&s)),
        options: tbl
            .get("options")
            .map(parse_field_options)
            .unwrap_or_default(),
        presets: tbl
            .get("presets")
            .map(parse_field_options)
            .unwrap_or_default(),
        presets_label: get_non_empty_str(tbl, "presets_label"),
        presets_custom: get_non_empty_str(tbl, "presets_custom"),
        unit: get_non_empty_str(tbl, "unit"),
        min: parse_number(tbl.get("min")),
        max: parse_number(tbl.get("max")),
        rows: tbl
            .get("rows")
            .and_then(Value::as_integer)
            .and_then(|r| u32::try_from(r).ok())
            .filter(|r| *r > 0),
        mono: tbl.get("mono").and_then(Value::as_bool),
        full_width,
        readonly: tbl.get("readonly").and_then(Value::as_bool).unwrap_or(false),
        hidden: tbl.get("hidden").and_then(Value::as_bool).unwrap_or(false),
        locked,
        default: tbl.get("default").cloned(),
        allow_delete: tbl.get("allow_delete").and_then(Value::as_bool),
    }
}

fn parse_field_options(val: &Value) -> Vec<FieldOption> {
    let Value::Array(items) = val else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::String(s) => {
                if let Some((lbl, val)) = s.split_once('|') {
                    let label = lbl.trim();
                    let value = val.trim();
                    out.push(FieldOption {
                        value: value.to_owned(),
                        label: if label.is_empty() {
                            value.to_owned()
                        } else {
                            label.to_owned()
                        },
                    });
                } else {
                    out.push(FieldOption {
                        value: s.clone(),
                        label: s.clone(),
                    });
                }
            }
            Value::Table(tbl) => {
                if let Some(v) = tbl.get("value").and_then(Value::as_str) {
                    let label = tbl
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(v)
                        .to_owned();
                    out.push(FieldOption {
                        value: v.to_owned(),
                        label,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_meta_preserves_legacy_defaults() {
        let tbl: toml::Table = toml::from_str("timeout = 30\n").expect("parse toml");
        let meta = TomlMeta::from_table(&tbl);
        assert!(!meta.present);
        assert!(!meta.meta_is_ui);
        assert!(!meta.layout_is_ui);
        assert!(meta.allow_add);
        assert!(meta.allow_delete);
        assert!(!meta.auto_save);
        assert_eq!(meta.columns, 1);
    }

    #[test]
    fn external_business_meta_table_is_not_hijacked_as_ui_meta() {
        let doc = r#"
[meta]
author = "alice"
title = "Blog Post"

[layout]
engine = "handlebars"
"#;
        let tbl: toml::Table = toml::from_str(doc).expect("parse toml");
        let meta = TomlMeta::from_table(&tbl);
        assert!(!meta.present);
        assert!(!meta.is_hidden_top_table("meta"));
        assert!(!meta.is_hidden_top_table("layout"));
    }

    #[test]
    fn parses_meta_and_layout_including_groups_presets_actions_and_slots() {
        let doc = r#"
base_url = "https://api.openai.com/v1"
api_key = ""
model = "gpt-4.1-mini"

[meta]
title = "AI 助手"
icon = "message"
auto_save = false
locked = true

[layout]
columns = 1

[[layout.groups]]
id = "connection"
title = "服务商与连接"
items = [
  { type = "presets", label = "快捷预设", target = "base_url", custom_label = "自定义", options = [
    { label = "OpenAI", value = "https://api.openai.com/v1" },
    { label = "DeepSeek", value = "https://api.deepseek.com/v1" },
  ] },
  { field = "base_url" },
  { field = "api_key" },
  { type = "action", id = "ai.test_connection", label = "测试连接并拉取模型", variant = "primary", icon = "refresh" },
  { type = "slot", id = "ai.connection_status" },
]

[[layout.groups]]
id = "advanced"
title = "高级选项"
collapsible = true
collapsed = true
items = ["model"]
"#;
        let tbl: toml::Table = toml::from_str(doc).expect("parse toml");
        let meta = TomlMeta::from_table(&tbl);

        assert!(meta.present);
        assert_eq!(meta.icon, Some(IconName::MessageSquare));
        assert!(meta.locked);
        assert!(!meta.auto_save);
        assert_eq!(meta.groups.len(), 2);
        assert_eq!(meta.groups[0].id, "connection");
        assert_eq!(meta.groups[0].items.len(), 5);
        assert!(matches!(
            &meta.groups[0].items[0],
            LayoutItem::Presets { target, options, custom_label, .. }
                if target == "base_url" && options.len() == 2 && custom_label.as_deref() == Some("自定义")
        ));
        assert!(matches!(
            &meta.groups[0].items[3],
            LayoutItem::Action { id, variant: ActionVariant::Primary, icon: Some(IconName::Refresh), .. }
                if id == "ai.test_connection"
        ));
        assert!(matches!(
            &meta.groups[0].items[4],
            LayoutItem::Slot { id, .. } if id == "ai.connection_status"
        ));
        assert!(meta.is_field_in_groups("base_url"));
        assert!(meta.is_field_in_groups("model"));
        assert!(meta.groups[1].collapsible && meta.groups[1].collapsed);
    }

    #[test]
    fn parses_meta_and_layout_including_columns_dotted_and_nested_paths() {
        let doc = r#"
enabled = true
api_key = "secret"
mode = "active"
timeout_ms = 5000

[target]
scope = ["*.example.com"]
retries = 3

[target.auth]
token = "abc"

[meta]
title = "Shiro 探测配置"
subtitle = "自定义插件参数"
description = "控制主动探针与白名单范围"
badge = "v1.2"
badge_tone = "success"
icon = "shield"

[meta.notice]
title = "注意"
text = "开启主动探测会向目标发送附加 Cookie"
tone = "warning"

[layout]
columns = 2
max_width = 900
general_title = "基础选项"
order = ["mode", "enabled", "target"]

[layout.sections.target]
title = "目标范围"
description = "限制发包范围"
columns = 2
collapsible = true
collapsed = false
order = ["retries", "scope"]

[layout.sections.target.auth]
title = "认证信息"
hidden = true

[layout.fields.api_key]
label = "告警密钥"
widget = "password"
placeholder = "sk-..."
span = 2

[layout.fields.mode]
label = "探测模式"
widget = "segmented"
options = [
  { value = "passive", label = "仅被动" },
  { value = "active", label = "主动探测" },
]

[layout.fields.timeout_ms]
label = "请求超时"
unit = "ms"
min = 100
max = 60000

[layout.fields."target.scope"]
label = "域名白名单"
placeholder = "输入域名..."

[layout.fields.target.retries]
label = "最大重试"
readonly = true
"#;
        let tbl: toml::Table = toml::from_str(doc).expect("parse toml");
        let meta = TomlMeta::from_table(&tbl);

        assert!(meta.present);
        assert!(meta.is_hidden_top_table("meta"));
        assert!(meta.is_hidden_top_table("layout"));
        assert_eq!(meta.title.as_deref(), Some("Shiro 探测配置"));
        assert_eq!(meta.columns, 2);
        assert_eq!(meta.effective_max_width(), 900.0);
        assert!(meta.field("api_key").expect("api_key").full_width);
        assert_eq!(
            meta.field("target.scope")
                .expect("dotted target.scope")
                .label
                .as_deref(),
            Some("域名白名单")
        );
        assert!(meta.field("target.retries").expect("nested").readonly);
    }

    #[test]
    fn sort_keys_by_order_prioritizes_listed_keys_and_preserves_rest() {
        let input = vec![
            "alpha".to_owned(),
            "beta".to_owned(),
            "gamma".to_owned(),
            "delta".to_owned(),
        ];
        let order = vec!["gamma".to_owned(), "alpha".to_owned(), "missing".to_owned()];
        assert_eq!(
            sort_keys_by_order(input, &order),
            vec!["gamma", "alpha", "beta", "delta"]
        );
    }

    #[test]
    fn locked_fields_and_sections_block_deletion_and_defaults_reset_cleanly() {
        let doc = r#"
timeout = 9999
extra = "removable"

[net]
host = "0.0.0.0"

[meta]
allow_delete = true

[layout.sections.net]
locked = true

[layout.fields.timeout]
locked = true
default = 5000

[layout.fields.extra]
default = "initial"

[layout.fields.missing_required]
required = true
default = "restored"

[layout.fields."net.host"]
default = "127.0.0.1"
"#;
        let mut tbl: toml::Table = toml::from_str(doc).expect("parse toml");
        let meta = TomlMeta::from_table(&tbl);

        assert!(meta.is_field_locked("timeout"));
        assert!(!meta.can_delete_field("timeout"));
        assert!(meta.is_field_locked("net.host"));
        assert!(!meta.can_delete_field("net.host"));
        assert!(meta.is_field_locked("missing_required"));
        assert!(meta.can_delete_field("extra"));

        assert!(meta.has_any_defaults());
        assert!(meta.has_non_default_values(&tbl));
        assert!(meta.reset_table_to_defaults(&mut tbl));
        assert_eq!(tbl.get("timeout").and_then(Value::as_integer), Some(5000));
        assert_eq!(tbl.get("extra").and_then(Value::as_str), Some("initial"));
        assert_eq!(
            tbl.get("missing_required").and_then(Value::as_str),
            Some("restored")
        );
        assert_eq!(
            tbl.get("net")
                .and_then(Value::as_table)
                .and_then(|t| t.get("host"))
                .and_then(Value::as_str),
            Some("127.0.0.1")
        );
        assert!(!meta.has_non_default_values(&tbl));
    }
}
