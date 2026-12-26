//! Shared multi-level plugin context-menu tree builder and recursive `cpui::Ui::submenu` renderer.
//!
//! Enforces position-aware default folding:
//! - Dense host menus (`History`, `Proxy`, `File`, `Folder`, `Editor`) fold `Auto`/`PluginRoot`
//!   actions under a single top-level `插件 ▸` submenu so native menus stay uncluttered.
//! - Focused payload/debug menus (`Repeater`, `RepeaterResponse`, `ProxyRequest`,
//!   `HistoryRequest`, `HistoryResponse`) skip the `插件 ▸` wrapper for `Auto` actions so common
//!   debugging tools take one fewer hover.
//! - Within any plugin bucket, a lone action with no `group` renders directly as
//!   `"{plugin_name} · {title}"` instead of a redundant 1-item submenu.
//! - Per-plugin `Top` promotion is capped at 2 distinct top-level slots (counting shared `group`
//!   submenus as 1 slot), with overflow demoted cleanly back into the plugin's default container.

use std::collections::{BTreeSet, HashMap};

use cpui::{IconName, Ui};
use floatsuite_plugin::{ActionPlacement, ActionTarget, ResolvedPluginMenuAction};

/// Hard maximum submenu nesting depth (prevents deep plugin `group` chains from overflowing UI).
pub const MAX_SUBMENU_DEPTH: usize = 4;
/// Maximum number of distinct top-level menu slots a single plugin may occupy via `placement: "top"`.
pub const MAX_TOP_SLOTS_PER_PLUGIN: usize = 2;
/// Top-level wrapper label used for dense host menus and `ActionPlacement::PluginRoot`.
pub const PLUGIN_ROOT_MENU_LABEL: &str = "插件";

/// Concrete plugin action chosen by the user from a context menu or dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMenuInvocation {
    pub plugin_id: String,
    pub plugin_name: String,
    pub action_id: String,
    pub action_title: String,
}

/// Pure, testable node in a built plugin context-menu tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginMenuNode {
    Submenu {
        label: String,
        separator_before: bool,
        children: Vec<PluginMenuNode>,
    },
    Item {
        label: String,
        invocation: PluginMenuInvocation,
        danger: bool,
        disabled: bool,
        separator_before: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TopSlotKey {
    Group(String),
    Action(String),
}

#[derive(Debug, Clone)]
struct PlannedEntry {
    label: String,
    invocation: PluginMenuInvocation,
    order: i32,
    original_index: usize,
    danger: bool,
    disabled: bool,
    separator_before: bool,
}

#[derive(Debug, Default)]
struct TreeBuilderNode {
    submenus: Vec<TreeBuilderSubmenu>,
    items: Vec<PlannedEntry>,
}

#[derive(Debug)]
struct TreeBuilderSubmenu {
    label: String,
    min_order: i32,
    first_index: usize,
    inner: TreeBuilderNode,
}

impl TreeBuilderNode {
    fn insert(&mut self, path: &[String], entry: PlannedEntry, depth: usize) {
        if path.is_empty() || depth >= MAX_SUBMENU_DEPTH {
            self.items.push(entry);
            return;
        }
        let head = &path[0];
        let tail = &path[1..];
        let order = entry.order;
        let idx = entry.original_index;

        if let Some(existing) = self.submenus.iter_mut().find(|s| s.label == *head) {
            existing.min_order = existing.min_order.min(order);
            existing.inner.insert(tail, entry, depth + 1);
        } else {
            let mut sub = TreeBuilderSubmenu {
                label: head.clone(),
                min_order: order,
                first_index: idx,
                inner: TreeBuilderNode::default(),
            };
            sub.inner.insert(tail, entry, depth + 1);
            self.submenus.push(sub);
        }
    }

    fn into_nodes(self, depth: usize) -> (Vec<PluginMenuNode>, bool) {
        enum Kind {
            Sub(TreeBuilderSubmenu),
            Leaf(PlannedEntry),
        }

        let mut combined: Vec<(i32, usize, Kind)> =
            Vec::with_capacity(self.submenus.len() + self.items.len());
        for sub in self.submenus {
            combined.push((sub.min_order, sub.first_index, Kind::Sub(sub)));
        }
        for item in self.items {
            combined.push((item.order, item.original_index, Kind::Leaf(item)));
        }
        combined.sort_by_key(|(ord, idx, _)| (*ord, *idx));

        let mut out = Vec::with_capacity(combined.len());
        let mut first_leaf_sep = false;
        for (pos, (_, _, kind)) in combined.into_iter().enumerate() {
            match kind {
                Kind::Sub(sub) => {
                    let (children, child_first_leaf_sep) = sub.inner.into_nodes(depth + 1);
                    if !children.is_empty() {
                        out.push(PluginMenuNode::Submenu {
                            label: sub.label,
                            separator_before: pos > 0 && depth == 0 && child_first_leaf_sep,
                            children,
                        });
                    }
                }
                Kind::Leaf(item) => {
                    if pos == 0 {
                        first_leaf_sep = item.separator_before;
                    }
                    out.push(PluginMenuNode::Item {
                        label: item.label,
                        invocation: item.invocation,
                        danger: item.danger,
                        disabled: item.disabled,
                        separator_before: pos > 0 && item.separator_before,
                    });
                }
            }
        }
        (out, first_leaf_sep)
    }
}

/// Builds the sorted, depth-bounded plugin context-menu tree for `target`.
pub fn build_plugin_menu_tree(
    target: ActionTarget,
    actions: &[ResolvedPluginMenuAction],
    has_selection: bool,
) -> Vec<PluginMenuNode> {
    let supports_sel = target.supports_selection();
    let dense = target.is_dense_host_menu();

    // First pass: resolve effective placement per action, enforcing the per-plugin max-2 distinct
    // top-level slot quota, and count how many non-Top actions each plugin places into each bucket
    // (`in_root: bool`) so lone ungrouped actions flatten into `"{plugin_name} · {title}"`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EffectiveBucket {
        Top,
        PluginInRoot,
        PluginDirect,
    }

    let mut top_slots_by_plugin: HashMap<&str, BTreeSet<TopSlotKey>> = HashMap::new();
    let mut resolved_buckets: Vec<(usize, &ResolvedPluginMenuAction, EffectiveBucket)> = Vec::new();
    let mut bucket_counts: HashMap<(&str, bool), (usize, bool)> = HashMap::new();

    for (idx, act) in actions.iter().enumerate() {
        if act.requires_selection && !supports_sel {
            continue;
        }
        let default_bucket = if dense {
            EffectiveBucket::PluginInRoot
        } else {
            EffectiveBucket::PluginDirect
        };
        let bucket = match act.placement {
            ActionPlacement::Auto => default_bucket,
            ActionPlacement::PluginRoot => EffectiveBucket::PluginInRoot,
            ActionPlacement::Top => {
                let slot = match act.group.first() {
                    Some(seg) => TopSlotKey::Group(seg.clone()),
                    None => TopSlotKey::Action(act.action_id.clone()),
                };
                let slots = top_slots_by_plugin.entry(act.plugin_id.as_str()).or_default();
                if slots.contains(&slot) || slots.len() < MAX_TOP_SLOTS_PER_PLUGIN {
                    slots.insert(slot);
                    EffectiveBucket::Top
                } else {
                    default_bucket
                }
            }
        };

        if bucket != EffectiveBucket::Top {
            let in_root = bucket == EffectiveBucket::PluginInRoot;
            let entry = bucket_counts
                .entry((act.plugin_id.as_str(), in_root))
                .or_insert((0, false));
            entry.0 += 1;
            if !act.group.is_empty() {
                entry.1 = true;
            }
        }
        resolved_buckets.push((idx, act, bucket));
    }

    // Second pass: insert every action at its computed submenu path.
    let mut root = TreeBuilderNode::default();
    for (idx, act, bucket) in resolved_buckets {
        let disabled = act.requires_selection && !has_selection;
        let invocation = PluginMenuInvocation {
            plugin_id: act.plugin_id.clone(),
            plugin_name: act.plugin_name.clone(),
            action_id: act.action_id.clone(),
            action_title: act.title.clone(),
        };

        let (path, label) = match bucket {
            EffectiveBucket::Top => (act.group.clone(), act.title.clone()),
            EffectiveBucket::PluginInRoot | EffectiveBucket::PluginDirect => {
                let in_root = bucket == EffectiveBucket::PluginInRoot;
                let (count, has_group) = bucket_counts
                    .get(&(act.plugin_id.as_str(), in_root))
                    .copied()
                    .unwrap_or((1, !act.group.is_empty()));
                let mut path = Vec::new();
                if in_root {
                    path.push(PLUGIN_ROOT_MENU_LABEL.to_owned());
                }
                if count == 1 && !has_group {
                    let flat_label = format!("{} · {}", act.plugin_name, act.title);
                    (path, flat_label)
                } else {
                    path.push(act.plugin_name.clone());
                    path.extend(act.group.iter().cloned());
                    (path, act.title.clone())
                }
            }
        };

        let entry = PlannedEntry {
            label,
            invocation,
            order: act.order,
            original_index: idx,
            danger: act.danger,
            disabled,
            separator_before: act.separator_before,
        };
        root.insert(&path, entry, 0);
    }

    root.into_nodes(0).0
}

/// Extracts the currently selected UTF-8 slice from a `cpui` textarea/text_input response,
/// returning `None` when the selection is empty or unavailable.
pub fn textarea_selection_text(
    ui: &Ui<'_>,
    resp: &cpui::Response,
    text: &str,
) -> Option<String> {
    let sel = ui.text_selection(resp)?;
    let range = sel.range();
    if range.is_empty() || range.end > text.len() {
        return None;
    }
    if !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end) {
        return None;
    }
    let slice = &text[range];
    (!slice.is_empty()).then(|| slice.to_owned())
}

/// Renders plugin menu entries inside an active `ui.context_menu(...)` or `ui.dropdown_menu(...)`.
///
/// When `leading_separator` is `true` and at least one node is produced, emits a leading
/// `ui.menu_separator()` before the plugin entries.
pub fn show_plugin_menu_items(
    ui: &mut Ui<'_>,
    target: ActionTarget,
    actions: &[ResolvedPluginMenuAction],
    has_selection: bool,
    leading_separator: bool,
) -> Option<PluginMenuInvocation> {
    let nodes = build_plugin_menu_tree(target, actions, has_selection);
    if nodes.is_empty() {
        return None;
    }
    if leading_separator {
        ui.menu_separator();
    }
    let mut picked = None;
    render_menu_nodes(ui, &nodes, &mut picked);
    picked
}

fn render_menu_nodes(
    ui: &mut Ui<'_>,
    nodes: &[PluginMenuNode],
    picked: &mut Option<PluginMenuInvocation>,
) {
    for node in nodes {
        match node {
            PluginMenuNode::Submenu {
                label,
                separator_before,
                children,
            } => {
                if *separator_before {
                    ui.menu_separator();
                }
                ui.submenu(label.as_str())
                    .icon(IconName::Plug)
                    .children(|ui| {
                        render_menu_nodes(ui, children, picked);
                    });
            }
            PluginMenuNode::Item {
                label,
                invocation,
                danger,
                disabled,
                separator_before,
            } => {
                if *separator_before {
                    ui.menu_separator();
                }
                let mut item = ui
                    .menu_item(label.as_str())
                    .icon(IconName::Plug)
                    .disabled(*disabled);
                if *danger {
                    item = item.danger();
                }
                if item.clicked() {
                    *picked = Some(invocation.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(
        plugin_id: &str,
        plugin_name: &str,
        action_id: &str,
        title: &str,
    ) -> ResolvedPluginMenuAction {
        ResolvedPluginMenuAction {
            plugin_id: plugin_id.to_owned(),
            plugin_name: plugin_name.to_owned(),
            action_id: action_id.to_owned(),
            title: title.to_owned(),
            group: Vec::new(),
            placement: ActionPlacement::Auto,
            order: 100,
            danger: false,
            separator_before: false,
            requires_selection: false,
        }
    }

    #[test]
    fn dense_host_menu_folds_under_plugin_root_and_flattens_single_action_plugins() {
        let actions = vec![
            act("signer", "签名助手", "sign", "复制签名"),
            act("scanner", "扫描器", "a1", "解码 Base64"),
            act("scanner", "扫描器", "a2", "导出 Python"),
        ];
        let tree = build_plugin_menu_tree(ActionTarget::History, &actions, false);
        assert_eq!(tree.len(), 1);
        match &tree[0] {
            PluginMenuNode::Submenu { label, children, .. } => {
                assert_eq!(label, PLUGIN_ROOT_MENU_LABEL);
                assert_eq!(children.len(), 2);
                assert!(matches!(
                    &children[0],
                    PluginMenuNode::Item { label, .. } if label == "签名助手 · 复制签名"
                ));
                assert!(matches!(
                    &children[1],
                    PluginMenuNode::Submenu { label, children, .. }
                        if label == "扫描器" && children.len() == 2
                ));
            }
            other => panic!("expected top-level 插件 submenu, got {other:?}"),
        }
    }

    #[test]
    fn debug_pane_omits_plugin_root_wrapper_unless_forced_by_plugin_root() {
        let mut forced = act("p2", "强制收纳插件", "f1", "归档");
        forced.placement = ActionPlacement::PluginRoot;
        let actions = vec![
            act("signer", "签名助手", "s1", "重签请求"),
            act("signer", "签名助手", "s2", "复制签名"),
            forced,
        ];
        let tree = build_plugin_menu_tree(ActionTarget::Repeater, &actions, true);
        assert_eq!(tree.len(), 2);
        assert!(matches!(
            &tree[0],
            PluginMenuNode::Submenu { label, children, .. }
                if label == "签名助手" && children.len() == 2
        ));
        assert!(matches!(
            &tree[1],
            PluginMenuNode::Submenu { label, children, .. }
                if label == PLUGIN_ROOT_MENU_LABEL && children.len() == 1
        ));
    }

    #[test]
    fn top_quota_counts_distinct_slots_merges_shared_groups_and_demotes_overflow() {
        let mut g1 = act("p1", "工具箱", "b64d", "Base64 解码");
        g1.placement = ActionPlacement::Top;
        g1.group = vec!["编解码".to_owned()];
        let mut g2 = act("p1", "工具箱", "b64e", "Base64 编码");
        g2.placement = ActionPlacement::Top;
        g2.group = vec!["编解码".to_owned()];
        let mut g3 = act("p1", "工具箱", "urld", "URL 解码");
        g3.placement = ActionPlacement::Top;
        g3.group = vec!["编解码".to_owned()];

        // Second top slot from p1: ungrouped button
        let mut slot2 = act("p1", "工具箱", "quick", "一键复制");
        slot2.placement = ActionPlacement::Top;

        // Third distinct top slot from p1: must demote into `插件 ▸`!
        let mut overflow = act("p1", "工具箱", "spam", "溢出的第三个顶层项");
        overflow.placement = ActionPlacement::Top;

        // Another plugin sharing the same top-level group "编解码" merges into the same submenu.
        let mut other_plugin = act("p2", "另一插件", "hex", "Hex 解码");
        other_plugin.placement = ActionPlacement::Top;
        other_plugin.group = vec!["编解码".to_owned()];

        let tree = build_plugin_menu_tree(
            ActionTarget::History,
            &[g1, g2, g3, slot2, overflow, other_plugin],
            false,
        );

        // Top level should have: "编解码" (4 items merged), "一键复制", and "插件" (holding overflow).
        assert_eq!(tree.len(), 3);
        assert!(matches!(
            &tree[0],
            PluginMenuNode::Submenu { label, children, .. }
                if label == "编解码" && children.len() == 4
        ));
        assert!(matches!(
            &tree[1],
            PluginMenuNode::Item { label, .. } if label == "一键复制"
        ));
        assert!(matches!(
            &tree[2],
            PluginMenuNode::Submenu { label, children, .. }
                if label == PLUGIN_ROOT_MENU_LABEL && children.len() == 1
        ));
    }

    #[test]
    fn enforces_order_depth_cap_requires_selection_and_suppresses_leading_separator() {
        let mut a1 = act("p1", "深度插件", "id1", "后排");
        a1.order = 200;
        a1.separator_before = true;
        a1.group = vec!["G1".to_owned(), "G2".to_owned(), "G3".to_owned(), "G4".to_owned()];

        let mut a2 = act("p1", "深度插件", "id2", "前排");
        a2.order = 10;
        a2.separator_before = true;
        a2.requires_selection = true;

        // On Editor (supports selection) with has_selection = false -> a2 is disabled, first item has no leading separator
        let tree = build_plugin_menu_tree(ActionTarget::Editor, &[a1.clone(), a2.clone()], false);
        assert_eq!(tree.len(), 1);
        let PluginMenuNode::Submenu { children: root_kids, .. } = &tree[0] else {
            panic!("expected root submenu");
        };
        let PluginMenuNode::Submenu { children: plugin_kids, .. } = &root_kids[0] else {
            panic!("expected plugin submenu");
        };
        assert!(matches!(
            &plugin_kids[0],
            PluginMenuNode::Item {
                label,
                disabled: true,
                separator_before: false,
                ..
            } if label == "前排"
        ));

        // On non-selection target (File) -> a2 (requires_selection) is omitted completely
        let file_tree = build_plugin_menu_tree(ActionTarget::File, &[a1, a2], false);
        assert_eq!(file_tree.len(), 1);
        fn max_depth(nodes: &[PluginMenuNode]) -> usize {
            nodes
                .iter()
                .map(|n| match n {
                    PluginMenuNode::Item { .. } => 0,
                    PluginMenuNode::Submenu { children, .. } => 1 + max_depth(children),
                })
                .max()
                .unwrap_or(0)
        }
        assert!(max_depth(&file_tree) <= MAX_SUBMENU_DEPTH);
    }
}
