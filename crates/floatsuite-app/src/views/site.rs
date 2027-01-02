//! Winc-style recursive Site Map view (`TabKind::SiteNode`) for `.floatsuite/site/**`.
//!
//! Strictly adheres to FloatSuite's Winc no-grey-bar rule: all headers, breadcrumbs, filter rows,
//! and sub-tabs sit directly on `t.background` separated by crisp `1px` dividers and hover fills.
//!
//! - Parent folders (`site/`, `<host>/`, `<port>/`, intermediate `<path>/`) render aggregated child
//!   folders & descendant endpoints with instant breadcrumb navigation and drill-down.
//! - Request-bearing / leaf folders render `{METHOD}.http` & `{METHOD}.resp` side-by-side (reusing
//!   the syntax-highlighted HTTP & Render inspector), plus matching `history.flow` captures,
//!   inline `notes.md`, structured `issues.jsonl`, and any extra user/plugin files in the folder.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cpui::accesskit::Role;
use cpui::{Color, IconName, Scrollbar, Sizing, Tone, Ui};
use floatsuite_core::site::{
    SiteCaptureMode, SiteChildSummary, SiteEndpointSummary, SiteNodeKind, SiteNodeSnapshot,
};
use floatsuite_plugin::{ActionTarget, ResolvedPluginMenuAction};

use crate::state::{FloatSuiteApp, PayloadViewMode, SiteViewSection, format_history_url};
use crate::views::file_editor::{
    AiContextAction, show_ai_context_submenu, show_http_pane_canvas_with_menu,
};
use crate::views::proxy::{DownstreamMenuSnapshot, show_downstream_forward_menu};
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::response_render::{
    RenderContextMenu, RenderViewAction, RenderViewConfig, show_rendered_response,
};
use crate::views::sidebar::icon_for_file;
use crate::views::webview_host::PreviewWebViewSlot;
use crate::views::{
    responsive_split_bounds, show_quiet_empty, status_tone, with_chrome_icons,
};

enum SiteAction {
    Navigate(PathBuf),
    Refresh,
    OpenScopeToml,
    OpenPath(PathBuf),
    OpenHttpInRepeater(PathBuf),
    SendSampleToRepeater,
    SendEndpointToRepeater(SiteEndpointSummary),
    ForwardSampleToDownstream(Option<String>),
    ForwardEndpointToDownstream(SiteEndpointSummary, Option<String>),
    ForwardHistoryToDownstream(i64, Option<String>),
    RunSamplePluginAction {
        target: ActionTarget,
        selection: Option<String>,
        inv: PluginMenuInvocation,
    },
    RunEndpointPluginAction {
        ep: SiteEndpointSummary,
        inv: PluginMenuInvocation,
    },
    RunHistoryPluginAction {
        row_id: i64,
        inv: PluginMenuInvocation,
    },
    CopyHistoryCurl(i64),
    ImportHistory(bool),
    AddManualTarget(String),
    ToggleGroupByApex(bool),
    SelectSection(SiteViewSection),
    SelectMethod(String),
    SetRespMode(PayloadViewMode),
    SaveNotes,
    OpenNotesTab(PathBuf),
    AddIssue {
        severity: String,
        title: String,
        detail: String,
    },
    SendHistoryToRepeater(i64),
    FilterInHistory(String),
    AskAi(PathBuf),
    AiSampleAction(AiContextAction),
    AiEndpointAction {
        ep: SiteEndpointSummary,
        ai: AiContextAction,
    },
    AiHistoryAction {
        row_id: i64,
        ai: AiContextAction,
    },
    CopyText(String),
    OpenInBrowser(String),
    ToggleExternalResources(bool),
}

/// Renders one open recursive `.floatsuite/site/**` tab (`TabKind::SiteNode`).
pub fn show_site_node_view(app: &mut FloatSuiteApp, tab_id: u64, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let ws_history_db = app.workspace.as_ref().map(|ws| ws.history_db_path());
    let ws_site_scope = app.workspace.as_ref().map(|ws| ws.site_scope_path());
    let allow_external = app.preview_allow_external;
    let native_webview_available = app.preview_webview.is_available(ui);
    let site_row_plugin_actions = app.plugin_actions_for_target(ActionTarget::History);
    let site_req_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryRequest);
    let site_resp_plugin_actions = app.plugin_actions_for_target(ActionTarget::HistoryResponse);
    let downstream_menu = app.proxy.downstream_menu_snapshot();
    let mut action: Option<SiteAction> = None;
    let mut webview_slot: Option<PreviewWebViewSlot> = None;

    {
        let clipboard = &app.clipboard;
        let Some(st) = app.site_tabs.get_mut(&tab_id) else {
            return;
        };
        st.sync_selected_method_views();

        ui.column().fill().min_w(0).bg(t.background).children(|ui| {
            // 1. Single-row top header: scrollable clickable URI breadcrumb + quiet chrome actions
            let node_path = st.path.clone();
            let loading = st.loading;
            let snap_opt = st.snapshot.clone();

            ui.row()
                .w_fill()
                .min_w(0)
                .h(40)
                .px(14)
                .gap(6)
                .items_center()
                .overflow_hidden()
                .children(|ui| {
                    ui.icon(IconName::Globe).size(14).text_color(t.accent);
                    ui.scroll()
                        .w(Sizing::Grow(1.0))
                        .min_w(0)
                        .h(28)
                        .flex_row()
                        .scrollbar(Scrollbar::Never)
                        .children(|ui| {
                            ui.row().h(28).gap(6).items_center().children(|ui| {
                                if let Some(snap) = snap_opt.as_ref() {
                                    let last_idx = snap.breadcrumbs.len().saturating_sub(1);
                                    ui.breadcrumb().children(|b| {
                                        for (idx, (label, crumb_path)) in
                                            snap.breadcrumbs.iter().enumerate()
                                        {
                                            if idx == last_idx {
                                                b.current(label.as_str());
                                            } else if b
                                                .item(label.as_str())
                                                .aria_label(format_args!(
                                                    "跳转到站点层级 {label}"
                                                ))
                                                .clicked()
                                            {
                                                action =
                                                    Some(SiteAction::Navigate(crumb_path.clone()));
                                            }
                                        }
                                    });
                                    if let SiteNodeKind::Port { port, .. } = &snap.kind {
                                        let scheme = snap
                                            .meta
                                            .as_ref()
                                            .filter(|m| !m.scheme.is_empty())
                                            .map(|m| m.scheme.as_str())
                                            .unwrap_or(if *port == 443 { "https" } else { "http" });
                                        ui.badge(format_args!("{scheme} :{port}"))
                                            .tone(Tone::Neutral);
                                    }
                                } else {
                                    let fallback = node_path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "site".to_owned());
                                    ui.text(fallback).text_size(13.0).font_semibold();
                                }
                            });
                        });

                    if let Some(snap) = snap_opt.as_ref()
                        && matches!(snap.kind, SiteNodeKind::Root)
                    {
                        let mode_label = match snap.scope.mode {
                            SiteCaptureMode::InScope => {
                                if snap.scope.include.is_empty() {
                                    "Scope 未配置"
                                } else {
                                    "仅 Scope 内"
                                }
                            }
                            SiteCaptureMode::All => "全部自动收录",
                            SiteCaptureMode::Manual => "仅手动收录",
                        };
                        if ui
                            .button(format_args!("Scope: {mode_label}"))
                            .icon(IconName::Settings)
                            .small()
                            .ghost()
                            .aria_label("编辑站点 Scope 配置")
                            .tooltip("编辑 .floatsuite/site/scope.toml")
                            .clicked()
                        {
                            action = Some(SiteAction::OpenScopeToml);
                        }
                    }

                    with_chrome_icons(ui, |ui| {
                        if let Some(snap) = snap_opt.as_ref() {
                            let host_for_hist = match &snap.kind {
                                SiteNodeKind::Host { host }
                                | SiteNodeKind::Port { host, .. }
                                | SiteNodeKind::Path { host, .. } => Some(host.clone()),
                                SiteNodeKind::Root => None,
                            };
                            if let Some(host) = host_for_hist
                                && ui
                                    .button("在 History 筛选")
                                    .icon(IconName::History)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("在 History 中筛选此站点")
                                    .tooltip(format_args!("在 history.flow 中筛选 {host}"))
                                    .clicked()
                            {
                                action = Some(SiteAction::FilterInHistory(host));
                            }
                        }

                        if ui
                            .button("发给 AI 分析")
                            .icon(IconName::Sparkle)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("让 AI 分析当前站点节点")
                            .tooltip("在 AI 助手中分析此站点目录与接口")
                            .clicked()
                        {
                            action = Some(SiteAction::AskAi(node_path.clone()));
                        }

                        if ws_site_scope.is_some()
                            && ui
                                .button("Scope 配置")
                                .icon(IconName::FileConfig)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("打开 scope.toml")
                                .tooltip("打开 .floatsuite/site/scope.toml")
                                .clicked()
                        {
                            action = Some(SiteAction::OpenScopeToml);
                        }

                        if ui
                            .button("刷新")
                            .icon(IconName::Refresh)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("刷新站点视图")
                            .tooltip("重新扫描当前站点目录")
                            .clicked()
                        {
                            action = Some(SiteAction::Refresh);
                        }
                    });
                });
            ui.separator();

            let Some(snap) = snap_opt else {
                ui.column().fill().center().children(|ui| {
                    show_quiet_empty(
                        ui,
                        IconName::Globe,
                        if loading {
                            "正在加载站点目录…"
                        } else {
                            "站点目录为空"
                        },
                    );
                });
                return;
            };

            // 2. Slim sub-section bar (directly on `t.background`, no grey band)
            let has_children = !snap.direct_children.is_empty()
                || !snap.descendant_endpoints.is_empty()
                || snap.own_methods.is_empty();
            let has_own_endpoint = !snap.own_methods.is_empty();
            let history_count = snap.matching_history.len();
            let issue_count = snap.issues.len();
            let extra_count = snap.extra_files.len();
            let has_notes = snap
                .notes_content
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || st.notes_dirty;

            ui.flow()
                .w_fill()
                .min_w(0)
                .min_h(34)
                .px(12)
                .py(4)
                .gap_x(4)
                .gap_y(4)
                .items_center()
                .children(|ui| {
                    if has_children {
                        let count = if !snap.descendant_endpoints.is_empty() {
                            snap.descendant_endpoints.len()
                        } else {
                            snap.direct_children.len()
                        };
                        if count > 0 {
                            render_section_tab(
                                ui,
                                format_args!("子层级 ({count})"),
                                st.section == SiteViewSection::Children,
                                is_dark,
                                SiteViewSection::Children,
                                &mut action,
                            );
                        } else {
                            render_section_tab(
                                ui,
                                "子层级",
                                st.section == SiteViewSection::Children,
                                is_dark,
                                SiteViewSection::Children,
                                &mut action,
                            );
                        }
                    }
                    if has_own_endpoint {
                        render_section_tab(
                            ui,
                            format_args!("请求与响应 ({})", snap.own_methods.len()),
                            st.section == SiteViewSection::Endpoint,
                            is_dark,
                            SiteViewSection::Endpoint,
                            &mut action,
                        );
                    }
                    if history_count > 0 {
                        render_section_tab(
                            ui,
                            format_args!("历史 ({history_count})"),
                            st.section == SiteViewSection::History,
                            is_dark,
                            SiteViewSection::History,
                            &mut action,
                        );
                    }
                    if issue_count > 0 {
                        render_section_tab(
                            ui,
                            format_args!("发现 ({issue_count})"),
                            st.section == SiteViewSection::Issues,
                            is_dark,
                            SiteViewSection::Issues,
                            &mut action,
                        );
                    } else {
                        render_section_tab(
                            ui,
                            "发现",
                            st.section == SiteViewSection::Issues,
                            is_dark,
                            SiteViewSection::Issues,
                            &mut action,
                        );
                    }
                    let notes_label = if st.notes_dirty {
                        "笔记 •"
                    } else if has_notes {
                        "笔记 ✓"
                    } else {
                        "笔记"
                    };
                    render_section_tab(
                        ui,
                        notes_label,
                        st.section == SiteViewSection::Notes,
                        is_dark,
                        SiteViewSection::Notes,
                        &mut action,
                    );
                    if extra_count > 0 {
                        render_section_tab(
                            ui,
                            format_args!("其他文件 ({extra_count})"),
                            st.section == SiteViewSection::Files,
                            is_dark,
                            SiteViewSection::Files,
                            &mut action,
                        );
                    } else {
                        render_section_tab(
                            ui,
                            "其他文件",
                            st.section == SiteViewSection::Files,
                            is_dark,
                            SiteViewSection::Files,
                            &mut action,
                        );
                    }

                    if loading {
                        ui.text("同步中…").text_size(11.0).muted();
                    }
                });
            ui.separator();

            // 3. Active section body
            match st.section {
                SiteViewSection::Children => {
                    show_children_section(
                        ui,
                        st,
                        &snap,
                        is_dark,
                        &site_row_plugin_actions,
                        &downstream_menu,
                        &mut action,
                    );
                }
                SiteViewSection::Endpoint => {
                    webview_slot = show_endpoint_section(
                        ui,
                        st,
                        &snap,
                        clipboard,
                        allow_external,
                        native_webview_available,
                        is_dark,
                        &site_req_plugin_actions,
                        &site_resp_plugin_actions,
                        &downstream_menu,
                        &mut action,
                    );
                }
                SiteViewSection::History => {
                    show_history_section(
                        ui,
                        &snap,
                        &site_row_plugin_actions,
                        &downstream_menu,
                        &mut action,
                    );
                }
                SiteViewSection::Notes => {
                    show_notes_section(ui, st, &snap, &mut action);
                }
                SiteViewSection::Issues => {
                    show_issues_section(ui, st, &snap, is_dark, &mut action);
                }
                SiteViewSection::Files => {
                    show_extra_files_section(
                        ui,
                        &snap,
                        ws_history_db.as_deref(),
                        &mut action,
                    );
                }
            }
        });
    }

    if webview_slot.is_some() {
        app.preview_webview_slot = webview_slot;
    }

    if let Some(act) = action {
        match act {
            SiteAction::Navigate(path) => app.navigate_site_tab(tab_id, path),
            SiteAction::Refresh => app.refresh_site_node_tab(tab_id),
            SiteAction::OpenScopeToml => {
                if let Some(p) = ws_site_scope {
                    app.open_file_tab(p);
                }
            }
            SiteAction::OpenPath(p) => app.open_path(p),
            SiteAction::OpenHttpInRepeater(p) => app.open_repeater_file(p),
            SiteAction::SendSampleToRepeater => app.send_site_sample_to_repeater(tab_id),
            SiteAction::SendEndpointToRepeater(ep) => app.send_site_endpoint_to_repeater(ep),
            SiteAction::ForwardSampleToDownstream(ds) => {
                app.forward_site_sample_to_downstream(tab_id, ds.as_deref());
            }
            SiteAction::ForwardEndpointToDownstream(ep, ds) => {
                app.forward_site_endpoint_to_downstream(ep, ds.as_deref());
            }
            SiteAction::ForwardHistoryToDownstream(id, ds) => {
                app.forward_history_item_to_downstream(id, ds.as_deref());
            }
            SiteAction::RunSamplePluginAction {
                target,
                selection,
                inv,
            } => app.trigger_site_sample_plugin_action(
                tab_id,
                target,
                selection,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
            SiteAction::RunEndpointPluginAction { ep, inv } => app
                .trigger_site_endpoint_plugin_action(
                    ep,
                    ActionTarget::History,
                    inv.plugin_id,
                    inv.plugin_name,
                    inv.action_id,
                    inv.action_title,
                ),
            SiteAction::RunHistoryPluginAction { row_id, inv } => app
                .trigger_history_plugin_action(
                    row_id,
                    ActionTarget::History,
                    None,
                    inv.plugin_id,
                    inv.plugin_name,
                    inv.action_id,
                    inv.action_title,
                ),
            SiteAction::CopyHistoryCurl(id) => app.copy_history_curl(id, ui),
            SiteAction::ImportHistory(all_non_static) => {
                app.import_history_to_site(all_non_static);
            }
            SiteAction::AddManualTarget(raw) => app.add_manual_site_target(tab_id, &raw),
            SiteAction::ToggleGroupByApex(grouped) => {
                if let Some(st) = app.site_tabs.get_mut(&tab_id) {
                    st.group_by_apex = grouped;
                }
            }
            SiteAction::SelectSection(sec) => {
                if let Some(st) = app.site_tabs.get_mut(&tab_id) {
                    st.section = sec;
                }
            }
            SiteAction::SelectMethod(method) => {
                if let Some(st) = app.site_tabs.get_mut(&tab_id) {
                    st.selected_method = method;
                    st.cached_sample_key = None;
                    st.sync_selected_method_views();
                }
            }
            SiteAction::SetRespMode(mode) => {
                if let Some(st) = app.site_tabs.get_mut(&tab_id) {
                    st.resp_mode = mode;
                    st.cached_sample_key = None;
                    st.sync_selected_method_views();
                }
            }
            SiteAction::SaveNotes => app.save_site_node_notes(tab_id),
            SiteAction::OpenNotesTab(path) => {
                if !path.exists() {
                    let _ = floatsuite_core::site::write_site_notes(
                        path.parent().unwrap_or(&path),
                        "",
                    );
                }
                app.open_file_tab(path);
            }
            SiteAction::AddIssue {
                severity,
                title,
                detail,
            } => app.add_site_node_issue(tab_id, severity, title, detail),
            SiteAction::SendHistoryToRepeater(id) => app.send_history_to_repeater(id),
            SiteAction::FilterInHistory(host) => {
                app.history.filter.search = host;
                app.open_history_tab();
                app.active_history_req_id =
                    app.backend.query_history(app.history.filter.clone());
            }
            SiteAction::AskAi(path) => app.ask_ai_about_site_node(&path),
            SiteAction::AiSampleAction(ai) => app.trigger_site_sample_ai_action(tab_id, ai),
            SiteAction::AiEndpointAction { ep, ai } => app.trigger_site_endpoint_ai_action(ep, ai),
            SiteAction::AiHistoryAction { row_id, ai } => app.trigger_history_ai_action(row_id, ai),
            SiteAction::CopyText(text) => {
                app.clipboard.write_text(ui, &text);
                app.set_status_message("已复制到剪贴板");
            }
            SiteAction::OpenInBrowser(base_url) => {
                app.open_site_url_in_browser(base_url);
            }
            SiteAction::ToggleExternalResources(allow) => {
                app.preview_allow_external = allow;
            }
        }
    }
}

fn render_section_tab(
    ui: &mut Ui<'_>,
    label: impl std::fmt::Display,
    active: bool,
    is_dark: bool,
    target: SiteViewSection,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    let active_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.11 });
    ui.row()
        .rounded(6)
        .when(active, |r| r.bg(active_bg))
        .children(|ui| {
            if active {
                let mut active_t = ui.theme();
                active_t.foreground = t.accent;
                ui.with_theme(active_t, |ui| {
                    if ui.button(label).small().ghost().clicked() {
                        *action = Some(SiteAction::SelectSection(target));
                    }
                });
            } else if ui.button(label).small().ghost().clicked() {
                *action = Some(SiteAction::SelectSection(target));
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn show_children_section(
    ui: &mut Ui<'_>,
    st: &mut crate::state::SiteNodeTabState,
    snap: &Arc<SiteNodeSnapshot>,
    is_dark: bool,
    row_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    let is_root = matches!(snap.kind, SiteNodeKind::Root);
    let avail_w = ui.available_width();
    let filter_w = if avail_w < 520.0 { 170.0 } else { 240.0 };

    // Filter + quick toolbar row directly on `t.background` (wraps cleanly when narrow)
    ui.flow()
        .w_fill()
        .min_w(0)
        .px(14)
        .py(8)
        .gap_x(8)
        .gap_y(6)
        .items_center()
        .children(|ui| {
            ui.text_input(&mut st.filter_query)
                .placeholder("筛选 Host / 端口 / 路径 / 方法 / 状态码…")
                .w(filter_w)
                .aria_label("站点树筛选");

            if is_root {
                let mut grouped = st.group_by_apex;
                if ui
                    .segmented(&mut grouped)
                    .small()
                    .aria_label("站点分组方式")
                    .children(|g| {
                        g.item(true, "按主域分组");
                        g.item(false, "平铺站点");
                    })
                {
                    *action = Some(SiteAction::ToggleGroupByApex(grouped));
                }

                if ui
                    .button("从 History 导入")
                    .icon(IconName::History)
                    .small()
                    .ghost()
                    .aria_label("从 History 导入站点")
                    .tooltip("将 history.flow 中的全部历史流量按 host/port/path 收录到 site")
                    .clicked()
                {
                    *action = Some(SiteAction::ImportHistory(false));
                }
                if ui
                    .button("添加目标")
                    .icon(IconName::Plus)
                    .small()
                    .outline()
                    .aria_label("手动添加站点目标")
                    .clicked()
                {
                    st.add_target_open = !st.add_target_open;
                    st.add_target_error = None;
                }
            }
        });

    if st.add_target_open {
        ui.row()
            .w_fill()
            .min_w(0)
            .px(14)
            .pb(8)
            .gap(6)
            .items_center()
            .children(|ui| {
                let inp = ui
                    .text_input(&mut st.add_target_input)
                    .placeholder("输入 URL 或 Host，如 https://api.example.com:8443/v1/login 或 10.66.66.2:32772")
                    .w_fill()
                    .aria_label("新增站点目标输入")
                    .response();
                let submit = inp.submitted()
                    || ui
                        .button("添加")
                        .small()
                        .primary()
                        .aria_label("确认添加站点目标")
                        .clicked();
                if submit {
                    *action = Some(SiteAction::AddManualTarget(st.add_target_input.clone()));
                }
                if ui.button("取消").small().ghost().clicked() {
                    st.add_target_open = false;
                    st.add_target_error = None;
                }
            });
        if let Some(err) = st.add_target_error.as_deref() {
            ui.row().w_fill().min_w(0).px(14).pb(6).children(|ui| {
                ui.text(err).text_size(11.5).text_color(t.danger);
            });
        }
    }
    ui.separator();

    if snap.direct_children.is_empty() && snap.descendant_endpoints.is_empty() {
        ui.column().fill().min_w(0).center().gap(10).children(|ui| {
            show_quiet_empty(
                ui,
                IconName::Globe,
                if is_root {
                    "暂无已收录站点（可在 History 右键「收录到 Site」，或点击下方一键导入）"
                } else {
                    "当前目录下暂无子层级或端点"
                },
            );
            if is_root {
                ui.row().gap(8).items_center().children(|ui| {
                    if ui
                        .button("从 History 导入全部流量")
                        .icon(IconName::History)
                        .small()
                        .primary()
                        .clicked()
                    {
                        *action = Some(SiteAction::ImportHistory(false));
                    }
                    if ui
                        .button("配置 scope.toml")
                        .icon(IconName::Settings)
                        .small()
                        .outline()
                        .clicked()
                    {
                        *action = Some(SiteAction::OpenScopeToml);
                    }
                });
            }
        });
        return;
    }

    // Memoized child/endpoint filtering & apex grouping (zero allocations on steady frames)
    let filter_trimmed = st.filter_query.trim();
    let filter_hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        filter_trimmed.hash(&mut h);
        h.finish()
    };
    let filter_key = (
        Arc::as_ptr(snap) as usize,
        filter_hash,
        filter_trimmed.len(),
        st.group_by_apex,
    );
    if st.cached_children_filter_key != Some(filter_key) {
        let q = filter_trimmed.to_ascii_lowercase();
        let child_indices: Vec<usize> = snap
            .direct_children
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                if q.is_empty() {
                    return true;
                }
                c.name.to_ascii_lowercase().contains(&q)
                    || c.apex_domain
                        .as_deref()
                        .is_some_and(|a| a.to_ascii_lowercase().contains(&q))
                    || c.methods.iter().any(|m| m.to_ascii_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        let ep_indices: Vec<usize> = snap
            .descendant_endpoints
            .iter()
            .enumerate()
            .filter(|(_, ep)| {
                if q.is_empty() {
                    return true;
                }
                ep.host.to_ascii_lowercase().contains(&q)
                    || ep.url_path.to_ascii_lowercase().contains(&q)
                    || ep.port.to_string().contains(&q)
                    || ep.status_code.to_string().contains(&q)
                    || ep.methods.iter().any(|m| m.to_ascii_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        let apex_groups: Vec<(String, Vec<usize>)> = if is_root && st.group_by_apex {
            let mut by_apex: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for &idx in &child_indices {
                let child = &snap.direct_children[idx];
                let key = child
                    .apex_domain
                    .as_deref()
                    .unwrap_or(child.name.as_str())
                    .to_owned();
                by_apex.entry(key).or_default().push(idx);
            }
            by_apex.into_iter().collect()
        } else {
            Vec::new()
        };
        st.cached_filtered_child_indices = child_indices;
        st.cached_filtered_endpoint_indices = ep_indices;
        st.cached_apex_groups = apex_groups;
        st.cached_children_filter_key = Some(filter_key);
    }

    let child_len = st.cached_filtered_child_indices.len();
    let ep_len = st.cached_filtered_endpoint_indices.len();

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .px(14)
        .py(10)
        .gap(12)
        .children(|ui| {
            // Direct child folders section
            if child_len > 0 {
                let heading_prefix = match snap.kind {
                    SiteNodeKind::Root => "站点 / Host",
                    SiteNodeKind::Host { .. } => "端口",
                    SiteNodeKind::Port { .. } | SiteNodeKind::Path { .. } => "直接子路径",
                };
                ui.text(format_args!("{heading_prefix} ({child_len})"))
                    .text_size(11.5)
                    .font_semibold()
                    .muted();
                let mut scroll = ui.scroll().w_fill().min_w(0);
                if ep_len == 0 {
                    scroll = scroll.h(Sizing::Grow(1.0)).min_h(0);
                } else {
                    scroll = scroll.max_h(240.0);
                }
                scroll.children(|ui| {
                    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                        if is_root && st.group_by_apex {
                            for (apex, group) in &st.cached_apex_groups {
                                if group.len() > 1 {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .pt(4)
                                        .gap(6)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(apex.as_str()).text_size(11.5).font_semibold();
                                            ui.text(format_args!("· {} 个子域", group.len()))
                                                .text_size(11.0)
                                                .muted();
                                        });
                                }
                                for &idx in group {
                                    let child = &snap.direct_children[idx];
                                    render_child_folder_row(ui, child, &snap.kind, is_dark, action);
                                }
                            }
                        } else {
                            for &idx in &st.cached_filtered_child_indices {
                                let child = &snap.direct_children[idx];
                                render_child_folder_row(ui, child, &snap.kind, is_dark, action);
                            }
                        }
                    });
                });
            }

            // Virtualized aggregated descendant endpoints list
            if ep_len > 0 {
                ui.row().w_fill().min_w(0).items_center().gap(8).children(|ui| {
                    ui.text(format_args!(
                        "子层级全部端点 ({}{})",
                        ep_len,
                        if snap.truncated_descendants { "+" } else { "" }
                    ))
                    .text_size(11.5)
                    .font_semibold()
                    .muted();
                });
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .h(Sizing::Grow(1.0))
                    .min_h(90.0)
                    .children(|ui| {
                        ui.list(ep_len)
                            .row_height(30.0)
                            .fill()
                            .show(|ui, row_i| {
                                let ep_idx = st.cached_filtered_endpoint_indices[row_i];
                                let ep = &snap.descendant_endpoints[ep_idx];
                                render_endpoint_row(
                                    ui,
                                    ep,
                                    is_root,
                                    is_dark,
                                    row_plugin_actions,
                                    downstreams,
                                    action,
                                );
                            });
                    });
            }
        });
}

fn render_child_folder_row(
    ui: &mut Ui<'_>,
    child: &SiteChildSummary,
    parent_kind: &SiteNodeKind,
    is_dark: bool,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    let icon = match parent_kind {
        SiteNodeKind::Root => IconName::Globe,
        _ => IconName::Folder,
    };
    struct ChildDisplayName<'a> {
        parent_kind: &'a SiteNodeKind,
        scheme: Option<&'a str>,
        name: &'a str,
    }
    impl std::fmt::Display for ChildDisplayName<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self.parent_kind {
                SiteNodeKind::Host { .. } => {
                    if let Some(scheme) = self.scheme {
                        write!(f, "{scheme} :{}", self.name)
                    } else {
                        write!(f, ":{}", self.name)
                    }
                }
                SiteNodeKind::Port { .. } | SiteNodeKind::Path { .. } => {
                    write!(f, "/{}", self.name)
                }
                SiteNodeKind::Root => f.write_str(self.name),
            }
        }
    }
    let display_name = ChildDisplayName {
        parent_kind,
        scheme: child.scheme.as_deref(),
        name: child.name.as_str(),
    };
    let mut clicked = false;
    ui.key(("site_child", &child.path), |ui| {
        ui.stack()
            .w_fill()
            .min_w(0)
            .h(34)
            .rounded(7)
            .overflow_hidden()
            .hover(|s| s.bg(t.muted))
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h_fill()
                    .px(10)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        ui.icon(icon).size(14).text_color(t.muted_foreground);
                        ui.row()
                            .w(Sizing::Grow(1.0))
                            .h_fill()
                            .min_w(0)
                            .items_center()
                            .overflow_hidden()
                            .children(|ui| {
                                ui.text(display_name)
                                    .text_size(12.5)
                                    .mono()
                                    .truncate();
                            });
                        for m in child.methods.iter().take(4) {
                            render_method_chip(ui, m, is_dark);
                        }
                        if child.issue_count > 0 {
                            ui.badge(format_args!("{} 发现", child.issue_count))
                                .warning();
                        }
                        if child.has_notes {
                            ui.icon(IconName::FileText)
                                .size(12)
                                .text_color(t.muted_foreground);
                        }
                        if child.extra_file_count > 0 {
                            ui.text(format_args!("+{} 文件", child.extra_file_count))
                                .text_size(10.5)
                                .muted();
                        }
                        if let Some(code) = child.latest_status {
                            ui.badge(format_args!("{code}")).tone(status_tone(code));
                        }
                        ui.text(format_args!("{} 端点", child.endpoint_count))
                            .text_size(11.0)
                            .muted()
                            .tabular_nums(true);
                        ui.icon(IconName::ChevronRight)
                            .size(13)
                            .text_color(t.muted_foreground);
                    });
                let hit = ui
                    .canvas(Sizing::FILL, Sizing::FILL)
                    .aria_role(Role::Button)
                    .aria_label(format_args!("进入站点目录 {}", child.name))
                    .paint(|_| {});
                if hit.clicked() {
                    clicked = true;
                }
            });
    });
    if clicked {
        *action = Some(SiteAction::Navigate(child.path.clone()));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_endpoint_row(
    ui: &mut Ui<'_>,
    ep: &SiteEndpointSummary,
    show_host: bool,
    is_dark: bool,
    row_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    struct EndpointTargetDisplay<'a> {
        show_host: bool,
        host: &'a str,
        port: u16,
        url_path: &'a str,
    }
    impl std::fmt::Display for EndpointTargetDisplay<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            if self.show_host {
                write!(f, "{}:{}{}", self.host, self.port, self.url_path)
            } else {
                f.write_str(self.url_path)
            }
        }
    }
    let display_target = EndpointTargetDisplay {
        show_host,
        host: ep.host.as_str(),
        port: ep.port,
        url_path: ep.url_path.as_str(),
    };
    let mut clicked = false;
    ui.key(("site_ep", &ep.dir_path), |ui| {
        ui.stack()
            .w_fill()
            .min_w(0)
            .h(30)
            .rounded(6)
            .overflow_hidden()
            .hover(|s| s.bg(t.muted))
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h_fill()
                    .px(8)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        for m in ep.methods.iter().take(3) {
                            render_method_chip(ui, m, is_dark);
                        }
                        ui.row()
                            .w(Sizing::Grow(1.0))
                            .h_fill()
                            .min_w(0)
                            .items_center()
                            .overflow_hidden()
                            .children(|ui| {
                                ui.text(format_args!("{display_target}"))
                                    .text_size(12.0)
                                    .mono()
                                    .truncate();
                            });
                        if ep.issue_count > 0 {
                            ui.badge(format_args!("{} 发现", ep.issue_count))
                                .warning();
                        }
                        if ep.has_notes {
                            ui.icon(IconName::FileText)
                                .size(12)
                                .text_color(t.muted_foreground);
                        }
                        if ep.extra_file_count > 0 {
                            ui.text(format_args!("+{}", ep.extra_file_count))
                                .text_size(10.5)
                                .muted();
                        }
                        if ep.status_code > 0 {
                            ui.badge(format_args!("{}", ep.status_code))
                                .tone(status_tone(ep.status_code));
                        }
                        if ep.response_len > 0 {
                            ui.text(ByteSizeDisplay(ep.response_len))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                        }
                        if ep.duration_ms > 0 {
                            ui.text(format_args!("{}ms", ep.duration_ms))
                                .text_size(11.0)
                                .muted()
                                .tabular_nums(true);
                        }
                    });
                let hit = ui
                    .canvas(Sizing::FILL, Sizing::FILL)
                    .aria_role(Role::Button)
                    .aria_label(format_args!("打开端点 {display_target}"))
                    .paint(|_| {});
                if hit.clicked() {
                    clicked = true;
                }
                ui.context_menu(&hit).children(|ui| {
                    if ui
                        .menu_item("保存为 Request")
                        .icon(IconName::Send)
                        .clicked()
                    {
                        *action = Some(SiteAction::SendEndpointToRepeater(ep.clone()));
                    }
                    if let Some(ds) = show_downstream_forward_menu(ui, downstreams) {
                        *action =
                            Some(SiteAction::ForwardEndpointToDownstream(ep.clone(), ds));
                    }
                    if ui.menu_item("查看报文").icon(IconName::Eye).clicked() {
                        *action = Some(SiteAction::Navigate(ep.dir_path.clone()));
                    }
                    if let Some(fid) = ep.flow_id
                        && ui.menu_item("复制为 curl").icon(IconName::Copy).clicked()
                    {
                        *action = Some(SiteAction::CopyHistoryCurl(fid));
                    }
                    if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                        let scheme = if ep.scheme.is_empty() {
                            if ep.port == 443 { "https" } else { "http" }
                        } else {
                            ep.scheme.as_str()
                        };
                        let default_port = (scheme == "http" && ep.port == 80)
                            || (scheme == "https" && ep.port == 443);
                        let url = if default_port {
                            format!("{scheme}://{}{}", ep.host, ep.url_path)
                        } else {
                            format!("{scheme}://{}:{}{}", ep.host, ep.port, ep.url_path)
                        };
                        *action = Some(SiteAction::CopyText(url));
                    }
                    if let Some(inv) = show_plugin_menu_items(
                        ui,
                        ActionTarget::History,
                        row_plugin_actions,
                        false,
                        true,
                    ) {
                        *action = Some(SiteAction::RunEndpointPluginAction {
                            ep: ep.clone(),
                            inv,
                        });
                    }
                    if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
                        *action = Some(SiteAction::AiEndpointAction { ep: ep.clone(), ai });
                    }
                });
            });
    });
    if clicked {
        *action = Some(SiteAction::Navigate(ep.dir_path.clone()));
    }
}

fn render_method_chip(ui: &mut Ui<'_>, method: &str, is_dark: bool) {
    let (bg, fg) = match method {
        "GET" => (
            Color::hex(0x2563eb).alpha(if is_dark { 0.24 } else { 0.11 }),
            if is_dark {
                Color::hex(0x60a5fa)
            } else {
                Color::hex(0x1d4ed8)
            },
        ),
        "POST" => (
            Color::hex(0x16a34a).alpha(if is_dark { 0.24 } else { 0.11 }),
            if is_dark {
                Color::hex(0x4ade80)
            } else {
                Color::hex(0x15803d)
            },
        ),
        "PUT" | "PATCH" => (
            Color::hex(0xd97706).alpha(if is_dark { 0.24 } else { 0.11 }),
            if is_dark {
                Color::hex(0xfbbf24)
            } else {
                Color::hex(0xb45309)
            },
        ),
        "DELETE" => (
            Color::hex(0xdc2626).alpha(if is_dark { 0.24 } else { 0.11 }),
            if is_dark {
                Color::hex(0xf87171)
            } else {
                Color::hex(0xb91c1c)
            },
        ),
        _ => (
            Color::hex(0x64748b).alpha(if is_dark { 0.24 } else { 0.12 }),
            if is_dark {
                Color::hex(0xcbd5e1)
            } else {
                Color::hex(0x475569)
            },
        ),
    };
    ui.row()
        .px(5)
        .py(1)
        .rounded(4)
        .bg(bg)
        .children(|ui| {
            ui.text(method)
                .text_size(10.0)
                .font_semibold()
                .mono()
                .text_color(fg);
        });
}

#[allow(clippy::too_many_arguments)]
fn show_endpoint_section(
    ui: &mut Ui<'_>,
    st: &mut crate::state::SiteNodeTabState,
    snap: &SiteNodeSnapshot,
    clipboard: &crate::clipboard::Clipboard,
    allow_external: bool,
    native_webview_available: bool,
    is_dark: bool,
    req_plugin_actions: &[ResolvedPluginMenuAction],
    resp_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<SiteAction>,
) -> Option<PreviewWebViewSlot> {
    let t = ui.theme();
    if snap.own_methods.is_empty() {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(ui, IconName::Send, "此目录下暂无请求/响应文件（.http / .resp）");
        });
        return None;
    }

    let sample = snap
        .own_methods
        .iter()
        .find(|m| m.method == st.selected_method)
        .unwrap_or(&snap.own_methods[0]);

    // Method selector + status + Repeater shortcut bar (pure `t.background`, no grey bar)
    ui.flow()
        .w_fill()
        .min_w(0)
        .px(14)
        .py(7)
        .gap_x(6)
        .gap_y(5)
        .items_center()
        .children(|ui| {
            for m in &snap.own_methods {
                let active = m.method == sample.method;
                let active_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.12 });
                ui.row()
                    .rounded(6)
                    .when(active, |r| r.bg(active_bg))
                    .children(|ui| {
                        if ui
                            .button(m.method.as_str())
                            .small()
                            .ghost()
                            .aria_label(format_args!("切换方法 {}", m.method))
                            .clicked()
                        {
                            *action = Some(SiteAction::SelectMethod(m.method.clone()));
                        }
                    });
            }
            if sample.meta.status_code > 0 {
                ui.badge(format_args!("{}", sample.meta.status_code))
                    .tone(status_tone(sample.meta.status_code));
            }
            if sample.meta.duration_ms > 0 {
                ui.text(format_args!("{} ms", sample.meta.duration_ms))
                    .text_size(11.5)
                    .muted()
                    .tabular_nums(true);
            }
            if sample.meta.response_len > 0 {
                ui.text(ByteSizeDisplay(sample.meta.response_len))
                    .text_size(11.5)
                    .muted()
                    .tabular_nums(true);
            }
            if let Some(http_path) = sample.http_path.as_ref()
                && ui
                    .button("在 Request 中打开")
                    .icon(IconName::Send)
                    .small()
                    .outline()
                    .aria_label("在 Request 中打开此端点")
                    .clicked()
            {
                *action = Some(SiteAction::OpenHttpInRepeater(http_path.clone()));
            }
        });
    ui.separator();

    // Draggable Request / Response split pane
    let avail_w = ui.available_width();
    let (mut split_w, min_pane, max_first) = responsive_split_bounds(avail_w, st.split_ratio);
    let before_w = split_w;
    let mut webview_slot = None;

    ui.row().fill().min_w(0).children(|ui| {
        ui.resizable(&mut split_w)
            .min(min_pane)
            .max(max_first)
            .min_rest(min_pane)
            .first(|ui| {
                // Request pane
                ui.column().fill().min_w(0).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(32)
                        .px(12)
                        .gap(6)
                        .items_center()
                        .overflow_hidden()
                        .children(|ui| {
                            ui.text("Request").text_size(11.5).font_semibold().muted();
                            ui.spacer();
                            with_chrome_icons(ui, |ui| {
                                if ui
                                    .button("复制 Request")
                                    .icon(IconName::Copy)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("复制端点 Request")
                                    .tooltip("复制 Request 全文")
                                    .clicked()
                                {
                                    *action =
                                        Some(SiteAction::CopyText(st.req_canvas.content.clone()));
                                }
                            });
                        });
                    ui.separator();
                    let sample_url = snap.meta.as_ref().map(|m| {
                        let scheme = if m.scheme.is_empty() {
                            if m.port == 443 { "https" } else { "http" }
                        } else {
                            m.scheme.as_str()
                        };
                        let default_port = (scheme == "http" && m.port == 80)
                            || (scheme == "https" && m.port == 443);
                        if default_port {
                            format!("{scheme}://{}{}", m.host, m.path)
                        } else {
                            format!("{scheme}://{}:{}{}", m.host, m.port, m.path)
                        }
                    });
                    let mut req_text = std::mem::take(&mut st.req_canvas.content);
                    let out = show_http_pane_canvas_with_menu(
                        &mut st.req_canvas,
                        &mut req_text,
                        "Site Request 报文",
                        true,
                        "复制 Request",
                        None,
                        ActionTarget::HistoryRequest,
                        req_plugin_actions,
                        clipboard,
                        ui,
                        |ui| {
                            ui.menu_separator();
                            if ui
                                .menu_item("保存为 Request")
                                .icon(IconName::Send)
                                .clicked()
                            {
                                *action = Some(SiteAction::SendSampleToRepeater);
                            }
                            if let Some(ds) = show_downstream_forward_menu(ui, downstreams) {
                                *action = Some(SiteAction::ForwardSampleToDownstream(ds));
                            }
                            if let Some(url) = sample_url.as_ref()
                                && ui.menu_item("复制 URL").icon(IconName::Link).clicked()
                            {
                                *action = Some(SiteAction::CopyText(url.clone()));
                            }
                        },
                    );
                    st.req_canvas.content = req_text;
                    if out.send_to_repeater_clicked {
                        *action = Some(SiteAction::SendSampleToRepeater);
                    }
                    if let Some(ai) = out.ai_action {
                        *action = Some(SiteAction::AiSampleAction(ai));
                    }
                    if let Some((inv, selection)) = out.plugin_action {
                        *action = Some(SiteAction::RunSamplePluginAction {
                            target: ActionTarget::HistoryRequest,
                            selection,
                            inv,
                        });
                    }
                });
            })
            .second(|ui| {
                // Response pane
                ui.column().fill().min_w(0).children(|ui| {
                    let resp_hdr_w = ui.available_width();
                    let mut render_resp_hdr_body = |ui: &mut Ui<'_>, use_spacer: bool| {
                        ui.text(if resp_hdr_w < 295.0 {
                            "Resp"
                        } else {
                            "Response"
                        })
                        .text_size(11.5)
                        .font_semibold()
                        .muted();
                        if use_spacer {
                            ui.spacer();
                        }
                        let mut mode = st.resp_mode;
                        if ui
                            .segmented(&mut mode)
                            .small()
                            .aria_label("Site Response 视图模式")
                            .children(|g| {
                                g.item(PayloadViewMode::Pretty, "Pretty");
                                g.item(PayloadViewMode::Raw, "Raw");
                                g.item(PayloadViewMode::Render, "Render");
                            })
                        {
                            *action = Some(SiteAction::SetRespMode(mode));
                        }
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("复制 Response")
                                .icon(IconName::Copy)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("复制端点 Response")
                                .tooltip("复制 Response 全文")
                                .clicked()
                            {
                                *action = Some(SiteAction::CopyText(st.resp_view_text.clone()));
                            }
                        });
                    };
                    if resp_hdr_w >= 295.0 {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(32)
                            .px(12)
                            .gap(6)
                            .items_center()
                            .overflow_hidden()
                            .children(|ui| render_resp_hdr_body(ui, true));
                    } else {
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .min_h(32)
                            .px(10)
                            .py(4)
                            .gap_x(6)
                            .gap_y(4)
                            .items_center()
                            .children(|ui| render_resp_hdr_body(ui, false));
                    }
                    ui.separator();

                    if sample.response_raw.is_empty() {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(ui, IconName::FileText, "暂无已保存的响应文件 (.resp)");
                        });
                    } else if st.resp_mode == PayloadViewMode::Render {
                        let base_url = snap
                            .meta
                            .as_ref()
                            .map(|m| {
                                format!(
                                    "{}://{}:{}{}",
                                    if m.scheme.is_empty() { "https" } else { &m.scheme },
                                    m.host,
                                    m.port,
                                    m.path
                                )
                            })
                            .unwrap_or_default();
                        if let Some(rendered) = st.resp_rendered.as_ref() {
                            let outcome = show_rendered_response(
                                rendered,
                                RenderViewConfig {
                                    base_url: (!base_url.is_empty()).then_some(base_url.as_str()),
                                    allow_external,
                                    native_webview_available,
                                    content_key_salt: 0x5349_5445_u64
                                        ^ (sample.response_raw.len() as u64),
                                    context_menu: Some(RenderContextMenu {
                                        send_to_repeater_label: "保存为 Request",
                                        plugin_target: ActionTarget::HistoryResponse,
                                        plugin_actions: resp_plugin_actions,
                                    }),
                                },
                                ui,
                            );
                            webview_slot = if outcome.menu_open {
                                None
                            } else {
                                outcome.webview_slot
                            };
                            if let Some(ev) = outcome.action {
                                match ev {
                                    RenderViewAction::OpenInBrowser => {
                                        *action = Some(SiteAction::OpenInBrowser(base_url));
                                    }
                                    RenderViewAction::CopyText(text, _) => {
                                        *action = Some(SiteAction::CopyText(text));
                                    }
                                    RenderViewAction::ToggleExternalResources(allow) => {
                                        *action = Some(SiteAction::ToggleExternalResources(allow));
                                    }
                                    RenderViewAction::SendToRepeater => {
                                        *action = Some(SiteAction::SendSampleToRepeater);
                                    }
                                    RenderViewAction::AiAction(ai) => {
                                        *action = Some(SiteAction::AiSampleAction(ai));
                                    }
                                    RenderViewAction::RunPluginAction(inv) => {
                                        *action = Some(SiteAction::RunSamplePluginAction {
                                            target: ActionTarget::HistoryResponse,
                                            selection: None,
                                            inv,
                                        });
                                    }
                                }
                            }
                        } else {
                            ui.column().fill().center().children(|ui| {
                                show_quiet_empty(ui, IconName::Eye, "正在准备渲染预览…");
                            });
                        }
                    } else {
                        if let Some(notice) = st.resp_view_notice.as_deref() {
                            ui.row().w_fill().px(10).pt(6).children(|ui| {
                                ui.alert(format_args!("{notice}")).warning();
                            });
                        }
                        let sample_url = snap.meta.as_ref().map(|m| {
                            let scheme = if m.scheme.is_empty() {
                                if m.port == 443 { "https" } else { "http" }
                            } else {
                                m.scheme.as_str()
                            };
                            let default_port = (scheme == "http" && m.port == 80)
                                || (scheme == "https" && m.port == 443);
                            if default_port {
                                format!("{scheme}://{}{}", m.host, m.path)
                            } else {
                                format!("{scheme}://{}:{}{}", m.host, m.port, m.path)
                            }
                        });
                        let out = show_http_pane_canvas_with_menu(
                            &mut st.resp_canvas,
                            &mut st.resp_view_text,
                            "Site Response 报文",
                            true,
                            "复制 Response",
                            None,
                            ActionTarget::HistoryResponse,
                            resp_plugin_actions,
                            clipboard,
                            ui,
                            |ui| {
                                ui.menu_separator();
                                if ui
                                    .menu_item("保存为 Request")
                                    .icon(IconName::Send)
                                    .clicked()
                                {
                                    *action = Some(SiteAction::SendSampleToRepeater);
                                }
                                if let Some(ds) = show_downstream_forward_menu(ui, downstreams) {
                                    *action = Some(SiteAction::ForwardSampleToDownstream(ds));
                                }
                                if let Some(url) = sample_url.as_ref()
                                    && ui.menu_item("复制 URL").icon(IconName::Link).clicked()
                                {
                                    *action = Some(SiteAction::CopyText(url.clone()));
                                }
                            },
                        );
                        if out.send_to_repeater_clicked {
                            *action = Some(SiteAction::SendSampleToRepeater);
                        }
                        if let Some(ai) = out.ai_action {
                            *action = Some(SiteAction::AiSampleAction(ai));
                        }
                        if let Some((inv, selection)) = out.plugin_action {
                            *action = Some(SiteAction::RunSamplePluginAction {
                                target: ActionTarget::HistoryResponse,
                                selection,
                                inv,
                            });
                        }
                    }
                });
            });
    });

    if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
        st.split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
    }
    webview_slot
}

fn show_history_section(
    ui: &mut Ui<'_>,
    snap: &SiteNodeSnapshot,
    row_plugin_actions: &[ResolvedPluginMenuAction],
    downstreams: &DownstreamMenuSnapshot,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    if snap.matching_history.is_empty() {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(ui, IconName::History, "history.flow 中暂无匹配该节点的历史记录");
        });
        return;
    }
    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .px(14)
        .py(10)
        .children(|ui| {
            ui.list(snap.matching_history.len())
                .row_height(34.0)
                .fill()
                .show(|ui, row_i| {
                    let row = &snap.matching_history[row_i];
                    ui.key(("site_hist", row.id), |ui| {
                        let (_, row_resp) = ui
                            .row()
                            .w_fill()
                            .min_w(0)
                            .h(30)
                            .px(8)
                            .gap(8)
                            .rounded(6)
                            .overflow_hidden()
                            .items_center()
                            .hover(|s| s.bg(t.muted))
                            .children_with_response(|ui| {
                                ui.text(format_args!("#{}", row.id))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                                ui.text(row.method.as_str())
                                    .text_size(11.5)
                                    .font_semibold()
                                    .mono();
                                ui.row()
                                    .w(Sizing::Grow(1.0))
                                    .h_fill()
                                    .min_w(0)
                                    .items_center()
                                    .overflow_hidden()
                                    .children(|ui| {
                                        if row.query.is_empty() {
                                            ui.text(row.path.as_str())
                                                .text_size(12.0)
                                                .mono()
                                                .truncate();
                                        } else {
                                            ui.text(format_args!("{}?{}", row.path, row.query))
                                                .text_size(12.0)
                                                .mono()
                                                .truncate();
                                        }
                                    });
                                ui.badge(format_args!("{}", row.status_code))
                                    .tone(status_tone(row.status_code));
                                ui.text(ByteSizeDisplay(row.response_len))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                                ui.text(format_args!("{}ms", row.duration_ms))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                                if ui
                                    .button("重放")
                                    .icon(IconName::Send)
                                    .small()
                                    .ghost()
                                    .aria_label(format_args!("将历史 #{} 保存为 Request", row.id))
                                    .clicked()
                                {
                                    *action = Some(SiteAction::SendHistoryToRepeater(row.id));
                                }
                            });
                        if row_resp.clicked() && action.is_none() {
                            *action = Some(SiteAction::SendHistoryToRepeater(row.id));
                        }
                        ui.context_menu(&row_resp).children(|ui| {
                            if ui
                                .menu_item("保存为 Request")
                                .icon(IconName::Send)
                                .clicked()
                            {
                                *action = Some(SiteAction::SendHistoryToRepeater(row.id));
                            }
                            if let Some(ds) = show_downstream_forward_menu(ui, downstreams) {
                                *action =
                                    Some(SiteAction::ForwardHistoryToDownstream(row.id, ds));
                            }
                            if ui.menu_item("复制为 curl").icon(IconName::Copy).clicked() {
                                *action = Some(SiteAction::CopyHistoryCurl(row.id));
                            }
                            if ui.menu_item("复制 URL").icon(IconName::Link).clicked() {
                                *action = Some(SiteAction::CopyText(format_history_url(row)));
                            }
                            if let Some(inv) = show_plugin_menu_items(
                                ui,
                                ActionTarget::History,
                                row_plugin_actions,
                                false,
                                true,
                            ) {
                                *action = Some(SiteAction::RunHistoryPluginAction {
                                    row_id: row.id,
                                    inv,
                                });
                            }
                            if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
                                *action = Some(SiteAction::AiHistoryAction { row_id: row.id, ai });
                            }
                        });
                    });
                });
        });
}

fn show_notes_section(
    ui: &mut Ui<'_>,
    st: &mut crate::state::SiteNodeTabState,
    snap: &SiteNodeSnapshot,
    action: &mut Option<SiteAction>,
) {
    ui.column().fill().children(|ui| {
        ui.row()
            .w_fill()
            .px(14)
            .py(8)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text("notes.md").text_size(12.0).mono().muted();
                ui.spacer();
                if ui
                    .button("在 Markdown 编辑器打开")
                    .icon(IconName::FileOpen)
                    .small()
                    .ghost()
                    .clicked()
                {
                    *action = Some(SiteAction::OpenNotesTab(snap.notes_path.clone()));
                }
                if ui
                    .button("保存笔记")
                    .icon(IconName::Check)
                    .small()
                    .primary()
                    .disabled(!st.notes_dirty)
                    .aria_label("保存站点笔记")
                    .clicked()
                {
                    *action = Some(SiteAction::SaveNotes);
                }
            });
        ui.separator();
        ui.column().fill().p(14).children(|ui| {
            let before = st.notes_draft.len();
            let resp = ui
                .text_input(&mut st.notes_draft)
                .placeholder("记录该站点/接口的测试思路、凭据、参数说明或 AI 审计结论（Markdown 格式）…")
                .multiline(18)
                .w_fill()
                .h_fill()
                .aria_label("站点笔记编辑器")
                .response();
            if resp.changed() || st.notes_draft.len() != before {
                st.notes_dirty = true;
            }
        });
    });
}

fn show_issues_section(
    ui: &mut Ui<'_>,
    st: &mut crate::state::SiteNodeTabState,
    snap: &SiteNodeSnapshot,
    is_dark: bool,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    ui.column().fill().children(|ui| {
        ui.row()
            .w_fill()
            .px(14)
            .py(8)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text(format_args!("issues.jsonl · {} 条发现", snap.issues.len()))
                    .text_size(12.0)
                    .muted();
                ui.spacer();
                if ui
                    .button("新增发现")
                    .icon(IconName::Plus)
                    .small()
                    .outline()
                    .aria_label("新增站点发现")
                    .clicked()
                {
                    st.add_issue_open = !st.add_issue_open;
                }
            });

        if st.add_issue_open {
            ui.column()
                .w_fill()
                .px(14)
                .pb(10)
                .gap(6)
                .children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.segmented(&mut st.add_issue_severity)
                            .small()
                            .aria_label("发现严重级别")
                            .children(|g| {
                                g.item("critical".to_owned(), "严重");
                                g.item("high".to_owned(), "高");
                                g.item("medium".to_owned(), "中");
                                g.item("low".to_owned(), "低");
                                g.item("info".to_owned(), "信息");
                            });
                        ui.text_input(&mut st.add_issue_title)
                            .placeholder("发现标题，如：未授权访问 / Shiro RememberMe")
                            .w_fill()
                            .aria_label("发现标题输入");
                    });
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text_input(&mut st.add_issue_detail)
                            .placeholder("证据或复现说明（可选）")
                            .w_fill()
                            .aria_label("发现详情输入");
                        if ui
                            .button("写入")
                            .small()
                            .primary()
                            .disabled(st.add_issue_title.trim().is_empty())
                            .aria_label("提交站点发现")
                            .clicked()
                        {
                            *action = Some(SiteAction::AddIssue {
                                severity: st.add_issue_severity.clone(),
                                title: st.add_issue_title.clone(),
                                detail: st.add_issue_detail.clone(),
                            });
                        }
                    });
                });
        }
        ui.separator();

        if snap.issues.is_empty() {
            ui.column().fill().center().children(|ui| {
                show_quiet_empty(
                    ui,
                    IconName::Shield,
                    "暂无发现（可手动记录，或由插件/AI 写入 issues.jsonl）",
                );
            });
            return;
        }

        ui.scroll().fill().min_w(0).px(14).py(10).children(|ui| {
            ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                for (idx, issue) in snap.issues.iter().enumerate() {
                    let sev_tone = match issue.severity.to_ascii_lowercase().as_str() {
                        "critical" | "high" => Tone::Danger,
                        "medium" => Tone::Warning,
                        "low" => Tone::Accent,
                        _ => Tone::Neutral,
                    };
                    let card_bg = if is_dark {
                        Color::hex(0x1f242f)
                    } else {
                        Color::hex(0xf8fafc)
                    };
                    ui.key(("site_issue", idx), |ui| {
                        ui.column()
                            .w_fill()
                            .p(10)
                            .gap(4)
                            .rounded(8)
                            .bg(card_bg)
                            .border(1.0, t.border)
                            .children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.badge(issue.severity.to_ascii_uppercase())
                                        .tone(sev_tone);
                                    ui.text(issue.title.as_str())
                                        .text_size(12.5)
                                        .font_semibold();
                                    ui.spacer();
                                    if !issue.source.is_empty() {
                                        ui.text(issue.source.as_str()).text_size(11.0).muted();
                                    }
                                });
                                if !issue.detail.is_empty() {
                                    ui.text(issue.detail.as_str())
                                        .text_size(12.0)
                                        .muted();
                                }
                            });
                    });
                }
            });
        });
    });
}

fn show_extra_files_section(
    ui: &mut Ui<'_>,
    snap: &SiteNodeSnapshot,
    history_db: Option<&std::path::Path>,
    action: &mut Option<SiteAction>,
) {
    let t = ui.theme();
    if snap.extra_files.is_empty() {
        ui.column().fill().center().children(|ui| {
            show_quiet_empty(
                ui,
                IconName::Files,
                "此目录可自由放入任意文件（如 poc.py、payloads.txt、数据脚本等，支持侧栏右键新建或 AI 写入）",
            );
        });
        return;
    }
    ui.scroll().fill().min_w(0).px(14).py(10).children(|ui| {
        ui.column().w_fill().min_w(0).gap(4).children(|ui| {
            for f in &snap.extra_files {
                let mut clicked = false;
                let icon = icon_for_file(&f.path, history_db);
                ui.key(("site_extra", &f.path), |ui| {
                    ui.stack()
                        .w_fill()
                        .h(32)
                        .rounded(6)
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .h_fill()
                                .px(10)
                                .gap(8)
                                .items_center()
                                .children(|ui| {
                                    ui.icon(icon).size(14).text_color(t.muted_foreground);
                                    ui.text(f.name.as_str()).text_size(12.5).mono();
                                    ui.spacer();
                                    ui.text(ByteSizeDisplay(f.size_bytes as usize))
                                        .text_size(11.0)
                                        .muted()
                                        .tabular_nums(true);
                                });
                            let hit = ui
                                .canvas(Sizing::FILL, Sizing::FILL)
                                .aria_role(Role::Button)
                                .aria_label(format_args!("打开附加文件 {}", f.name))
                                .paint(|_| {});
                            if hit.clicked() {
                                clicked = true;
                            }
                        });
                });
                if clicked {
                    *action = Some(SiteAction::OpenPath(f.path.clone()));
                }
            }
        });
    });
}

struct ByteSizeDisplay(usize);

impl std::fmt::Display for ByteSizeDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 >= 1024 * 1024 {
            write!(f, "{:.1} MiB", self.0 as f64 / (1024.0 * 1024.0))
        } else if self.0 >= 1024 {
            write!(f, "{:.1} KiB", self.0 as f64 / 1024.0)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}
