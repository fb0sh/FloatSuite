//! Pure declarative Winc Render host for `.plugin/` bundle tabs (`TabKind::Plugin`).
//!
//! Clicking a `.plugin/` directory in the sidebar opens this Render view directly; expanding its
//! chevron and clicking `index.js` or bundled resources opens them in the standard code editor.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use cpui::{Color, IconName, Scrollbar, Side, Tone, Ui};
use floatsuite_plugin::{
    ActionTarget, MAX_PLUGIN_TABLE_ROWS, MAX_PLUGIN_UI_MENU_DEPTH, PluginInfo, PluginLogLevel,
    PluginOrigin, PluginStatus, PluginTaskStatus, PluginTaskSummary, PluginUiBoxDirection,
    PluginUiButtonVariant, PluginUiHttpMode, PluginUiItemContext, PluginUiJustify,
    PluginUiMenuItem, PluginUiNode, PluginUiPage, PluginUiPageLayout, PluginUiSplitDirection,
    PluginUiTone, ResolvedPluginMenuAction,
};

use crate::state::{
    FloatSuiteApp, PluginPageState, build_curl_from_request_ref, flatten_json_headers,
    url_from_request_ref,
};
use crate::views::markdown::{MarkdownAction, show_markdown};
use crate::views::plugin_menu::show_plugin_menu_items;
use crate::views::syntax::{HighlightSpan, SyntaxLang, highlight_line, token_style};
use crate::views::{show_quiet_empty, with_chrome_icons};

const NODE_HASH_ROOT_SEED: u64 = 0x517c_c1b7_2722_0a95;
const TAG_ROOT: u64 = 1;
const TAG_COL: u64 = 2;
const TAG_ROW: u64 = 3;
const TAG_GRID: u64 = 4;
const TAG_CARD: u64 = 5;
const TAG_SPLIT_FIRST: u64 = 6;
const TAG_SPLIT_SECOND: u64 = 7;
const TAG_TABS: u64 = 8;
const TAG_SCROLL: u64 = 9;
const TAG_BOX_COL: u64 = 10;
const TAG_BOX_ROW: u64 = 11;
const TAG_COLLAPSE: u64 = 12;

/// Non-zero SplitMix64 path mixer ensuring unnamed `Split`, `HttpView`, and `Table` nodes
/// never collide across nesting depths, sibling positions, or container kinds.
pub(crate) fn mix_node_hash(seed: u64, tag: u64, index: usize) -> u64 {
    let mut x = seed
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ tag.wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ (index as u64).wrapping_add(1);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    let out = x ^ (x >> 31);
    if out == 0 { 1 } else { out }
}

fn fnv1a_str_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[derive(Debug, Default)]
struct CachedHighlightedCode {
    key: Option<(u64, usize, u64, SyntaxLang)>,
    line_spans: Arc<Vec<Vec<HighlightSpan>>>,
}

#[derive(Debug, Default)]
struct CachedHttpPretty {
    key: (usize, u64),
    pretty: Option<Arc<String>>,
}

enum PluginPageAction {
    ToggleEnabled(String),
    EnableGlobalBundle(std::path::PathBuf),
    DisableGlobalBundle(String),
    TrustWorkspace,
    Refresh(String),
    ClearState(String),
    ClearLogs(String),
    OpenSource,
    FixWithAi(String),
    DispatchEvent {
        plugin_id: String,
        event_id: String,
        payload: serde_json::Value,
    },
    CancelTask {
        plugin_id: String,
        task_id: String,
    },
    ClearFinishedTasks(String),
    CopyText(String),
    OpenLink(String),
    SavePlugin {
        file_name: String,
        source: String,
    },
    SendContextToRepeater(PluginUiItemContext),
    SendContextToAi(PluginUiItemContext),
    SendContextToTerminal(PluginUiItemContext),
    FilterHistoryByContext(PluginUiItemContext),
    CopyContextCurl(PluginUiItemContext),
    InvokeOtherPluginAction {
        target: ActionTarget,
        plugin_id: String,
        plugin_name: String,
        action_id: String,
        action_title: String,
        context: PluginUiItemContext,
    },
}

fn tone_to_cpui(tone: PluginUiTone) -> Tone {
    match tone {
        PluginUiTone::Default | PluginUiTone::Neutral => Tone::Neutral,
        PluginUiTone::Accent | PluginUiTone::Info => Tone::Accent,
        PluginUiTone::Success => Tone::Success,
        PluginUiTone::Warning => Tone::Warning,
        PluginUiTone::Danger => Tone::Danger,
    }
}

fn tone_color(tone: PluginUiTone, ui: &Ui<'_>) -> Color {
    let t = ui.theme();
    match tone {
        PluginUiTone::Default => t.foreground,
        PluginUiTone::Neutral => t.muted_foreground,
        PluginUiTone::Accent | PluginUiTone::Info => t.accent,
        PluginUiTone::Success => t.success,
        PluginUiTone::Warning => t.warning,
        PluginUiTone::Danger => t.danger,
    }
}

fn syntax_lang_from_str(lang: Option<&str>) -> SyntaxLang {
    match lang
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "js" | "javascript" | "ts" | "typescript" | "plugin" => SyntaxLang::JavaScript,
        "json" | "jsonc" => SyntaxLang::Json,
        "toml" => SyntaxLang::Toml,
        "rs" | "rust" => SyntaxLang::Rust,
        "py" | "python" => SyntaxLang::Python,
        "yml" | "yaml" => SyntaxLang::Yaml,
        "sh" | "bash" | "zsh" | "shell" => SyntaxLang::Shell,
        "md" | "markdown" => SyntaxLang::Markdown,
        "http" => SyntaxLang::Http,
        _ => SyntaxLang::Plain,
    }
}

/// Renders a `.plugin/` bundle tab (`TabKind::Plugin`) directly in pure Render mode.
pub fn show_plugin_bundle_tab(
    app: &mut FloatSuiteApp,
    plugin_tab_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();

    let (bundle_dir, entry_path) = match app.plugin_tabs.get(&plugin_tab_id) {
        Some(pt) => (pt.bundle_dir.clone(), pt.entry_path.clone()),
        None => return,
    };

    app.ensure_active_plugin_page_fresh();

    let is_global_bundle = bundle_dir.parent() == Some(app.global_dir.plugins_dir().as_path());
    let has_workspace = app.workspace.is_some();
    let workspace_trusted = app.workspace_trusted;
    let global_linked_ws_bundle = if is_global_bundle
        && app.is_global_plugin_enabled_in_workspace(&bundle_dir)
    {
        app.workspace.as_ref().and_then(|ws| {
            bundle_dir
                .file_name()
                .map(|name| ws.plugins_dir().join(name))
        })
    } else {
        None
    };
    let plugin_info = app
        .plugin_info_for_path(&bundle_dir)
        .or_else(|| {
            global_linked_ws_bundle
                .as_deref()
                .and_then(|p| app.plugin_info_for_path(p))
        })
        .cloned();
    let plugin_id = plugin_info.as_ref().map(|p| p.manifest.id.clone());

    // `ensure_active_plugin_page_fresh()` only checks the tab's raw `bundle_dir`, which for a
    // symlinked global plugin tab (`~/.floatsuite/plugins/<name>.plugin`) misses the loaded
    // workspace symlink entry. Trigger the same non-blocking freshness check here so global
    // symlinked plugin tabs never hang on the initial spinner and stay synced with state updates.
    if global_linked_ws_bundle.is_some()
        && let Some(p) = plugin_info.as_ref()
        && p.has_render_hook
        && matches!(p.status, PluginStatus::Loaded)
    {
        let reload_gen = app.plugins.last_reload_id;
        let live_rev = app
            .backend
            .plugin_manager()
            .plugin_state_revision(&p.manifest.id);
        let needs_render = match app.plugin_pages.get(&p.manifest.id) {
            None => true,
            Some(st) => {
                !st.loading
                    && (st.page.is_none() && st.error.is_none()
                        || st.rendered_reload_gen != reload_gen
                        || st.rendered_state_rev != live_rev
                        || st.rendered_state_rev != st.latest_state_rev)
            }
        };
        if needs_render {
            app.request_plugin_page_render(&p.manifest.id);
        }
    }

    let mut page_action: Option<PluginPageAction> = None;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Slim Winc plugin header strip (status + enable switch + refresh + clear state)
        ui.row()
            .w_fill()
            .min_w(0)
            .h(34)
            .px(12)
            .gap(8)
            .items_center()
            .overflow_hidden()
            .bg(t.background)
            .children(|ui| {
                let icon_color = match plugin_info.as_ref() {
                    Some(p) if matches!(p.status, PluginStatus::Error(_)) => t.danger,
                    Some(p) if p.enabled => t.accent,
                    _ => t.muted_foreground,
                };
                let header_name = plugin_info
                    .as_ref()
                    .map(|p| p.manifest.name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(title);
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        ui.icon(IconName::Plug).size(14).text_color(icon_color);
                        ui.text(format_args!("{header_name}"))
                            .text_size(12.5)
                            .truncate();

                        if let Some(p) = plugin_info.as_ref() {
                            if matches!(p.status, PluginStatus::Error(_)) {
                                ui.badge("加载失败").danger();
                            } else if p.enabled {
                                ui.badge("已启用").tone(Tone::Success);
                            } else {
                                ui.badge("代理已暂停").tone(Tone::Neutral);
                            }
                            if p.origin == PluginOrigin::Global && p.is_symlink {
                                ui.badge("全局软链").tone(Tone::Neutral);
                            }
                            if p.hits > 0 {
                                ui.text(format_args!("{} 次命中", p.hits))
                                    .text_size(11.0)
                                    .tabular_nums(true)
                                    .muted();
                            }
                        } else if has_workspace && !workspace_trusted {
                            ui.badge("受限模式").tone(Tone::Warning);
                        } else if is_global_bundle {
                            ui.badge("全局插件库 · 未启用").tone(Tone::Neutral);
                        }
                    });

                if let Some(p) = plugin_info.as_ref() {
                    let is_linked_global = p.origin == PluginOrigin::Global && p.is_symlink;
                    let mut enabled_val = p.enabled;
                    if ui
                        .switch(&mut enabled_val, "")
                        .aria_label(format_args!("插件页启停开关 {}", p.manifest.id))
                        .changed()
                    {
                        page_action =
                            Some(PluginPageAction::ToggleEnabled(p.manifest.id.clone()));
                    }
                    if is_linked_global
                        && let Some(bname) = p
                            .bundle_dir
                            .as_deref()
                            .and_then(|d| d.file_name())
                            .map(|n| n.to_string_lossy().into_owned())
                        && ui
                            .button("取消启用")
                            .small()
                            .ghost()
                            .tooltip("仅移除工作区软链接，保留全局源插件")
                            .clicked()
                    {
                        page_action = Some(PluginPageAction::DisableGlobalBundle(bname));
                    }
                    if p.has_render_hook {
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("刷新")
                                .icon(IconName::Refresh)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("刷新插件页面")
                                .tooltip("重新执行 render(ctx)")
                                .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::Refresh(p.manifest.id.clone()));
                            }
                            if ui
                                .button("清空状态")
                                .icon(IconName::Trash)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("清空插件状态")
                                .tooltip("清空该插件在 .floatsuite/data/ 中的数据与页面状态")
                                .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::ClearState(p.manifest.id.clone()));
                            }
                        });
                    }
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("源码")
                            .icon(IconName::FileCode)
                            .small()
                            .ghost()
                            .aria_label("编辑插件源码")
                            .tooltip("打开插件源码进行查看或编辑")
                            .clicked()
                        {
                            page_action = Some(PluginPageAction::OpenSource);
                        }
                    });
                }
            });

        ui.separator();

        match plugin_info.as_ref() {
            None => {
                ui.column().fill().center().p(24).gap(12).children(|ui| {
                    if has_workspace && !workspace_trusted {
                        show_quiet_empty(
                            ui,
                            IconName::Shield,
                            "当前工作区尚未信任，为保障安全暂未执行此插件。可先查看源码，确认安全后再信任工作区。",
                        );
                        ui.row().gap(8).children(|ui| {
                            if ui
                                .button("打开源码查看")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::OpenSource);
                            }
                            if ui
                                .button("信任此工作区并运行")
                                .icon(IconName::Shield)
                                .small()
                                .primary()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::TrustWorkspace);
                            }
                        });
                    } else if is_global_bundle {
                        show_quiet_empty(
                            ui,
                            IconName::Globe,
                            "全局插件默认不自动继承。在当前工作区启用后，会在 .floatsuite/plugins/ 中创建软链接并激活。",
                        );
                        ui.row().gap(8).children(|ui| {
                            if has_workspace
                                && ui
                                    .button("在当前工作区启用")
                                    .icon(IconName::Link)
                                    .small()
                                    .primary()
                                    .clicked()
                            {
                                page_action =
                                    Some(PluginPageAction::EnableGlobalBundle(bundle_dir.clone()));
                            }
                            if ui
                                .button("打开源码查看")
                                .icon(IconName::FileCode)
                                .small()
                                .outline()
                                .clicked()
                            {
                                page_action = Some(PluginPageAction::OpenSource);
                            }
                        });
                    } else {
                        show_quiet_empty(
                            ui,
                            IconName::Plug,
                            "仅已信任工作区的 .floatsuite/plugins/ 中的 .plugin/ 目录包会被自动加载运行",
                        );
                        if ui
                            .button("打开源码查看")
                            .icon(IconName::FileCode)
                            .small()
                            .outline()
                            .clicked()
                        {
                            page_action = Some(PluginPageAction::OpenSource);
                        }
                    }
                });
            }
            Some(info) => match &info.status {
                PluginStatus::Error(err) => {
                    ui.column().fill().center().p(24).gap(12).children(|ui| {
                        ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                            ui.alert(format_args!("{err}"))
                                .title("插件加载或编译失败")
                                .danger();
                            ui.row().gap(8).children(|ui| {
                                if ui
                                    .button("打开源码修复")
                                    .icon(IconName::FileCode)
                                    .small()
                                    .outline()
                                    .aria_label("打开源码修复插件")
                                    .clicked()
                                {
                                    page_action = Some(PluginPageAction::OpenSource);
                                }
                                if ui
                                    .button("交给 AI 修复")
                                    .icon(IconName::MessageSquare)
                                    .primary()
                                    .small()
                                    .aria_label("交给 AI 修复插件")
                                    .clicked()
                                {
                                    page_action =
                                        Some(PluginPageAction::FixWithAi(err.clone()));
                                }
                            });
                        });
                    });
                }
                PluginStatus::Loaded => {
                    if !info.has_render_hook {
                        let logs = app
                            .backend
                            .plugin_manager()
                            .logs_for_plugin(&info.manifest.id);
                        show_default_plugin_overview(info, &logs, ui, &mut page_action);
                    } else if let Some(pid) = plugin_id.as_deref() {
                        let mut other_plugin_actions: Vec<ResolvedPluginMenuAction> = Vec::new();
                        for tgt in [
                            ActionTarget::History,
                            ActionTarget::HistoryRequest,
                            ActionTarget::HistoryResponse,
                        ] {
                            for act in app.plugin_actions_for_target(tgt) {
                                if !other_plugin_actions.iter().any(|e| {
                                    e.plugin_id == act.plugin_id && e.action_id == act.action_id
                                }) {
                                    other_plugin_actions.push(act);
                                }
                            }
                        }
                        let page_error = app
                            .plugin_pages
                            .get(pid)
                            .and_then(|st| st.error.clone());
                        let has_page = app
                            .plugin_pages
                            .get(pid)
                            .is_some_and(|st| st.page.is_some());
                        if let Some(err) = page_error {
                            ui.column().fill().center().p(24).gap(12).children(|ui| {
                                ui.column().w_fill().max_w(540).gap(10).children(|ui| {
                                    ui.alert(format_args!("{err}"))
                                        .title("插件页面渲染失败")
                                        .danger();
                                    ui.row().gap(8).children(|ui| {
                                        if ui
                                            .button("重试渲染")
                                            .icon(IconName::Refresh)
                                            .small()
                                            .outline()
                                            .clicked()
                                        {
                                            page_action = Some(PluginPageAction::Refresh(
                                                pid.to_owned(),
                                            ));
                                        }
                                        if ui
                                            .button("打开源码修复")
                                            .icon(IconName::FileCode)
                                            .small()
                                            .outline()
                                            .aria_label("打开源码修复插件")
                                            .clicked()
                                        {
                                            page_action = Some(PluginPageAction::OpenSource);
                                        }
                                        if ui
                                            .button("交给 AI 修复")
                                            .icon(IconName::MessageSquare)
                                            .small()
                                            .primary()
                                            .aria_label("交给 AI 修复插件")
                                            .clicked()
                                        {
                                            page_action =
                                                Some(PluginPageAction::FixWithAi(err.clone()));
                                        }
                                    });
                                });
                            });
                        } else if has_page {
                            // Move `page` out temporarily to avoid deep-cloning the entire
                            // `PluginUiPage` tree on every `App::ui` convergence pass.
                            let plugin_tasks = app.backend.plugin_manager().tasks_for_plugin(pid);
                            let page_state = app.plugin_pages.entry(pid.to_owned()).or_default();
                            if let Some(page) = page_state.page.take() {
                                show_declarative_page(
                                    pid,
                                    &page,
                                    page_state,
                                    &other_plugin_actions,
                                    &plugin_tasks,
                                    ui,
                                    &mut page_action,
                                );
                                page_state.page = Some(page);
                            }
                        } else {
                            ui.column().fill().center().gap(8).children(|ui| {
                                ui.spinner();
                                ui.text("正在渲染插件页面…").text_sm().muted();
                            });
                        }
                    }
                }
            },
        }
    });

    if let Some(act) = page_action {
        match act {
            PluginPageAction::ToggleEnabled(pid) => {
                app.toggle_plugin_enabled(&pid);
                if app
                    .plugins
                    .list
                    .iter()
                    .any(|p| p.manifest.id == pid && p.has_render_hook)
                {
                    app.request_plugin_page_render(&pid);
                }
            }
            PluginPageAction::EnableGlobalBundle(dir) => {
                match app.enable_global_plugin_in_workspace(&dir) {
                    Ok(linked) => app.open_plugin_bundle_tab(linked),
                    Err(err) => app.status_message = Some(err),
                }
            }
            PluginPageAction::DisableGlobalBundle(bname) => {
                if let Err(err) = app.disable_global_plugin_in_workspace(&bname) {
                    app.status_message = Some(err);
                }
            }
            PluginPageAction::TrustWorkspace => app.trust_current_workspace(),
            PluginPageAction::Refresh(pid) => app.request_plugin_page_render(&pid),
            PluginPageAction::ClearState(pid) => {
                if let Some(entry) = app.plugin_pages.get_mut(&pid) {
                    entry.values.clear();
                    entry.selected_rows.clear();
                    entry.collapse_open.clear();
                }
                app.clear_plugin_page_state(&pid);
            }
            PluginPageAction::ClearLogs(pid) => {
                app.backend.clear_plugin_logs(&pid);
                app.refresh_selected_plugin_logs();
            }
            PluginPageAction::OpenSource => {
                app.open_file_tab(entry_path);
            }
            PluginPageAction::FixWithAi(err) => {
                app.ask_ai_to_fix_plugin(&entry_path, &err);
            }
            PluginPageAction::DispatchEvent {
                plugin_id,
                event_id,
                payload,
            } => {
                app.dispatch_plugin_page_event(&plugin_id, &event_id, payload);
            }
            PluginPageAction::CancelTask { plugin_id, task_id } => {
                app.backend.plugin_manager().cancel_task(&plugin_id, &task_id);
                app.request_plugin_page_render(&plugin_id);
            }
            PluginPageAction::ClearFinishedTasks(pid) => {
                app.backend.plugin_manager().clear_finished_tasks(&pid);
                app.request_plugin_page_render(&pid);
            }
            PluginPageAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some("已复制到剪贴板".to_owned());
            }
            PluginPageAction::OpenLink(href) => {
                app.open_markdown_link(&entry_path, &href);
            }
            PluginPageAction::SavePlugin { file_name, source } => {
                app.save_ai_plugin_code(&file_name, &source);
            }
            PluginPageAction::SendContextToRepeater(ctx) => {
                app.open_plugin_context_in_repeater(ctx);
            }
            PluginPageAction::SendContextToAi(ctx) => {
                app.send_plugin_context_to_ai(ctx);
            }
            PluginPageAction::SendContextToTerminal(ctx) => {
                app.send_plugin_context_to_terminal(ctx);
            }
            PluginPageAction::FilterHistoryByContext(ctx) => {
                app.filter_history_by_plugin_context(ctx);
            }
            PluginPageAction::CopyContextCurl(ctx) => {
                if let Some(req) = ctx.request.as_ref() {
                    let curl = build_curl_from_request_ref(req);
                    app.clipboard.write_text(ui, &curl);
                    app.status_message = Some("已复制为 cURL 命令".to_owned());
                }
            }
            PluginPageAction::InvokeOtherPluginAction {
                target,
                plugin_id,
                plugin_name,
                action_id,
                action_title,
                context,
            } => {
                app.trigger_plugin_page_cross_action(
                    target,
                    plugin_id,
                    plugin_name,
                    action_id,
                    action_title,
                    context,
                );
            }
        }
    }
}

/// Built-in Winc overview page rendered automatically for hook-only plugins that do not export `render()`.
fn show_default_plugin_overview(
    info: &PluginInfo,
    logs: &[floatsuite_plugin::PluginLogEntry],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let avg_us = info.total_us.checked_div(info.hits).unwrap_or(0);
    let origin_label = match info.origin {
        PluginOrigin::Workspace => "工作区插件",
        PluginOrigin::Global => "全局插件",
    };
    let scope_text = if info.manifest.scopes.is_empty() {
        "未配置代理拦截域名（仅右键动作）".to_owned()
    } else {
        info.manifest.scopes.join(", ")
    };

    ui.scroll()
        .fill()
        .min_w(0)
        .px(24)
        .py(20)
        .scrollbar_gutter()
        .children(|ui| {
            ui.column().w_fill().min_w(0).max_w(980).gap(16).children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text(format_args!("{}", info.manifest.name))
                        .text_size(16.0);
                    if !info.manifest.version.is_empty() {
                        ui.badge(format_args!("v{}", info.manifest.version));
                    }
                    ui.badge(origin_label).tone(Tone::Neutral);
                });
                if !info.manifest.description.is_empty() {
                    ui.text(format_args!("{}", info.manifest.description))
                        .text_size(12.5)
                        .muted();
                }
            });

            // 3 metric cards
            ui.grid_cols(3)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(10)
                .children(|ui| {
                show_stat_card(ui, "累计命中", &info.hits.to_string(), None, PluginUiTone::Accent);
                show_stat_card(ui, "平均耗时", &format!("{avg_us} µs"), None, PluginUiTone::Default);
                show_stat_card(
                    ui,
                    "右键动作",
                    &info.manifest.actions.len().to_string(),
                    None,
                    PluginUiTone::Default,
                );
            });

            // Metadata card
            ui.column()
                .w_fill()
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.text("运行契约").text_size(13.0);
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("插件 ID").text_size(12.0).muted();
                        ui.text(format_args!("{}", info.manifest.id))
                            .text_size(12.0)
                            .mono();
                    });
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("生效域名 (scopes)").text_size(12.0).muted();
                        ui.text(format_args!("{scope_text}"))
                            .text_size(12.0)
                            .mono();
                    });
                    let mut hooks = Vec::new();
                    if info.has_request_hook {
                        hooks.push("onRequest");
                    }
                    if info.has_response_hook {
                        hooks.push("onResponse");
                    }
                    if info.has_action_hook {
                        hooks.push("onAction");
                    }
                    ui.row().w_fill().justify_between().children(|ui| {
                        ui.text("已导出钩子").text_size(12.0).muted();
                        ui.text(if hooks.is_empty() {
                            "无".to_owned()
                        } else {
                            hooks.join(" · ")
                        })
                        .text_size(12.0)
                        .mono();
                    });
                });

            // Live fs.log card
            ui.column()
                .w_fill()
                .p(14)
                .gap(8)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text(format_args!("运行日志 ({})", logs.len()))
                            .text_size(13.0);
                        ui.spacer();
                        if !logs.is_empty()
                            && ui
                                .button("清空日志")
                                .small()
                                .ghost()
                                .clicked()
                        {
                            *out_action =
                                Some(PluginPageAction::ClearLogs(info.manifest.id.clone()));
                        }
                    });
                    if logs.is_empty() {
                        ui.text("暂无日志输出，可在插件中调用 floatsuite.log.info(...) 记录运行信息")
                            .text_size(12.0)
                            .muted();
                    } else {
                        ui.column().w_fill().gap(4).children(|ui| {
                            for (i, entry) in logs.iter().rev().take(40).enumerate() {
                                ui.key(("plog", i, entry.timestamp_ms), |ui| {
                                    let color = match entry.level {
                                        PluginLogLevel::Info => t.muted_foreground,
                                        PluginLogLevel::Warn => t.warning,
                                        PluginLogLevel::Error => t.danger,
                                    };
                                    let lvl = match entry.level {
                                        PluginLogLevel::Info => "INFO",
                                        PluginLogLevel::Warn => "WARN",
                                        PluginLogLevel::Error => "ERR ",
                                    };
                                    ui.row().w_fill().gap(8).items_start().children(|ui| {
                                        ui.text(lvl).text_size(11.0).mono().text_color(color);
                                        ui.text(format_args!("{}", entry.message))
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                });

            ui.text("提示：在源码中导出 `export function render(ctx)` 与 `onEvent(eventId, payload, ctx)` 即可自定义此插件的交互式可视化页面。")
                .text_size(11.5)
                .muted();
        });
    });
}

fn show_stat_card(
    ui: &mut Ui<'_>,
    label: &str,
    value: &str,
    hint: Option<&str>,
    tone: PluginUiTone,
) {
    let t = ui.theme();
    let val_color = tone_color(tone, ui);
    ui.column()
        .w_fill()
        .h_fill()
        .min_w(0)
        .p(12)
        .gap(4)
        .rounded(9)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            ui.text(label).text_size(11.5).muted().truncate();
            ui.text(value)
                .text_size(18.0)
                .tabular_nums(true)
                .text_color(val_color)
                .truncate();
            if let Some(h) = hint {
                ui.text(h).text_size(11.0).muted().truncate();
            }
        });
}

fn show_declarative_page(
    plugin_id: &str,
    page: &PluginUiPage,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    tasks: &[PluginTaskSummary],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    match page.layout {
        PluginUiPageLayout::Centered => {
            let pad = page.padding.unwrap_or(20.0).clamp(0.0, 48.0);
            ui.scroll()
                .fill()
                .min_w(0)
                .px(pad.max(16.0))
                .py(pad)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .min_w(0)
                        .max_w(980)
                        .gap(14)
                        .children(|ui| {
                            render_page_header(page, ui);
                            if page.body.is_empty() {
                                show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                            } else {
                                for (idx, node) in page.body.iter().enumerate() {
                                    let root_hash =
                                        mix_node_hash(NODE_HASH_ROOT_SEED, TAG_ROOT, idx);
                                    ui.key(("pnode", plugin_id, idx), |ui| {
                                        render_node(
                                            plugin_id,
                                            root_hash,
                                            true,
                                            node,
                                            page_state,
                                            other_plugin_actions,
                                            tasks,
                                            ui,
                                            out_action,
                                        );
                                    });
                                }
                            }
                        });
                });
        }
        PluginUiPageLayout::Full => {
            let pad = page.padding.unwrap_or(12.0).clamp(0.0, 48.0);
            ui.column()
                .fill()
                .min_w(0)
                .min_h(0)
                .p(pad)
                .gap(10)
                .children(|ui| {
                    render_page_header(page, ui);
                    if page.body.is_empty() {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(ui, IconName::Plug, "插件页面暂无内容");
                        });
                    } else {
                        for (idx, node) in page.body.iter().enumerate() {
                            let root_hash = mix_node_hash(NODE_HASH_ROOT_SEED, TAG_ROOT, idx);
                            ui.key(("pnode_full", plugin_id, idx), |ui| {
                                render_node(
                                    plugin_id,
                                    root_hash,
                                    false,
                                    node,
                                    page_state,
                                    other_plugin_actions,
                                    tasks,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    }
                });
        }
    }
}

fn render_page_header(page: &PluginUiPage, ui: &mut Ui<'_>) {
    if page.title.is_some() || page.subtitle.is_some() {
        ui.column().w_fill().gap(3).children(|ui| {
            if let Some(title) = page.title.as_deref() {
                ui.text(title).text_size(16.0);
            }
            if let Some(sub) = page.subtitle.as_deref() {
                ui.text(sub).text_size(12.0).muted();
            }
        });
        ui.separator();
    }
}

fn render_custom_menu_items(
    plugin_id: &str,
    items: &[PluginUiMenuItem],
    depth: usize,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if depth > MAX_PLUGIN_UI_MENU_DEPTH {
        return;
    }
    for (idx, item) in items.iter().enumerate() {
        if item.separator_before && idx > 0 {
            ui.menu_separator();
        }
        if !item.children.is_empty() && depth < MAX_PLUGIN_UI_MENU_DEPTH {
            ui.submenu(item.label.as_str())
                .disabled(item.disabled)
                .children(|ui| {
                    render_custom_menu_items(plugin_id, &item.children, depth + 1, ui, out_action);
                });
        } else {
            let mut mi = ui.menu_item(item.label.as_str());
            if item.danger {
                mi = mi.danger();
            }
            if item.disabled {
                mi = mi.disabled(true);
            }
            if mi.clicked() && !item.disabled {
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: item.id.clone(),
                    payload: item.payload.clone(),
                });
            }
        }
    }
}

fn has_context_menu(
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
) -> bool {
    !custom_items.is_empty() || context.is_some_and(|c| !c.is_empty())
}

fn render_plugin_page_context_menu(
    plugin_id: &str,
    resp: &cpui::Response,
    custom_items: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    if !has_context_menu(custom_items, context) {
        return;
    }
    let has_ctx = context.is_some_and(|c| !c.is_empty());
    ui.context_menu(resp).children(|ui| {
        if !custom_items.is_empty() {
            render_custom_menu_items(plugin_id, custom_items, 1, ui, out_action);
        }
        if has_ctx && let Some(ctx) = context {
            if !custom_items.is_empty() {
                ui.menu_separator();
            }
            if let Some(req) = ctx.request.as_ref() {
                if ui
                    .menu_item("发送到 Repeater")
                    .icon(IconName::Send)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToRepeater(ctx.clone()));
                }
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if ui
                    .menu_item("发送 cURL 到终端")
                    .icon(IconName::Terminal)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                if ui
                    .menu_item("在 History 中筛选")
                    .icon(IconName::History)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                ui.menu_separator();
                if ui.menu_item("复制为 cURL").icon(IconName::Copy).clicked() {
                    *out_action = Some(PluginPageAction::CopyContextCurl(ctx.clone()));
                }
                if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                    let url = ctx
                        .url
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| url_from_request_ref(req));
                    *out_action = Some(PluginPageAction::CopyText(url));
                }
                if let Some(inv) = show_plugin_menu_items(
                    ui,
                    ActionTarget::History,
                    other_plugin_actions,
                    false,
                    true,
                ) {
                    *out_action = Some(PluginPageAction::InvokeOtherPluginAction {
                        target: ActionTarget::History,
                        plugin_id: inv.plugin_id,
                        plugin_name: inv.plugin_name,
                        action_id: inv.action_id,
                        action_title: inv.action_title,
                        context: ctx.clone(),
                    });
                }
            } else {
                if ui
                    .menu_item("发送到 AI 助手")
                    .icon(IconName::MessageSquare)
                    .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToAi(ctx.clone()));
                }
                if (ctx.host.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("在 History 中筛选")
                        .icon(IconName::History)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::FilterHistoryByContext(ctx.clone()));
                }
                if (ctx.text.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ctx.url.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    && ui
                        .menu_item("发送到终端")
                        .icon(IconName::Terminal)
                        .clicked()
                {
                    *out_action = Some(PluginPageAction::SendContextToTerminal(ctx.clone()));
                }
                let copy_val = ctx
                    .text
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| ctx.url.clone().filter(|s| !s.trim().is_empty()))
                    .or_else(|| ctx.host.clone().filter(|s| !s.trim().is_empty()));
                if let Some(val) = copy_val
                    && ui.menu_item("复制内容").icon(IconName::Copy).clicked()
                {
                    *out_action = Some(PluginPageAction::CopyText(val));
                }
                if ctx.response.is_some()
                    && let Some(inv) = show_plugin_menu_items(
                        ui,
                        ActionTarget::History,
                        other_plugin_actions,
                        false,
                        true,
                    )
                {
                    *out_action = Some(PluginPageAction::InvokeOtherPluginAction {
                        target: ActionTarget::HistoryResponse,
                        plugin_id: inv.plugin_id,
                        plugin_name: inv.plugin_name,
                        action_id: inv.action_id,
                        action_title: inv.action_title,
                        context: ctx.clone(),
                    });
                }
            }
        }
    });
}

fn build_control_event_payload(
    id: &str,
    value: serde_json::Value,
    state_key: Option<&str>,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_owned(), serde_json::Value::String(id.to_owned()));
    map.insert("value".to_owned(), value);
    if let Some(sk) = state_key.filter(|s| !s.trim().is_empty()) {
        map.insert(
            "__stateKey".to_owned(),
            serde_json::Value::String(sk.to_owned()),
        );
    }
    serde_json::Value::Object(map)
}

#[allow(clippy::too_many_arguments)]
fn render_node(
    plugin_id: &str,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    tasks: &[PluginTaskSummary],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    render_node_with_state_key(
        plugin_id,
        path_hash,
        in_centered_scroll,
        node,
        None,
        page_state,
        other_plugin_actions,
        tasks,
        ui,
        out_action,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_node_with_state_key(
    plugin_id: &str,
    path_hash: u64,
    in_centered_scroll: bool,
    node: &PluginUiNode,
    bound_state_key: Option<&str>,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    tasks: &[PluginTaskSummary],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    match node {
        PluginUiNode::StateBound { state_key, node } => {
            render_node_with_state_key(
                plugin_id,
                path_hash,
                in_centered_scroll,
                node,
                Some(state_key.as_str()),
                page_state,
                other_plugin_actions,
                tasks,
                ui,
                out_action,
            );
        }
        PluginUiNode::Column { gap, children } => {
            ui.column()
                .w_fill()
                .min_w(0)
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_COL, i);
                        ui.key(("pcol", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                other_plugin_actions,
                                tasks,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
        }
        PluginUiNode::Row {
            gap,
            justify,
            children,
        } => {
            let row = ui
                .row()
                .w_fill()
                .min_w(0)
                .gap(gap.unwrap_or(8.0))
                .items_center();
            let row = match justify {
                PluginUiJustify::Start => row,
                PluginUiJustify::Between => row.justify_between(),
                PluginUiJustify::End => row.justify_end(),
            };
            row.children(|ui| {
                for (i, child) in children.iter().enumerate() {
                    let sub = mix_node_hash(path_hash, TAG_ROW, i);
                    ui.key(("prow", sub), |ui| {
                        render_node(
                            plugin_id,
                            sub,
                            in_centered_scroll,
                            child,
                            page_state,
                            other_plugin_actions,
                            tasks,
                            ui,
                            out_action,
                        );
                    });
                }
            });
        }
        PluginUiNode::Grid {
            cols,
            gap,
            children,
        } => {
            let n = (*cols).clamp(1, 4) as u32;
            ui.grid_cols(n)
                .w_fill()
                .min_w(0)
                .items_stretch()
                .gap(gap.unwrap_or(10.0))
                .children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_GRID, i);
                        ui.key(("pgrid", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                other_plugin_actions,
                                tasks,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
        }
        PluginUiNode::Card {
            title,
            subtitle,
            children,
            context_menu,
            context,
        } => {
            let (_, resp) = ui
                .column()
                .w_fill()
                .min_w(0)
                .p(14)
                .gap(10)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .children_with_response(|ui| {
                    if title.is_some() || subtitle.is_some() {
                        ui.column().w_fill().gap(2).children(|ui| {
                            if let Some(title_text) = title.as_deref() {
                                ui.text(title_text).text_size(13.5);
                            }
                            if let Some(sub_text) = subtitle.as_deref() {
                                ui.text(sub_text).text_size(11.5).muted();
                            }
                        });
                    }
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_CARD, i);
                        ui.key(("pcard", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                in_centered_scroll,
                                child,
                                page_state,
                                other_plugin_actions,
                                tasks,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Split {
            id,
            direction,
            size,
            min,
            max,
            first,
            second,
        } => {
            let split_key = id
                .clone()
                .unwrap_or_else(|| format!("split_{path_hash:016x}"));
            let default_size = size.unwrap_or(280.0);
            let min_v = min.unwrap_or(100.0).max(60.0);
            let mut max_v = max.unwrap_or(900.0).max(min_v + 40.0);
            if matches!(direction, PluginUiSplitDirection::Horizontal) {
                let avail_w = ui.available_width();
                if avail_w > 160.0 {
                    max_v = max_v.min((avail_w - 120.0).max(min_v));
                }
            }
            let mut cur = page_state
                .split_sizes
                .entry(split_key.clone())
                .or_insert_with(|| default_size.clamp(min_v, max_v))
                .clamp(min_v, max_v);
            let res = ui.resizable(&mut cur);
            let res = match direction {
                PluginUiSplitDirection::Vertical => res.vertical(),
                PluginUiSplitDirection::Horizontal => res,
            };
            res.min(min_v)
                .max(max_v)
                .min_rest(100.0)
                .first(|ui| {
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .gap(8)
                        .children(|ui| {
                            for (i, child) in first.iter().enumerate() {
                                let sub = mix_node_hash(path_hash, TAG_SPLIT_FIRST, i);
                                ui.key(("psplit1", sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        in_centered_scroll,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        tasks,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                })
                .second(|ui| {
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .gap(8)
                        .children(|ui| {
                            for (i, child) in second.iter().enumerate() {
                                let sub = mix_node_hash(path_hash, TAG_SPLIT_SECOND, i);
                                ui.key(("psplit2", sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        in_centered_scroll,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        tasks,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                });
            page_state.split_sizes.insert(split_key, cur);
        }
        PluginUiNode::Tabs {
            id,
            active,
            event,
            items,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            if items.is_empty() {
                return;
            }
            let current_active_str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| items.iter().any(|it| it.id == *cur))
                .or_else(|| {
                    active
                        .as_deref()
                        .filter(|cur| items.iter().any(|it| it.id == *cur))
                })
                .unwrap_or(items[0].id.as_str());
            let active_tab_idx = items
                .iter()
                .position(|it| it.id == current_active_str)
                .unwrap_or(0);
            let mut next_active: Option<String> = None;

            ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                ui.scroll()
                    .w_fill()
                    .min_w(0)
                    .h(32)
                    .flex_row()
                    .scrollbar(Scrollbar::Never)
                    .children(|ui| {
                        ui.row()
                            .h_fill()
                            .gap(4)
                            .items_center()
                            .pb(4)
                            .children(|ui| {
                                for (t_idx, tab) in items.iter().enumerate() {
                                    let is_sel = t_idx == active_tab_idx;
                                    ui.key(("ptab_btn", id.as_str(), tab.id.as_str()), |ui| {
                                        let clicked = match tab.badge.as_deref().filter(|b| !b.is_empty()) {
                                            Some(b) => {
                                                let btn =
                                                    ui.button(format_args!("{} ({b})", tab.label)).small();
                                                if is_sel {
                                                    btn.primary().clicked()
                                                } else {
                                                    btn.ghost().clicked()
                                                }
                                            }
                                            None => {
                                                let btn = ui.button(tab.label.as_str()).small();
                                                if is_sel {
                                                    btn.primary().clicked()
                                                } else {
                                                    btn.ghost().clicked()
                                                }
                                            }
                                        };
                                        if clicked && !is_sel {
                                            next_active = Some(tab.id.clone());
                                        }
                                    });
                                }
                            });
                    });
                ui.separator();
                if let Some(active_tab) = items.get(active_tab_idx) {
                    ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                        for (i, child) in active_tab.children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_TABS, i);
                            ui.key(("ptab_body", active_tab.id.as_str(), sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    tasks,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    });
                }
            });

            if let Some(new_id) = next_active {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(new_id.clone()));
                let explicit_ev = event.as_deref().filter(|s| !s.trim().is_empty());
                let event_id = explicit_ev.unwrap_or(id.as_str()).to_owned();
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id,
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(new_id),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Scroll { height, children } => {
            let mut sc = ui.scroll().w_fill().min_w(0).scrollbar_gutter();
            let child_in_centered = if let Some(h) = *height {
                sc = sc.h(h.clamp(60.0, 1200.0));
                false
            } else if in_centered_scroll {
                // Inside `Centered` (outer `ui.scroll() -> Fit column`), `.fill()` would collapse
                // to 0px per CPUI Invariant #5; default to `.max_h(480.0)` so children stay visible.
                sc = sc.max_h(480.0);
                true
            } else {
                sc = sc.fill().min_h(0);
                false
            };
            sc.children(|ui| {
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                    for (i, child) in children.iter().enumerate() {
                        let sub = mix_node_hash(path_hash, TAG_SCROLL, i);
                        ui.key(("pscroll", sub), |ui| {
                            render_node(
                                plugin_id,
                                sub,
                                child_in_centered,
                                child,
                                page_state,
                                other_plugin_actions,
                                tasks,
                                ui,
                                out_action,
                            );
                        });
                    }
                });
            });
        }
        PluginUiNode::Container {
            id: _,
            direction,
            gap,
            padding,
            bordered,
            surface,
            fill,
            min_height,
            max_height,
            children,
            context_menu,
            context,
        } => {
            let (_, resp) = match direction {
                PluginUiBoxDirection::Column => {
                    let mut el = ui.column().w_fill().min_w(0).gap(gap.unwrap_or(8.0));
                    if *fill {
                        el = el.fill().min_h(0);
                    }
                    if let Some(p) = *padding {
                        el = el.p(p.clamp(0.0, 48.0));
                    }
                    if *surface {
                        el = el.bg(t.surface).rounded(8);
                    }
                    if *bordered {
                        el = el.border(1, t.border).rounded(8);
                    }
                    if let Some(mh) = *min_height {
                        el = el.min_h(mh.max(0.0));
                    }
                    if let Some(mh) = *max_height {
                        el = el.max_h(mh.max(24.0));
                    }
                    el.children_with_response(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_BOX_COL, i);
                            ui.key(("pboxc", sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    tasks,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    })
                }
                PluginUiBoxDirection::Row => {
                    let mut el = ui
                        .row()
                        .w_fill()
                        .min_w(0)
                        .gap(gap.unwrap_or(8.0))
                        .items_center();
                    if *fill {
                        el = el.fill().min_h(0);
                    }
                    if let Some(p) = *padding {
                        el = el.p(p.clamp(0.0, 48.0));
                    }
                    if *surface {
                        el = el.bg(t.surface).rounded(8);
                    }
                    if *bordered {
                        el = el.border(1, t.border).rounded(8);
                    }
                    if let Some(mh) = *min_height {
                        el = el.min_h(mh.max(0.0));
                    }
                    if let Some(mh) = *max_height {
                        el = el.max_h(mh.max(24.0));
                    }
                    el.children_with_response(|ui| {
                        for (i, child) in children.iter().enumerate() {
                            let sub = mix_node_hash(path_hash, TAG_BOX_ROW, i);
                            ui.key(("pboxr", sub), |ui| {
                                render_node(
                                    plugin_id,
                                    sub,
                                    in_centered_scroll,
                                    child,
                                    page_state,
                                    other_plugin_actions,
                                    tasks,
                                    ui,
                                    out_action,
                                );
                            });
                        }
                    })
                }
            };
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Collapse {
            id,
            title,
            subtitle,
            default_open,
            children,
        } => {
            let open = *page_state
                .collapse_open
                .entry(id.clone())
                .or_insert(*default_open);
            let mut toggle = false;
            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(t.surface)
                .border(1, t.border)
                .children(|ui| {
                    let (_, hdr) = ui
                        .row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.icon(if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(13)
                            .text_color(t.muted_foreground);
                            ui.text(title.as_str()).text_size(12.5);
                            if let Some(sub) = subtitle.as_deref() {
                                ui.text(sub).text_size(11.5).muted().truncate();
                            }
                        });
                    if hdr.clicked() {
                        toggle = true;
                    }
                    if open {
                        ui.separator();
                        ui.column().w_fill().min_w(0).p(10).gap(8).children(|ui| {
                            for (i, child) in children.iter().enumerate() {
                                let sub = mix_node_hash(path_hash, TAG_COLLAPSE, i);
                                ui.key(("pcoll", id.as_str(), sub), |ui| {
                                    render_node(
                                        plugin_id,
                                        sub,
                                        in_centered_scroll,
                                        child,
                                        page_state,
                                        other_plugin_actions,
                                        tasks,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        });
                    }
                });
            if toggle {
                page_state.collapse_open.insert(id.clone(), !open);
            }
        }
        PluginUiNode::Divider => {
            ui.separator();
        }
        PluginUiNode::Heading { text, level } => {
            let sz = match level {
                1 => 15.5,
                2 => 14.0,
                _ => 13.0,
            };
            ui.text(text.as_str()).text_size(sz);
        }
        PluginUiNode::Text {
            text,
            muted,
            mono,
            tone,
        } => {
            let color = (*tone != PluginUiTone::Default && !*muted).then(|| tone_color(*tone, ui));
            let mut el = ui.text(text.as_str()).text_size(12.5);
            if *mono {
                el = el.mono();
            }
            if *muted {
                el = el.muted();
            } else if let Some(c) = color {
                el = el.text_color(c);
            }
            drop(el);
        }
        PluginUiNode::Badge { text, tone } => {
            ui.badge(text.as_str()).tone(tone_to_cpui(*tone));
        }
        PluginUiNode::Tags { items } => {
            ui.flow().w_fill().min_w(0).gap(6).items_center().children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    let dup_occ = items[..i]
                        .iter()
                        .filter(|prev| prev.text == item.text)
                        .count();
                    ui.key(("ptag", path_hash, item.text.as_str(), dup_occ), |ui| {
                        ui.badge(item.text.as_str()).tone(tone_to_cpui(item.tone));
                    });
                }
            });
        }
        PluginUiNode::Progress {
            value,
            label,
            hint,
            tone,
        } => {
            let pct = value.clamp(0.0, 100.0);
            let label_color = (*tone != PluginUiTone::Default).then(|| tone_color(*tone, ui));
            ui.column().w_fill().gap(4).children(|ui| {
                if label.is_some() || hint.is_some() {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        if let Some(l) = label.as_deref() {
                            let mut lbl = ui.text(l).text_size(12.0);
                            if let Some(c) = label_color {
                                lbl = lbl.text_color(c);
                            }
                            let _ = lbl;
                        }
                        let right = hint
                            .clone()
                            .unwrap_or_else(|| format!("{pct:.0}%"));
                        ui.text(right.as_str())
                            .text_size(11.5)
                            .tabular_nums(true)
                            .muted();
                    });
                }
                ui.progress(f64::from(pct / 100.0));
            });
        }
        PluginUiNode::Stat {
            label,
            value,
            hint,
            tone,
        } => {
            show_stat_card(ui, label, value, hint.as_deref(), *tone);
        }
        PluginUiNode::Alert { title, text, tone } => {
            let mut alert = ui.alert(text.as_str());
            if let Some(tl) = title.as_deref() {
                alert = alert.title(tl);
            }
            match tone {
                PluginUiTone::Danger => {
                    alert.danger();
                }
                PluginUiTone::Warning => {
                    alert.warning();
                }
                PluginUiTone::Success => {
                    alert.success();
                }
                _ => {
                    let _ = alert;
                }
            }
        }
        PluginUiNode::Code {
            code,
            lang,
            title,
            copyable,
            context_menu,
            context,
        } => {
            let header_bg = if is_dark {
                Color::hex(0x232936)
            } else {
                Color::hex(0xf0f2f6)
            };
            let code_bg = if is_dark {
                Color::hex(0x161a22)
            } else {
                Color::hex(0xf7f8fb)
            };
            let syn_lang = syntax_lang_from_str(lang.as_deref());
            let label = title
                .as_deref()
                .or(lang.as_deref())
                .unwrap_or("code");
            let (_, resp) = ui
                .column()
                .w_fill()
                .rounded(8)
                .bg(code_bg)
                .border(1, t.border)
                .children_with_response(|ui| {
                    ui.row()
                        .w_fill()
                        .h(28)
                        .px(9)
                        .gap(6)
                        .items_center()
                        .rounded_t(7)
                        .bg(header_bg)
                        .children(|ui| {
                            ui.text(label).text_size(11.0).mono().muted().truncate();
                            ui.spacer();
                            if *copyable {
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("复制")
                                        .icon(IconName::Copy)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("复制代码 {label}"))
                                        .tooltip("复制内容")
                                        .clicked()
                                    {
                                        *out_action = Some(PluginPageAction::CopyText(code.clone()));
                                    }
                                });
                            }
                        });
                    render_highlighted_code_block(ui, path_hash, code, syn_lang, is_dark);
                });
            render_plugin_page_context_menu(
                plugin_id,
                &resp,
                context_menu,
                context.as_ref(),
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::HttpView {
            id,
            title,
            raw,
            method,
            path,
            status,
            headers,
            body,
            mode,
            max_height,
            context_menu,
            context,
        } => {
            render_http_view_node(
                plugin_id,
                path_hash,
                id.as_deref(),
                title.as_deref(),
                raw.as_deref(),
                method.as_deref(),
                path.as_deref(),
                *status,
                headers,
                body.as_deref(),
                *mode,
                *max_height,
                context_menu,
                context.as_ref(),
                page_state,
                other_plugin_actions,
                ui,
                out_action,
            );
        }
        PluginUiNode::Markdown { content } => {
            render_plugin_markdown(plugin_id, path_hash, content, ui, out_action);
        }
        PluginUiNode::Kv { items } => {
            ui.column().w_fill().min_w(0).gap(6).children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.key(("pkv", path_hash, item.key.as_str(), i), |ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .gap(10)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.text(item.key.as_str()).text_size(12.0).muted();
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .gap(6)
                                    .items_center()
                                    .justify_end()
                                    .overflow_hidden()
                                    .children(|ui| {
                                        let mut val_el = ui
                                            .text(item.value.as_str())
                                            .text_size(12.0)
                                            .truncate();
                                        if item.mono {
                                            val_el = val_el.mono();
                                        }
                                        drop(val_el);
                                        if item.copyable {
                                            with_chrome_icons(ui, |ui| {
                                                if ui
                                                    .button("复制")
                                                    .icon(IconName::Copy)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label(format_args!("复制 {}", item.key))
                                                    .tooltip("复制值")
                                                    .clicked()
                                                {
                                                    *out_action = Some(PluginPageAction::CopyText(
                                                        item.value.clone(),
                                                    ));
                                                }
                                            });
                                        }
                                    });
                            });
                    });
                }
            });
        }
        PluginUiNode::Table {
            id,
            columns,
            rows,
            empty_text,
            selected_id,
            select_event,
            max_height,
        } => {
            let fallback_tbl_key;
            let tbl_key: &str = match id.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => s,
                None => {
                    fallback_tbl_key = format!("table_{path_hash:016x}");
                    fallback_tbl_key.as_str()
                }
            };
            let active_selected: Option<&str> = selected_id
                .as_deref()
                .or_else(|| page_state.selected_rows.get(tbl_key).map(String::as_str));
            let hdr_bg = if is_dark {
                Color::hex(0x222733)
            } else {
                Color::hex(0xf4f6fa)
            };
            let max_row_actions = rows.iter().map(|r| r.all_actions().len()).max().unwrap_or(0);
            let has_actions = max_row_actions > 0;
            let has_manual_actions_col = columns
                .iter()
                .any(|c| c.key.eq_ignore_ascii_case("actions"));
            let auto_trailing_actions_col = has_actions && !has_manual_actions_col;
            let actions_col_w = ((max_row_actions as f32) * 76.0).clamp(96.0, 260.0);
            let fixed_sum: f32 = columns.iter().filter_map(|c| c.width).sum();
            let compress_widths = fixed_sum > 420.0 || columns.len() >= 5;
            let mut newly_selected: Option<(String, serde_json::Value)> = None;

            ui.column()
                .w_fill()
                .min_w(0)
                .rounded(8)
                .bg(t.background)
                .border(1, t.border)
                .children(|ui| {
                    // Header row
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(30)
                        .px(10)
                        .gap(8)
                        .items_center()
                        .rounded_t(7)
                        .bg(hdr_bg)
                        .children(|ui| {
                            for col in columns {
                                let cell = if let Some(w) = col.width {
                                    if compress_widths {
                                        ui.row().w_fill().min_w(0).max_w(w).overflow_hidden()
                                    } else {
                                        ui.row().w(w).min_w(0).overflow_hidden()
                                    }
                                } else {
                                    ui.row().w_fill().min_w(0).overflow_hidden()
                                };
                                cell.children(|ui| {
                                    ui.text(col.title.as_str())
                                        .text_size(11.5)
                                        .muted()
                                        .truncate();
                                });
                            }
                            if auto_trailing_actions_col {
                                ui.row().w(actions_col_w).justify_end().children(|ui| {
                                    ui.text("操作").text_size(11.5).muted();
                                });
                            }
                        });

                    if rows.is_empty() {
                        ui.separator();
                        ui.column()
                            .w_fill()
                            .py(22)
                            .px(12)
                            .items_center()
                            .children(|ui| {
                                ui.text(empty_text.as_deref().unwrap_or("暂无记录"))
                                    .text_size(12.0)
                                    .muted();
                            });
                    } else {
                        let render_rows = |ui: &mut Ui<'_>,
                                           newly_selected: &mut Option<(String, serde_json::Value)>,
                                           out_action: &mut Option<PluginPageAction>| {
                            let visible_rows = &rows[..rows.len().min(MAX_PLUGIN_TABLE_ROWS)];
                            for (idx, row) in visible_rows.iter().enumerate() {
                                let fallback_row_id;
                                let row_id: &str = match row.id.as_deref().filter(|s| !s.is_empty())
                                {
                                    Some(s) => s,
                                    None => {
                                        fallback_row_id = idx.to_string();
                                        fallback_row_id.as_str()
                                    }
                                };
                                let dup_occ = visible_rows[..idx]
                                    .iter()
                                    .filter(|prev| {
                                        prev.id.as_deref().filter(|s| !s.is_empty()) == Some(row_id)
                                    })
                                    .count();
                                let is_selected = active_selected == Some(row_id);
                                let row_interactive = select_event.is_some()
                                    || has_context_menu(&row.context_menu, row.context.as_ref());

                                ui.key(("ptbl", tbl_key, row_id, dup_occ), |ui| {
                                    ui.separator();
                                    let row_hovered = row_interactive
                                        && ui.local(
                                            ("ptbl_hover", plugin_id, tbl_key, row_id, dup_occ),
                                            || false,
                                        );
                                    let row_tint = if is_selected {
                                        Some(t.accent.alpha(if is_dark { 0.18 } else { 0.10 }))
                                    } else if row_hovered {
                                        Some(t.muted)
                                    } else {
                                        match row.tone {
                                            PluginUiTone::Danger => Some(
                                                t.danger.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            PluginUiTone::Warning => Some(
                                                t.warning.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            PluginUiTone::Success => Some(
                                                t.success.alpha(if is_dark { 0.10 } else { 0.06 }),
                                            ),
                                            _ => None,
                                        }
                                    };
                                    let (_, resp) = ui
                                        .row()
                                        .w_fill()
                                        .min_w(0)
                                        .px(10)
                                        .py(7)
                                        .gap(8)
                                        .items_center()
                                        .when_some(row_tint, |r, c| r.bg(c))
                                        .children_with_response(|ui| {
                                        for col in columns {
                                            let is_manual_actions = has_actions
                                                && col.key.eq_ignore_ascii_case("actions");
                                            if is_manual_actions {
                                                let row_actions = row.all_actions();
                                                let cell = if let Some(w) = col.width {
                                                    if compress_widths {
                                                        ui.row()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .max_w(w)
                                                            .gap(4)
                                                            .items_center()
                                                    } else {
                                                        ui.row()
                                                            .w(w)
                                                            .min_w(0)
                                                            .gap(4)
                                                            .items_center()
                                                    }
                                                } else {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .gap(4)
                                                        .items_center()
                                                };
                                                cell.children(|ui| {
                                                    for (a_idx, act) in
                                                        row_actions.iter().enumerate()
                                                    {
                                                        ui.key(
                                                            ("ptbl_act", tbl_key, row_id, a_idx),
                                                            |ui| {
                                                                render_plugin_button_with_confirm(
                                                                    ui,
                                                                    plugin_id,
                                                                    &act.label,
                                                                    act.variant,
                                                                    false,
                                                                    act.confirm.as_deref(),
                                                                    &act.id,
                                                                    &act.payload,
                                                                    out_action,
                                                                );
                                                            },
                                                        );
                                                    }
                                                });
                                                continue;
                                            }
                                            let val = row
                                                .cells
                                                .get(&col.key)
                                                .map(String::as_str)
                                                .unwrap_or("");
                                            let cell = if let Some(w) = col.width {
                                                if compress_widths {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .max_w(w)
                                                        .overflow_hidden()
                                                } else {
                                                    ui.row().w(w).min_w(0).overflow_hidden()
                                                }
                                            } else {
                                                ui.row().w_fill().min_w(0).overflow_hidden()
                                            };
                                            cell.children(|ui| {
                                                let mut txt =
                                                    ui.text(val).text_size(12.0).truncate();
                                                if col.mono {
                                                    txt = txt.mono();
                                                }
                                                let _ = txt;
                                            });
                                        }
                                        if auto_trailing_actions_col {
                                            let row_actions = row.all_actions();
                                            ui.row()
                                                .w(actions_col_w)
                                                .gap(4)
                                                .justify_end()
                                                .items_center()
                                                .children(|ui| {
                                                    for (a_idx, act) in
                                                        row_actions.iter().enumerate()
                                                    {
                                                        ui.key(
                                                            ("ptbl_act", tbl_key, row_id, a_idx),
                                                            |ui| {
                                                                render_plugin_button_with_confirm(
                                                                    ui,
                                                                    plugin_id,
                                                                    &act.label,
                                                                    act.variant,
                                                                    false,
                                                                    act.confirm.as_deref(),
                                                                    &act.id,
                                                                    &act.payload,
                                                                    out_action,
                                                                );
                                                            },
                                                        );
                                                    }
                                                });
                                        }
                                    });

                                    if row_interactive {
                                        ui.local_mut(
                                            ("ptbl_hover", plugin_id, tbl_key, row_id, dup_occ),
                                            || false,
                                            |h| *h = resp.hovered(),
                                        );
                                    }
                                    if select_event.is_some() && resp.clicked() {
                                        *newly_selected = Some((
                                            row_id.to_owned(),
                                            serde_json::json!({
                                                "id": row_id,
                                                "row": row.cells,
                                                "payload": row.payload,
                                            }),
                                        ));
                                    }
                                    render_plugin_page_context_menu(
                                        plugin_id,
                                        &resp,
                                        &row.context_menu,
                                        row.context.as_ref(),
                                        other_plugin_actions,
                                        ui,
                                        out_action,
                                    );
                                });
                            }
                        };

                        if let Some(mh) = *max_height {
                            ui.scroll()
                                .w_fill()
                                .max_h(mh.clamp(80.0, 1000.0))
                                .children(|ui| {
                                    ui.column().w_fill().min_w(0).children(|ui| {
                                        render_rows(ui, &mut newly_selected, out_action);
                                    });
                                });
                        } else {
                            render_rows(ui, &mut newly_selected, out_action);
                        }
                    }
                });

            if let Some((row_id, payload)) = newly_selected {
                page_state
                    .selected_rows
                    .insert(tbl_key.to_owned(), row_id.clone());
                page_state
                    .values
                    .insert(tbl_key.to_owned(), serde_json::Value::String(row_id));
                if let Some(ev) = select_event.as_deref().filter(|s| !s.trim().is_empty()) {
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload,
                    });
                }
            }
        }
        PluginUiNode::Empty { title, subtitle } => {
            ui.column().w_fill().py(24).gap(4).items_center().children(|ui| {
                show_quiet_empty(ui, IconName::Plug, title);
                if let Some(sub) = subtitle.as_deref() {
                    ui.text(sub).text_size(11.5).muted();
                }
            });
        }
        PluginUiNode::Button {
            id,
            label,
            variant,
            payload,
            disabled,
            confirm,
            event,
        } => {
            let eff_event_id = event
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id.as_str());
            render_plugin_button_with_confirm(
                ui,
                plugin_id,
                label,
                *variant,
                *disabled,
                confirm.as_deref(),
                eff_event_id,
                payload,
                out_action,
            );
        }
        PluginUiNode::Input {
            id,
            label,
            value,
            placeholder,
            multiline,
            mono,
            submit_event,
            change_event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut text = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| value.clone().unwrap_or_default());
            ui.column().w_fill().gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                let mut inp = ui
                    .text_input(&mut text)
                    .small()
                    .w_fill()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()));
                if let Some(ph) = placeholder.as_deref() {
                    inp = inp.placeholder(ph);
                }
                if let Some(rows) = *multiline {
                    inp = inp.multiline(rows.clamp(2, 12));
                }
                if *mono {
                    inp = inp.mono();
                }
                let resp = inp.response();
                if resp.changed() {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                    if let Some(ev) = change_event.as_deref().filter(|s| !s.trim().is_empty()) {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: ev.to_owned(),
                            payload: build_control_event_payload(
                                id,
                                serde_json::Value::String(text.clone()),
                                eff_state_key,
                            ),
                        });
                    } else if eff_state_key.is_some() {
                        *out_action = Some(PluginPageAction::DispatchEvent {
                            plugin_id: plugin_id.to_owned(),
                            event_id: "__floatsuite_state_sync".to_owned(),
                            payload: build_control_event_payload(
                                id,
                                serde_json::Value::String(text.clone()),
                                eff_state_key,
                            ),
                        });
                    }
                }
                if multiline.is_none() && resp.submitted() {
                    page_state
                        .values
                        .insert(id.clone(), serde_json::Value::String(text.clone()));
                    let ev = submit_event
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| change_event.as_deref().filter(|s| !s.trim().is_empty()))
                        .unwrap_or(id.as_str());
                    *out_action = Some(PluginPageAction::DispatchEvent {
                        plugin_id: plugin_id.to_owned(),
                        event_id: ev.to_owned(),
                        payload: build_control_event_payload(
                            id,
                            serde_json::Value::String(text.clone()),
                            eff_state_key,
                        ),
                    });
                }
            });
        }
        PluginUiNode::TaskList {
            title,
            empty_text,
            show_finished,
            max_items,
        } => {
            render_task_list_node(
                plugin_id,
                path_hash,
                title.as_deref(),
                empty_text.as_deref(),
                show_finished.unwrap_or(true),
                max_items.unwrap_or(20).clamp(1, 50),
                tasks,
                ui,
                out_action,
            );
        }
        PluginUiNode::Switch {
            id,
            label,
            checked,
            event,
            state_key,
        } => {
            let eff_state_key = bound_state_key.or(state_key.as_deref());
            let mut val = page_state
                .values
                .get(id)
                .and_then(|v| v.as_bool())
                .unwrap_or(*checked);
            if ui
                .switch(&mut val, label.as_str())
                .aria_label(label.as_str())
                .changed()
            {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::Bool(val));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::Bool(val),
                        eff_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Select {
            id,
            label,
            value,
            options,
            event,
        } => {
            if options.is_empty() {
                return;
            }
            let mut picked: &str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| options.iter().any(|o| o.value == *cur))
                .or_else(|| {
                    value
                        .as_deref()
                        .filter(|cur| options.iter().any(|o| o.value == *cur))
                })
                .unwrap_or(options[0].value.as_str());
            let pairs: Vec<(&str, &str)> = options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str()))
                .collect();
            let mut changed_val: Option<String> = None;
            ui.column().gap(4).children(|ui| {
                if let Some(lbl) = label.as_deref() {
                    ui.text(lbl).text_size(12.0).muted();
                }
                if ui
                    .select(&mut picked, &pairs)
                    .small()
                    .aria_label(label.as_deref().unwrap_or(id.as_str()))
                    .changed()
                {
                    changed_val = Some(picked.to_owned());
                }
            });
            if let Some(next_val) = changed_val {
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(next_val.clone()));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(next_val),
                        bound_state_key,
                    ),
                });
            }
        }
        PluginUiNode::Segmented {
            id,
            value,
            options,
            event,
        } => {
            if options.is_empty() {
                return;
            }
            let mut picked: &str = page_state
                .values
                .get(id)
                .and_then(|v| v.as_str())
                .filter(|cur| options.iter().any(|o| o.value == *cur))
                .or_else(|| {
                    value
                        .as_deref()
                        .filter(|cur| options.iter().any(|o| o.value == *cur))
                })
                .unwrap_or(options[0].value.as_str());
            if ui
                .segmented(&mut picked)
                .small()
                .aria_label(id.as_str())
                .children(|s| {
                    for opt in options {
                        s.item(opt.value.as_str(), opt.label.as_str());
                    }
                })
            {
                let next_val = picked.to_owned();
                page_state
                    .values
                    .insert(id.clone(), serde_json::Value::String(next_val.clone()));
                let ev = event
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(id.as_str());
                *out_action = Some(PluginPageAction::DispatchEvent {
                    plugin_id: plugin_id.to_owned(),
                    event_id: ev.to_owned(),
                    payload: build_control_event_payload(
                        id,
                        serde_json::Value::String(next_val),
                        bound_state_key,
                    ),
                });
            }
        }
    }
}

const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;

fn render_highlighted_code_block(
    ui: &mut Ui<'_>,
    path_hash: u64,
    code: &str,
    syn_lang: SyntaxLang,
    is_dark: bool,
) {
    let content_fp = fnv1a_str_hash(code);
    let cache_key = Some((path_hash, code.len(), content_fp, syn_lang));
    let cached_spans = ui.local_mut(
        ("pcode_hl", path_hash),
        CachedHighlightedCode::default,
        |cache| {
            if cache.key != cache_key {
                let mut built = Vec::new();
                for line in code.split('\n') {
                    let mut spans = Vec::<HighlightSpan>::new();
                    if !line.is_empty() && line.len() <= MAX_HIGHLIGHT_LINE_BYTES {
                        highlight_line(syn_lang, line, &mut spans);
                    }
                    built.push(spans);
                }
                cache.line_spans = Arc::new(built);
                cache.key = cache_key;
            }
            Arc::clone(&cache.line_spans)
        },
    );

    ui.column().w_fill().px(10).py(8).children(|ui| {
        ui.rich_text::<()>(|rt| {
            for (line_idx, line) in code.split('\n').enumerate() {
                if line_idx > 0 {
                    rt.text("\n").mono();
                }
                if line.is_empty() {
                    continue;
                }
                let spans = cached_spans
                    .get(line_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut cursor = 0usize;
                for span in spans {
                    let s = span.range.start.min(line.len());
                    let e = span.range.end.min(line.len());
                    if s > cursor {
                        rt.text(&line[cursor..s]).mono();
                    }
                    if e > s {
                        let (color, italic) = token_style(span.kind, is_dark);
                        let run = rt.text(&line[s..e]).mono().text_color(color);
                        if italic {
                            run.italic();
                        }
                    }
                    cursor = cursor.max(e);
                }
                if cursor < line.len() {
                    rt.text(&line[cursor..]).mono();
                }
            }
        })
        .w_fill()
        .text_size(11.5)
        .line_height(17.5)
        .selectable();
    });
}

#[allow(clippy::too_many_arguments)]
fn render_http_view_node(
    plugin_id: &str,
    path_hash: u64,
    id: Option<&str>,
    title: Option<&str>,
    raw: Option<&str>,
    method: Option<&str>,
    path: Option<&str>,
    status: Option<u16>,
    headers: &HashMap<String, serde_json::Value>,
    body: Option<&str>,
    default_mode: PluginUiHttpMode,
    max_height: Option<f32>,
    context_menu: &[PluginUiMenuItem],
    context: Option<&PluginUiItemContext>,
    page_state: &mut PluginPageState,
    other_plugin_actions: &[ResolvedPluginMenuAction],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let header_bg = if is_dark {
        Color::hex(0x232936)
    } else {
        Color::hex(0xf0f2f6)
    };
    let body_bg = if is_dark {
        Color::hex(0x161a22)
    } else {
        Color::hex(0xf7f8fb)
    };

    let view_key = id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("http_{path_hash:016x}"));
    let mut mode = *page_state
        .http_modes
        .entry(view_key.clone())
        .or_insert(default_mode);

    let flat_headers = flatten_json_headers(headers);
    let raw_text: Cow<'_, str> = if let Some(r) = raw.filter(|s| !s.is_empty()) {
        Cow::Borrowed(r)
    } else {
        let mut s = String::new();
        if let Some(st) = status {
            use std::fmt::Write;
            let _ = writeln!(s, "HTTP/1.1 {st}");
        } else if method.is_some() || path.is_some() {
            use std::fmt::Write;
            let _ = writeln!(
                s,
                "{} {} HTTP/1.1",
                method.unwrap_or("GET"),
                path.unwrap_or("/")
            );
        }
        for (k, v) in &flat_headers {
            s.push_str(k);
            s.push_str(": ");
            s.push_str(v);
            s.push('\n');
        }
        if let Some(b) = body.filter(|b| !b.is_empty()) {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(b);
        }
        Cow::Owned(s)
    };

    let (parsed_headers, body_str): (Vec<(String, String)>, Cow<'_, str>) =
        if mode == PluginUiHttpMode::Raw {
            (Vec::new(), Cow::Borrowed(""))
        } else if flat_headers.is_empty() && raw.is_some() {
            if let Some((head, b)) = raw_text
                .split_once("\r\n\r\n")
                .or_else(|| raw_text.split_once("\n\n"))
            {
                let pairs = if mode == PluginUiHttpMode::Headers {
                    head.lines()
                        .skip(1)
                        .filter_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            Some((k.trim().to_owned(), v.trim().to_owned()))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (pairs, Cow::Borrowed(b))
            } else {
                let pairs = if mode == PluginUiHttpMode::Headers {
                    raw_text
                        .lines()
                        .skip(1)
                        .filter_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            Some((k.trim().to_owned(), v.trim().to_owned()))
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (pairs, Cow::Borrowed(""))
            }
        } else {
            (flat_headers, Cow::Borrowed(body.unwrap_or("")))
        };

    // Cache Pretty JSON formatting per `(plugin_id, path_hash)` so large JSON HTTP bodies are
    // not re-parsed & re-serialized up to 4x per frame.
    let cached_pretty: Option<Arc<String>> = if mode == PluginUiHttpMode::Pretty {
        let trimmed = body_str.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            let key = (trimmed.len(), fnv1a_str_hash(trimmed));
            let mut out = None;
            ui.local_mut(
                ("phttp_pretty", plugin_id, path_hash),
                CachedHttpPretty::default,
                |cache| {
                    if cache.key != key {
                        cache.pretty = serde_json::from_str::<serde_json::Value>(trimmed)
                            .ok()
                            .and_then(|v| serde_json::to_string_pretty(&v).ok())
                            .map(Arc::new);
                        cache.key = key;
                    }
                    out = cache.pretty.clone();
                },
            );
            out
        } else {
            None
        }
    } else {
        None
    };

    let label = title.unwrap_or(if status.is_some() {
        "HTTP 响应"
    } else {
        "HTTP 请求"
    });
    let (_, resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .rounded(8)
        .bg(body_bg)
        .border(1, t.border)
        .children_with_response(|ui| {
        ui.row()
            .w_fill()
            .h(30)
            .px(10)
            .gap(8)
            .items_center()
            .rounded_t(7)
            .bg(header_bg)
            .children(|ui| {
                ui.text(label).text_size(11.5).muted().truncate();
                ui.spacer();
                ui.segmented(&mut mode)
                    .small()
                    .aria_label(format_args!("HTTP 视图模式 {label}"))
                    .children(|s| {
                        s.item(PluginUiHttpMode::Raw, "Raw");
                        s.item(PluginUiHttpMode::Pretty, "Pretty");
                        s.item(PluginUiHttpMode::Headers, "Headers");
                    });
                with_chrome_icons(ui, |ui| {
                    if ui
                        .button("复制")
                        .icon(IconName::Copy)
                        .icon_only()
                        .small()
                        .ghost()
                        .aria_label(format_args!("复制报文 {label}"))
                        .tooltip("复制完整报文")
                        .clicked()
                    {
                        *out_action = Some(PluginPageAction::CopyText(raw_text.as_ref().to_owned()));
                    }
                });
            });

        let mh = max_height.unwrap_or(280.0).clamp(80.0, 1000.0);
        ui.scroll()
            .w_fill()
            .max_h(mh)
            .scrollbar_gutter()
            .children(|ui| match mode {
                PluginUiHttpMode::Raw => {
                    render_highlighted_code_block(
                        ui,
                        mix_node_hash(path_hash, 0x101, 0),
                        raw_text.as_ref(),
                        SyntaxLang::Http,
                        is_dark,
                    );
                }
                PluginUiHttpMode::Pretty => {
                    if let Some(pretty) = cached_pretty.as_deref() {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x102, 0),
                            pretty.as_str(),
                            SyntaxLang::Json,
                            is_dark,
                        );
                    } else if !body_str.is_empty() {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x103, 0),
                            body_str.as_ref(),
                            SyntaxLang::Plain,
                            is_dark,
                        );
                    } else {
                        render_highlighted_code_block(
                            ui,
                            mix_node_hash(path_hash, 0x104, 0),
                            raw_text.as_ref(),
                            SyntaxLang::Http,
                            is_dark,
                        );
                    }
                }
                PluginUiHttpMode::Headers => {
                    if parsed_headers.is_empty() {
                        ui.column().w_fill().p(12).children(|ui| {
                            ui.text("无请求/响应头").text_size(12.0).muted();
                        });
                    } else {
                        ui.column().w_fill().p(10).gap(4).children(|ui| {
                            for (idx, (k, v)) in parsed_headers.iter().enumerate() {
                                ui.key(("phttp_hdr", path_hash, idx), |ui| {
                                    ui.row().w_fill().gap(8).items_start().children(|ui| {
                                        ui.text(k.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .text_color(t.accent);
                                        ui.text(v.as_str())
                                            .text_size(11.5)
                                            .mono()
                                            .w_fill();
                                    });
                                });
                            }
                        });
                    }
                }
            });
    });

    page_state.http_modes.insert(view_key, mode);
    let synthesized_ctx = synthesize_http_view_context(
        context,
        raw_text.as_ref(),
        method,
        path,
        status,
        headers,
        body,
    );
    render_plugin_page_context_menu(
        plugin_id,
        &resp,
        context_menu,
        Some(&synthesized_ctx),
        other_plugin_actions,
        ui,
        out_action,
    );
}

/// Ensures every plugin `http_view` packet node has a rich [`PluginUiItemContext`] even when the
/// plugin author only passed `raw` or `(method, path, headers, body)` / `(status, headers, body)`
/// without an explicit `context` field, so right-click "发送到 Repeater" & plugin actions work
/// uniformly on every rendered HTTP message.
fn synthesize_http_view_context(
    explicit: Option<&PluginUiItemContext>,
    raw_text: &str,
    method: Option<&str>,
    path: Option<&str>,
    status: Option<u16>,
    headers: &HashMap<String, serde_json::Value>,
    body: Option<&str>,
) -> PluginUiItemContext {
    let mut ctx = explicit.cloned().unwrap_or_default();
    let trimmed = raw_text.trim_start();
    let is_response = status.is_some() || trimmed.starts_with("HTTP/");

    if is_response {
        if ctx.response.is_none() {
            let (head, raw_body) = raw_text
                .split_once("\r\n\r\n")
                .or_else(|| raw_text.split_once("\n\n"))
                .unwrap_or((raw_text, ""));
            let first_line = head.lines().next().unwrap_or("").trim();
            let mut parts = first_line.splitn(3, ' ');
            let _ver = parts.next();
            let parsed_status = status.or_else(|| parts.next().and_then(|s| s.parse::<u16>().ok()));
            let parsed_reason = parts
                .next()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let resp_headers = if !headers.is_empty() {
                headers.clone()
            } else {
                let mut map = HashMap::new();
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        map.insert(
                            k.trim().to_owned(),
                            serde_json::Value::String(v.trim().to_owned()),
                        );
                    }
                }
                map
            };
            ctx.response = Some(floatsuite_plugin::PluginUiResponseRef {
                status: parsed_status,
                reason: parsed_reason,
                headers: resp_headers,
                body: body
                    .map(str::to_owned)
                    .or_else(|| (!raw_body.is_empty()).then(|| raw_body.to_owned())),
            });
        }
    } else if ctx.request.is_none() {
        let fallback_target = ctx
            .host
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|h| floatsuite_core::http_wire::TargetEndpoint {
                scheme: if ctx
                    .url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://"))
                {
                    "http".to_owned()
                } else {
                    "https".to_owned()
                },
                host: h.to_owned(),
                port: if ctx
                    .url
                    .as_deref()
                    .is_some_and(|u| u.starts_with("http://"))
                {
                    80
                } else {
                    443
                },
            });
        if let Some(doc) =
            crate::state::parse_raw_http_request_to_doc(raw_text, fallback_target)
        {
            let first = doc.head_text.lines().next().unwrap_or("").trim();
            let mut parts = first.split_whitespace();
            let parsed_method = parts.next().unwrap_or("GET").to_owned();
            let parsed_target = parts.next().unwrap_or("/");
            let (p, q) = match parsed_target.split_once('?') {
                Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
                None => (parsed_target.to_owned(), None),
            };
            let mut hdr_map = HashMap::new();
            for line in doc.head_text.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    hdr_map.insert(
                        k.trim().to_owned(),
                        serde_json::Value::String(v.trim().to_owned()),
                    );
                }
            }
            let body_str = match doc.body {
                floatsuite_core::http_wire::RequestBody::Utf8(s) if !s.is_empty() => Some(s),
                _ => None,
            };
            ctx.request = Some(floatsuite_plugin::PluginUiRequestRef {
                scheme: Some(doc.target.scheme),
                host: Some(doc.target.host),
                port: Some(doc.target.port),
                method: Some(parsed_method),
                path: Some(p),
                query: q,
                headers: hdr_map,
                body: body_str,
                name: None,
            });
        } else if method.is_some() || path.is_some() {
            ctx.request = Some(floatsuite_plugin::PluginUiRequestRef {
                scheme: Some("https".to_owned()),
                host: ctx.host.clone(),
                port: None,
                method: method.map(str::to_owned),
                path: path.map(str::to_owned),
                query: None,
                headers: headers.clone(),
                body: body.map(str::to_owned),
                name: None,
            });
        }
    }

    if ctx.text.is_none() && !raw_text.is_empty() {
        ctx.text = Some(raw_text.to_owned());
    }
    ctx
}

fn render_plugin_markdown(
    plugin_id: &str,
    path_hash: u64,
    content: &str,
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let md_id = mix_node_hash(fnv1a_str_hash(plugin_id), 0x4d44, path_hash as usize);
    let mut md_action: Option<MarkdownAction> = None;
    show_markdown(ui, md_id, content, &mut md_action);
    if let Some(act) = md_action {
        match act {
            MarkdownAction::CopyCode(code) => {
                *out_action = Some(PluginPageAction::CopyText(code));
            }
            MarkdownAction::OpenLink(href) => {
                *out_action = Some(PluginPageAction::OpenLink(href));
            }
            MarkdownAction::SavePlugin { file_name, source } => {
                *out_action = Some(PluginPageAction::SavePlugin { file_name, source });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_plugin_button_with_confirm(
    ui: &mut Ui<'_>,
    plugin_id: &str,
    label: &str,
    variant: PluginUiButtonVariant,
    disabled: bool,
    confirm: Option<&str>,
    event_id: &str,
    payload: &serde_json::Value,
    out_action: &mut Option<PluginPageAction>,
) {
    let trig = styled_plugin_button(ui, label, variant, disabled);
    let Some(prompt) = confirm.map(str::trim).filter(|s| !s.is_empty()) else {
        if trig.clicked() {
            *out_action = Some(PluginPageAction::DispatchEvent {
                plugin_id: plugin_id.to_owned(),
                event_id: event_id.to_owned(),
                payload: payload.clone(),
            });
        }
        return;
    };
    if disabled {
        return;
    }
    let t = ui.theme();
    ui.popover(&trig)
        .side(Side::Bottom)
        .children(|ui| {
            ui.column()
                .w(240)
                .p(12)
                .gap(10)
                .bg(t.background)
                .children(|ui| {
                    ui.text(prompt).text_size(12.5);
                    ui.row().w_fill().justify_end().gap(6).children(|ui| {
                        if ui.button("取消").small().ghost().clicked() {
                            ui.close_popover();
                        }
                        let confirm_btn = ui.button("确认").small();
                        let confirmed = if variant == PluginUiButtonVariant::Danger {
                            confirm_btn.danger().clicked()
                        } else {
                            confirm_btn.primary().clicked()
                        };
                        if confirmed {
                            *out_action = Some(PluginPageAction::DispatchEvent {
                                plugin_id: plugin_id.to_owned(),
                                event_id: event_id.to_owned(),
                                payload: payload.clone(),
                            });
                            ui.close_popover();
                        }
                    });
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_task_list_node(
    plugin_id: &str,
    path_hash: u64,
    title: Option<&str>,
    empty_text: Option<&str>,
    show_finished: bool,
    max_items: usize,
    tasks: &[PluginTaskSummary],
    ui: &mut Ui<'_>,
    out_action: &mut Option<PluginPageAction>,
) {
    let t = ui.theme();
    let active_count = tasks
        .iter()
        .filter(|tk| matches!(tk.status, PluginTaskStatus::Queued | PluginTaskStatus::Running))
        .count();
    let finished_count = tasks.len().saturating_sub(active_count);
    let visible: Vec<&PluginTaskSummary> = tasks
        .iter()
        .filter(|tk| {
            show_finished
                || matches!(tk.status, PluginTaskStatus::Queued | PluginTaskStatus::Running)
        })
        .take(max_items)
        .collect();

    ui.column()
        .w_fill()
        .min_w(0)
        .p(12)
        .gap(8)
        .rounded(10)
        .bg(t.surface)
        .border(1, t.border)
        .children(|ui| {
            // Header sits directly on card surface (Winc no-grey-bar rule)
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(title.unwrap_or("后台任务")).text_size(13.0);
                if active_count > 0 {
                    ui.badge(format_args!("{active_count} 运行中"))
                        .tone(Tone::Accent);
                }
                ui.spacer();
                if finished_count > 0
                    && ui
                        .button("清理已完成")
                        .small()
                        .ghost()
                        .aria_label("清理已完成后台任务")
                        .clicked()
                {
                    *out_action =
                        Some(PluginPageAction::ClearFinishedTasks(plugin_id.to_owned()));
                }
            });

            if visible.is_empty() {
                ui.text(empty_text.unwrap_or("暂无后台任务"))
                    .text_size(12.0)
                    .muted();
            } else {
                for task in visible {
                    ui.key(("ptask", plugin_id, path_hash, task.id.as_str()), |ui| {
                        ui.separator();
                        ui.column().w_fill().min_w(0).gap(4).pt(4).children(|ui| {
                            ui.row().w_fill().min_w(0).gap(8).items_center().children(|ui| {
                                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                    ui.text(task.title.as_str())
                                        .text_size(12.5)
                                        .truncate();
                                });
                                let (st_label, st_tone) = match task.status {
                                    PluginTaskStatus::Queued => ("排队中", Tone::Neutral),
                                    PluginTaskStatus::Running => ("运行中", Tone::Accent),
                                    PluginTaskStatus::Done => ("已完成", Tone::Success),
                                    PluginTaskStatus::Error => ("失败", Tone::Danger),
                                    PluginTaskStatus::Cancelled => ("已取消", Tone::Neutral),
                                };
                                ui.badge(st_label).tone(st_tone);
                                if task.total > 0 {
                                    ui.text(format_args!("{}/{}", task.progress, task.total))
                                        .text_size(11.5)
                                        .tabular_nums(true)
                                        .muted();
                                }
                                if matches!(
                                    task.status,
                                    PluginTaskStatus::Queued | PluginTaskStatus::Running
                                ) && ui
                                    .button("取消")
                                    .small()
                                    .ghost()
                                    .danger()
                                    .aria_label(format_args!("取消任务 {}", task.title))
                                    .clicked()
                                {
                                    *out_action = Some(PluginPageAction::CancelTask {
                                        plugin_id: plugin_id.to_owned(),
                                        task_id: task.id.clone(),
                                    });
                                }
                            });
                            if task.total > 0 {
                                let frac =
                                    (task.progress as f64 / task.total as f64).clamp(0.0, 1.0);
                                ui.progress(frac);
                            }
                            if let Some(err) = task.error.as_deref().filter(|s| !s.is_empty()) {
                                ui.text(err).text_size(11.5).text_color(t.danger);
                            } else if !task.message.is_empty() {
                                ui.text(task.message.as_str()).text_size(11.5).muted();
                            }
                        });
                    });
                }
            }
        });
}

fn styled_plugin_button(
    ui: &mut Ui<'_>,
    label: &str,
    variant: PluginUiButtonVariant,
    disabled: bool,
) -> cpui::Response {
    let btn = ui.button(label).small().disabled(disabled);
    match variant {
        PluginUiButtonVariant::Primary => btn.primary().response(),
        PluginUiButtonVariant::Outline => btn.outline().response(),
        PluginUiButtonVariant::Ghost => btn.ghost().response(),
        PluginUiButtonVariant::Danger => btn.danger().response(),
    }
}
