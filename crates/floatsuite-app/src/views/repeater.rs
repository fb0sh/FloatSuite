//! Repeater view: target controls, send/cancel/save, session history stepper, and split editor.

use std::path::PathBuf;
use std::time::Duration;

use cpui::{IconName, Tone, Ui};
use floatsuite_plugin::ActionTarget;

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::state::{
    BrowserPickerStyle, BrowserTargetSelection, FloatSuiteApp, FuzzRunStatus, PayloadViewMode,
    RepeaterMode, RepeaterSendMode, ResolvedBrowserTarget, format_endpoint_origin,
    normalize_url_origin, resolve_browser_target_in_list,
};
use crate::views::file_editor::{
    AiContextAction, show_ai_context_submenu, show_http_pane_canvas_with_menu,
};
use crate::views::fuzzer::show_repeater_fuzzer_view;
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::proxy::{DownstreamMenuSnapshot, show_downstream_forward_menu};
use crate::views::response_render::{
    RenderContextMenu, RenderViewAction, RenderViewConfig, show_rendered_response,
};
use crate::views::{
    responsive_split_bounds, show_quiet_empty, status_tone, with_chrome_icons,
    with_toolbar_controls,
};

const SCHEME_OPTIONS: [(&str, &str); 2] = [("https", "https"), ("http", "http")];
const REPEATER_AUTO_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

/// Outcome flags emitted by [`show_target_address_group`].
pub(crate) struct TargetAddressOutcome {
    pub edited: bool,
    pub submitted: bool,
}

/// Renders the refined, unified `scheme` + `[ host : port ]` address capsule shared by both
/// `重放` and `Fuzz` modes so switching modes produces zero horizontal jump.
pub(crate) fn show_target_address_group(
    scheme: &mut String,
    host: &mut String,
    port: &mut String,
    read_only: bool,
    host_w: f32,
    ui: &mut Ui<'_>,
) -> TargetAddressOutcome {
    let t = ui.theme();
    let mut edited = false;
    let mut submitted = false;

    ui.row().gap(6).items_center().children(|ui| {
        let mut scheme_val = if scheme.eq_ignore_ascii_case("http") {
            "http"
        } else {
            "https"
        };
        if ui
            .select(&mut scheme_val, &SCHEME_OPTIONS)
            .small()
            .w(70)
            .disabled(read_only)
            .aria_label("目标 Scheme")
            .changed()
        {
            *scheme = scheme_val.to_owned();
            edited = true;
        }

        // Unified single-border `host : port` address capsule
        ui.row()
            .h(28)
            .px(8)
            .gap(2)
            .items_center()
            .rounded(7)
            .bg(t.background)
            .border(1.0, t.border)
            .children(|ui| {
                let mut host_inp = ui
                    .text_input(host)
                    .placeholder("api.example.com")
                    .unframed()
                    .mono()
                    .small()
                    .w(host_w)
                    .aria_label("目标 Host");
                if read_only {
                    host_inp = host_inp.read_only();
                }
                let host_resp = host_inp.response();
                if host_resp.changed() {
                    edited = true;
                }
                if host_resp.submitted() && !read_only {
                    submitted = true;
                }

                ui.text(":")
                    .mono()
                    .text_size(12.0)
                    .text_color(t.muted_foreground.alpha(0.75));

                let port_placeholder = if scheme_val == "http" { "80" } else { "443" };
                let mut port_inp = ui
                    .text_input(port)
                    .placeholder(port_placeholder)
                    .unframed()
                    .mono()
                    .small()
                    .w(46)
                    .aria_label("目标 Port");
                if read_only {
                    port_inp = port_inp.read_only();
                }
                let port_resp = port_inp.response();
                if port_resp.changed() {
                    edited = true;
                }
                if port_resp.submitted() && !read_only {
                    submitted = true;
                }
            });
    });

    TargetAddressOutcome { edited, submitted }
}

/// Thin 1×16px vertical hairline divider used inside the unified request top bar.
pub(crate) fn show_bar_divider(ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.row().w(1).h(16).bg(t.border).children(|_| {});
}

/// Read-only snapshot of connected browser tabs & preferences for Repeater/Fuzzer toolbars.
pub(crate) struct BrowserPickerSnapshot {
    pub connected: bool,
    pub pre_enabled: bool,
    pub picker_style: BrowserPickerStyle,
    pub targets: Vec<floatsuite_core::browser_cdp::CdpTarget>,
    pub selected_console_target_id: Option<String>,
}

impl BrowserPickerSnapshot {
    pub fn capture(app: &FloatSuiteApp) -> Self {
        Self {
            connected: app.browser_console.connected
                && !app.browser_console.cdp_http_url.is_empty(),
            pre_enabled: app.browser_console.pre_request_enabled,
            picker_style: app.browser_console.picker_style,
            targets: app.browser_console.targets.clone(),
            selected_console_target_id: app.browser_console.selected_target_id.clone(),
        }
    }

    pub fn resolve(
        &self,
        selection: &BrowserTargetSelection,
        req_origin: Option<&str>,
    ) -> ResolvedBrowserTarget {
        resolve_browser_target_in_list(
            self.connected,
            &self.targets,
            self.selected_console_target_id.as_deref(),
            selection,
            req_origin,
        )
    }
}

/// Actions emitted by the shared Plan A / Plan B browser transport & target-tab picker.
pub(crate) enum BrowserPickerAction {
    SetSelection(BrowserTargetSelection),
    SetPickerStyle(BrowserPickerStyle),
    OpenOriginInBrowser(String),
    RefreshTargets,
    OpenPreScript,
    OpenConsole,
}

pub(crate) fn truncate_tab_title(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn short_target_display_name(
    target: &floatsuite_core::browser_cdp::CdpTarget,
    max_chars: usize,
) -> String {
    let title = target.title.trim();
    if !title.is_empty() {
        return truncate_tab_title(title, max_chars);
    }
    if let Some(origin) = normalize_url_origin(&target.url) {
        let host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .unwrap_or(&origin);
        return truncate_tab_title(host, max_chars);
    }
    truncate_tab_title(&target.url, max_chars)
}

pub(crate) fn tinted_outline_theme(t: &cpui::Theme, tone: Option<Tone>) -> cpui::Theme {
    let mut themed = *t;
    if let Some(tone) = tone {
        let color = match tone {
            Tone::Success => t.success,
            Tone::Warning => t.warning,
            Tone::Danger => t.danger,
            Tone::Accent => t.accent,
            Tone::Neutral => t.muted_foreground,
        };
        themed.foreground = color;
        themed.border = color.alpha(if t.is_dark() { 0.55 } else { 0.45 });
    }
    themed
}

/// Renders the shared target-tab selection menu items (Auto same-origin, open tabs, open origin,
/// refresh) inside either Plan A's unified dropdown or Plan B's dedicated tab dropdown.
pub(crate) fn show_browser_target_menu_items(
    ui: &mut Ui<'_>,
    snap: &BrowserPickerSnapshot,
    selection: &BrowserTargetSelection,
    resolved: &ResolvedBrowserTarget,
) -> Option<BrowserPickerAction> {
    let mut out = None;
    let is_auto = matches!(selection, BrowserTargetSelection::AutoOrigin);

    let auto_label = if let Some(cand) = &resolved.same_origin_candidate {
        let name = short_target_display_name(cand, 20);
        if is_auto {
            format!("✓ 自动匹配同源（已命中：{name}）")
        } else {
            format!("自动匹配同源（可命中：{name}）")
        }
    } else if let Some(origin) = &resolved.req_origin {
        let short_origin = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .unwrap_or(origin);
        if is_auto {
            format!("✓ 自动匹配同源（无 {short_origin} 标签）")
        } else {
            format!("自动匹配同源（无 {short_origin} 标签）")
        }
    } else if is_auto {
        "✓ 自动匹配同源".to_owned()
    } else {
        "自动匹配同源".to_owned()
    };
    if ui.menu_item(auto_label).icon(IconName::Zap).clicked() {
        out = Some(BrowserPickerAction::SetSelection(
            BrowserTargetSelection::AutoOrigin,
        ));
    }

    for target in snap.targets.iter().take(10) {
        if target.ws_debugger_url.trim().is_empty() {
            continue;
        }
        let is_pinned =
            matches!(selection, BrowserTargetSelection::Pinned(id) if id == &target.id);
        let is_effective = resolved
            .target
            .as_ref()
            .is_some_and(|t| t.id == target.id);
        let tab_origin = normalize_url_origin(&target.url);
        let same_origin = resolved.req_origin.is_some()
            && tab_origin.as_deref() == resolved.req_origin.as_deref();
        let name = short_target_display_name(target, 22);
        let host_hint = tab_origin
            .as_deref()
            .map(|o| {
                o.strip_prefix("https://")
                    .or_else(|| o.strip_prefix("http://"))
                    .unwrap_or(o)
            })
            .unwrap_or("");
        let prefix = if is_pinned {
            "✓ "
        } else if is_auto && is_effective {
            "• "
        } else {
            ""
        };
        let suffix = if same_origin { " [同源]" } else { "" };
        let label = if host_hint.is_empty() || name == host_hint {
            format!("{prefix}{name}{suffix}")
        } else {
            format!("{prefix}{name} · {host_hint}{suffix}")
        };
        if ui.menu_item(label).icon(IconName::Globe).clicked() {
            out = Some(BrowserPickerAction::SetSelection(
                BrowserTargetSelection::Pinned(target.id.clone()),
            ));
        }
    }

    if resolved.same_origin_candidate.is_none()
        && let Some(origin) = &resolved.req_origin
        && ui
            .menu_item(format!("在浏览器打开 {origin}"))
            .icon(IconName::Plus)
            .clicked()
    {
        out = Some(BrowserPickerAction::OpenOriginInBrowser(origin.clone()));
    }
    if ui
        .menu_item("刷新浏览器标签页列表")
        .icon(IconName::Refresh)
        .clicked()
    {
        out = Some(BrowserPickerAction::RefreshTargets);
    }
    out
}

/// Renders Plan B's dedicated second pill for selecting/inspecting the bound browser tab.
pub(crate) fn show_dual_browser_target_pill(
    ui: &mut Ui<'_>,
    snap: &BrowserPickerSnapshot,
    selection: &BrowserTargetSelection,
    resolved: &ResolvedBrowserTarget,
    disabled: bool,
    dropdown_open: &mut bool,
) -> Option<BrowserPickerAction> {
    let t = ui.theme();
    let mut out = None;

    let (label, tone, tip) = if !resolved.connected {
        (
            "未连接浏览器 ▾".to_owned(),
            None,
            "尚未连接 Browser Console。点击打开 console.browser 启动浏览器或连接 CDP".to_owned(),
        )
    } else if resolved.origin_matched {
        let name = resolved
            .target
            .as_ref()
            .map(|tg| short_target_display_name(tg, 14))
            .unwrap_or_else(|| "同源页".to_owned());
        let mode_tag = match selection {
            BrowserTargetSelection::AutoOrigin => "自动",
            BrowserTargetSelection::Pinned(_) => "锁定",
        };
        let url_info = resolved
            .target
            .as_ref()
            .map(|tg| tg.url.as_str())
            .unwrap_or("");
        (
            format!("{mode_tag} · {name} ▾"),
            Some(Tone::Success),
            format!("已匹配同源标签页（{mode_tag}）：{url_info}。点击可切换其他标签页"),
        )
    } else {
        let active_url = resolved
            .target
            .as_ref()
            .map(|tg| tg.url.as_str())
            .unwrap_or("无可用标签页");
        let want = resolved.req_origin.as_deref().unwrap_or("目标站点");
        let label = match selection {
            BrowserTargetSelection::AutoOrigin => "跨源 · 未匹配 ▾".to_owned(),
            BrowserTargetSelection::Pinned(_) => {
                let name = resolved
                    .target
                    .as_ref()
                    .map(|tg| short_target_display_name(tg, 12))
                    .unwrap_or_else(|| "跨源页".to_owned());
                format!("跨源 · {name} ▾")
            }
        };
        (
            label,
            Some(Tone::Warning),
            format!(
                "当前标签页（{active_url}）与请求目标（{want}）不同源，发包可能被浏览器 CORS/混合内容策略拦截。点击下拉可一键在浏览器打开同源页或切换标签页"
            ),
        )
    };

    let pill_theme = tinted_outline_theme(&t, tone);
    let tab_btn = ui.with_theme(pill_theme, |ui| {
        ui.button(label)
            .icon(IconName::Globe)
            .small()
            .outline()
            .disabled(disabled)
            .aria_label("选择目标浏览器标签页")
            .tooltip(tip)
            .response()
    });
    ui.dropdown_menu(&tab_btn).children(|ui| {
        *dropdown_open = true;
        ui.with_theme(t, |ui| {
            if resolved.connected {
                if let Some(a) = show_browser_target_menu_items(ui, snap, selection, resolved) {
                    out = Some(a);
                }
            } else if ui
                .menu_item("打开 console.browser 启动浏览器…")
                .icon(IconName::Globe)
                .clicked()
            {
                out = Some(BrowserPickerAction::OpenConsole);
            }
            ui.menu_separator();
            if ui
                .menu_item("切换为单胶囊样式（方案 A）")
                .icon(IconName::Settings)
                .clicked()
            {
                out = Some(BrowserPickerAction::SetPickerStyle(
                    BrowserPickerStyle::SinglePill,
                ));
            }
        });
    });

    out
}

fn format_response_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

enum RepeaterAction {
    Send,
    Cancel,
    SetSendMode(RepeaterSendMode),
    BrowserPicker(BrowserPickerAction),
    SwitchToSameOriginAndResend,
    SendToNewRepeater,
    OpenAsSource(PathBuf),
    StepPrev,
    StepNext,
    OpenInBrowser,
    ToggleExternalResources(bool),
    CopyText(String, &'static str),
    AiAction(AiContextAction),
    RunPluginAction {
        target: ActionTarget,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
        inline_head_only: bool,
        inv: PluginMenuInvocation,
    },
    ForwardToDownstream(Option<String>),
}

/// Renders a single `.http` Repeater tab view.
pub fn show_repeater_view(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    rep_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let mut action: Option<RepeaterAction> = None;
    let mut auto_save_due_fired = false;
    let repeater_plugin_actions = app.plugin_actions_for_target(ActionTarget::Repeater);
    let repeater_resp_plugin_actions =
        app.plugin_actions_for_target(ActionTarget::RepeaterResponse);
    let browser_snap = BrowserPickerSnapshot::capture(app);
    let downstream_menu = DownstreamMenuSnapshot::from_rules(&app.proxy.rules);
    let native_webview_available = app.preview_webview.is_available(ui);
    let allow_external = app.preview_allow_external;
    let mut webview_slot = None;
    let mut dropdown_open = false;

    let clipboard = &app.clipboard;
    let Some(rep) = app.repeaters.get_mut(&rep_id) else {
        ui.column().fill().center().children(|ui| {
            ui.empty(format_args!("未找到 Request 标签页: {title}"));
        });
        return;
    };

    let base_url = rep.active_base_url();
    let req_origin = format_endpoint_origin(&rep.scheme, &rep.host, &rep.port);
    let resolved_browser = browser_snap.resolve(&rep.browser_target, req_origin.as_deref());

    let sending = rep.sending;
    let parse_failed = rep.parse_failed;
    let inline_editable = rep.is_inline_editable();
    let hist_len = rep.history.len();
    let hist_idx = rep.history_index;
    let active_meta = hist_idx.and_then(|idx| rep.history.get(idx)).map(|item| {
        (
            item.status_code,
            item.duration_ms,
            item.response_len,
            item.raw_response.is_some(),
        )
    });
    let can_prev = hist_idx.is_some_and(|i| i > 0);
    let can_next = hist_idx.is_some_and(|i| i + 1 < hist_len);
    let mut edited = false;
    let mut target_edited = false;
    let mut view_changed = false;

    let send_key = cmd_shortcut_label(ui, Cmd::SendRepeater);

    if let Some(due) = rep.auto_save_due_at {
        let now = ui.elapsed();
        if now >= due {
            rep.auto_save_due_at = None;
            auto_save_due_fired = true;
        } else {
            ui.request_repaint_after(due - now);
        }
    } else if rep.dirty && !parse_failed && rep.path.is_some() && rep.validated_target().is_ok() {
        // Pick up asynchronous edits (e.g. plugin `replaceSelection` / `replaceRepeater`)
        // and schedule silent auto-save cleanly.
        rep.auto_save_due_at = Some(ui.elapsed() + REPEATER_AUTO_SAVE_DEBOUNCE);
        ui.request_repaint_after(REPEATER_AUTO_SAVE_DEBOUNCE);
    }

    if rep.mode == RepeaterMode::Fuzzer {
        show_repeater_fuzzer_view(app, tab_id, rep_id, auto_save_due_fired, ui);
        return;
    }

    let fuzz_badge_label = if matches!(rep.fuzz.status, FuzzRunStatus::Running | FuzzRunStatus::Paused)
        && rep.fuzz.total_requests > 0
    {
        format!(
            "Fuzz {}/{}",
            rep.fuzz.completed_requests, rep.fuzz.total_requests
        )
    } else if !rep.fuzz.results.is_empty() {
        format!("Fuzz ({})", rep.fuzz.results.len())
    } else {
        "Fuzz".to_owned()
    };

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Scheme A (Burp muscle memory): [发送] [◀ 1/3 ▶] | [Target Capsule] <spacer> [插件] | [重放|Fuzz]
        let bar_w = ui.available_width();
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(12)
            .py(7)
            .gap_x(10)
            .gap_y(6)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                if sending {
                    if ui
                        .button("取消")
                        .icon(IconName::Close)
                        .small()
                        .outline()
                        .clicked()
                    {
                        action = Some(RepeaterAction::Cancel);
                    }
                } else if ui
                    .button("发送")
                    .icon(IconName::Send)
                    .small()
                    .primary()
                    .disabled(parse_failed)
                    .tooltip(format_args!("发送请求 ({send_key})"))
                    .clicked()
                {
                    action = Some(RepeaterAction::Send);
                }

                // Self-explanatory transport switcher: Direct HTTP vs Browser Console (Plan A / Plan B)
                let picker_style = browser_snap.picker_style;
                let (send_mode_label, send_mode_tone, send_mode_icon, send_mode_tip) =
                    match rep.send_mode {
                        RepeaterSendMode::Native => (
                            "直连 ▾".to_owned(),
                            None,
                            None,
                            "当前为直连发包（Rust HTTP）。点击可切换「经 Browser Console」复用真实浏览器 Cookie 与前端签名脚本"
                                .to_owned(),
                        ),
                        RepeaterSendMode::BrowserConsole => match picker_style {
                            BrowserPickerStyle::SinglePill => {
                                if !resolved_browser.connected {
                                    (
                                        "浏览器 · 未连接 ▾".to_owned(),
                                        None,
                                        Some(IconName::Globe),
                                        "已选 Browser Console 发包，但尚未连接浏览器。点击下拉打开 console.browser 启动浏览器"
                                            .to_owned(),
                                    )
                                } else if resolved_browser.origin_matched {
                                    let tab_name = resolved_browser
                                        .target
                                        .as_ref()
                                        .map(|tg| short_target_display_name(tg, 14))
                                        .unwrap_or_else(|| "已匹配".to_owned());
                                    (
                                        format!("浏览器 · {tab_name} ▾"),
                                        Some(Tone::Success),
                                        Some(IconName::Globe),
                                        format!(
                                            "经 Browser Console 发包（已匹配同源：{} · 前置签名: {}）",
                                            resolved_browser
                                                .target
                                                .as_ref()
                                                .map(|tg| tg.url.as_str())
                                                .unwrap_or(""),
                                            if browser_snap.pre_enabled {
                                                "已开启"
                                            } else {
                                                "未开启"
                                            }
                                        ),
                                    )
                                } else {
                                    (
                                        "浏览器 · 跨源 ▾".to_owned(),
                                        Some(Tone::Warning),
                                        Some(IconName::Globe),
                                        format!(
                                            "当前浏览器未命中同源标签页（目标 {}），发包可能触发 CORS / 混合内容拦截。点击下拉可一键在浏览器打开同源页或切换标签页",
                                            req_origin.as_deref().unwrap_or("未知")
                                        ),
                                    )
                                }
                            }
                            BrowserPickerStyle::DualPill => {
                                let tone = if !resolved_browser.connected {
                                    None
                                } else if resolved_browser.origin_matched {
                                    Some(Tone::Success)
                                } else {
                                    Some(Tone::Warning)
                                };
                                (
                                    "浏览器 ▾".to_owned(),
                                    tone,
                                    Some(IconName::Globe),
                                    format!(
                                        "当前经 Browser Console 发包（前置签名: {}），可在右侧标签选择器切换目标标签页",
                                        if browser_snap.pre_enabled {
                                            "已开启"
                                        } else {
                                            "未开启"
                                        }
                                    ),
                                )
                            }
                        },
                    };
                let mode_theme = tinted_outline_theme(&t, send_mode_tone);
                let mode_btn = ui.with_theme(mode_theme, |ui| {
                    let mut b = ui
                        .button(send_mode_label)
                        .small()
                        .outline()
                        .disabled(sending)
                        .aria_label("切换 Repeater 发包通道")
                        .tooltip(send_mode_tip);
                    if let Some(ic) = send_mode_icon {
                        b = b.icon(ic);
                    }
                    b.response()
                });
                ui.dropdown_menu(&mode_btn).children(|ui| {
                    dropdown_open = true;
                    ui.with_theme(t, |ui| {
                        let native_label = if rep.send_mode == RepeaterSendMode::Native {
                            "✓ 直连发包（Rust HTTP）"
                        } else {
                            "直连发包（Rust HTTP）"
                        };
                        if ui.menu_item(native_label).icon(IconName::Send).clicked() {
                            action = Some(RepeaterAction::SetSendMode(RepeaterSendMode::Native));
                        }
                        let bc_label = if rep.send_mode == RepeaterSendMode::BrowserConsole {
                            "✓ 经 Browser Console（复用页面 Cookie / JS 签名）"
                        } else {
                            "经 Browser Console（复用页面 Cookie / JS 签名）"
                        };
                        if ui.menu_item(bc_label).icon(IconName::FileCode).clicked() {
                            action = Some(RepeaterAction::SetSendMode(
                                RepeaterSendMode::BrowserConsole,
                            ));
                        }

                        // Plan A: embed target-tab selector directly inside the unified dropdown.
                        if picker_style == BrowserPickerStyle::SinglePill
                            && resolved_browser.connected
                        {
                            ui.menu_separator();
                            if let Some(ba) = show_browser_target_menu_items(
                                ui,
                                &browser_snap,
                                &rep.browser_target,
                                &resolved_browser,
                            ) {
                                action = Some(RepeaterAction::BrowserPicker(ba));
                            }
                        }

                        ui.menu_separator();
                        let pre_item = if browser_snap.pre_enabled {
                            "配置前置签名脚本（已开启）…"
                        } else {
                            "配置前置签名脚本（未开启）…"
                        };
                        if ui.menu_item(pre_item).icon(IconName::FileCode).clicked() {
                            action = Some(RepeaterAction::BrowserPicker(
                                BrowserPickerAction::OpenPreScript,
                            ));
                        }
                        let console_item = if resolved_browser.connected {
                            "打开 console.browser（已连接）"
                        } else {
                            "打开 console.browser（未连接）…"
                        };
                        if ui.menu_item(console_item).icon(IconName::Globe).clicked() {
                            action = Some(RepeaterAction::BrowserPicker(
                                BrowserPickerAction::OpenConsole,
                            ));
                        }
                        let (style_label, next_style) = match picker_style {
                            BrowserPickerStyle::SinglePill => (
                                "体验方案 B：切换为双胶囊样式",
                                BrowserPickerStyle::DualPill,
                            ),
                            BrowserPickerStyle::DualPill => (
                                "体验方案 A：切换为单胶囊样式",
                                BrowserPickerStyle::SinglePill,
                            ),
                        };
                        if ui.menu_item(style_label).icon(IconName::Settings).clicked() {
                            action = Some(RepeaterAction::BrowserPicker(
                                BrowserPickerAction::SetPickerStyle(next_style),
                            ));
                        }
                    });
                });

                // Plan B: show the dedicated browser target-tab pill alongside the transport pill.
                if picker_style == BrowserPickerStyle::DualPill
                    && rep.send_mode == RepeaterSendMode::BrowserConsole
                    && let Some(ba) = show_dual_browser_target_pill(
                        ui,
                        &browser_snap,
                        &rep.browser_target,
                        &resolved_browser,
                        sending,
                        &mut dropdown_open,
                    )
                {
                    action = Some(RepeaterAction::BrowserPicker(ba));
                }

                // Session history stepper — shown only once responses exist to keep idle view quiet
                if hist_len > 0 {
                    ui.row().gap(2).items_center().children(|ui| {
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("上一条响应")
                                .icon(IconName::ChevronLeft)
                                .icon_only()
                                .small()
                                .ghost()
                                .disabled(!can_prev)
                                .aria_label("上一条响应")
                                .tooltip("上一条响应")
                                .clicked()
                            {
                                action = Some(RepeaterAction::StepPrev);
                            }
                        });
                        if let Some(idx) = hist_idx {
                            ui.text(format_args!("{} / {hist_len}", idx + 1))
                                .text_size(11.5)
                                .muted()
                                .tabular_nums(true);
                        }
                        with_chrome_icons(ui, |ui| {
                            if ui
                                .button("下一条响应")
                                .icon(IconName::ChevronRight)
                                .icon_only()
                                .small()
                                .ghost()
                                .disabled(!can_next)
                                .aria_label("下一条响应")
                                .tooltip("下一条响应")
                                .clicked()
                            {
                                action = Some(RepeaterAction::StepNext);
                            }
                        });
                    });
                }

                show_bar_divider(ui);

                let host_w = if bar_w < 680.0 {
                    120.0
                } else if bar_w < 920.0 {
                    172.0
                } else {
                    220.0
                };
                let target_out = show_target_address_group(
                    &mut rep.scheme,
                    &mut rep.host,
                    &mut rep.port,
                    parse_failed,
                    host_w,
                    ui,
                );
                if target_out.edited {
                    edited = true;
                    target_edited = true;
                }
                if target_out.submitted && !sending {
                    action = Some(RepeaterAction::Send);
                }

                if bar_w >= 620.0 {
                    ui.spacer();
                }

                if !repeater_plugin_actions.is_empty() {
                    let plugin_btn = ui
                        .button("插件")
                        .icon(IconName::Plug)
                        .small()
                        .ghost()
                        .aria_label("Request 插件动作")
                        .response();
                    ui.dropdown_menu(&plugin_btn).children(|ui| {
                        dropdown_open = true;
                        if let Some(inv) = show_plugin_menu_items(
                            ui,
                            ActionTarget::Repeater,
                            &repeater_plugin_actions,
                            false,
                            false,
                        ) {
                            action = Some(RepeaterAction::RunPluginAction {
                                target: ActionTarget::Repeater,
                                selection: None,
                                selection_range: None,
                                inline_head_only: false,
                                inv,
                            });
                        }
                    });
                    show_bar_divider(ui);
                }

                ui.segmented(&mut rep.mode)
                    .small()
                    .aria_label("请求工作模式")
                    .children(|g| {
                        g.item(RepeaterMode::Repeater, "重放");
                        g.item(RepeaterMode::Fuzzer, fuzz_badge_label.as_str());
                    });
            });

        ui.separator();

        if (parse_failed || !rep.error_is_send)
            && let Some(err) = &rep.error
        {
            ui.row()
                .w_fill()
                .px(12)
                .py(6)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.row().w_fill().min_w(0).children(|ui| {
                        ui.alert(format_args!("{err}")).danger();
                    });
                    if parse_failed
                        && let Some(path) = rep.path.as_ref()
                        && ui
                            .button("以源码打开")
                            .icon(IconName::FileCode)
                            .small()
                            .outline()
                            .aria_label("以源码打开损坏的 .http 文件")
                            .clicked()
                    {
                        action = Some(RepeaterAction::OpenAsSource(path.clone()));
                    }
                });
        }

        // Proportional 50/50 split: symmetrical flush Request editor (left) | Response viewer (right)
        let avail_w = ui.available_width();
        let (mut split_w, min_pane, max_first) = responsive_split_bounds(avail_w, rep.split_ratio);
        let before_w = split_w;
        ui.resizable(&mut split_w)
            .min(min_pane)
            .max(max_first)
            .min_rest(min_pane)
            .first(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .h(32)
                        .px(10)
                        .gap(6)
                        .items_center()
                        .overflow_hidden()
                        .bg(t.background)
                        .children(|ui| {
                            ui.text("Request").text_size(12.0);
                            ui.spacer();
                            with_toolbar_controls(ui, |ui| {
                                if ui
                                    .checkbox(&mut rep.auto_content_length, "Auto CL")
                                    .disabled(parse_failed)
                                    .aria_label("Request Auto Content-Length")
                                    .changed()
                                {
                                    edited = true;
                                }
                            });
                        });
                    ui.separator();

                    if inline_editable {
                        let out = show_http_pane_canvas_with_menu(
                            &mut rep.req_canvas,
                            &mut rep.raw_editor,
                            "Request 请求报文",
                            parse_failed,
                            "复制请求报文",
                            (!parse_failed).then_some("保存为新 Request"),
                            ActionTarget::Repeater,
                            &repeater_plugin_actions,
                            clipboard,
                            ui,
                            |ui| {
                                if !parse_failed
                                    && let Some(ds) =
                                        show_downstream_forward_menu(ui, &downstream_menu)
                                {
                                    action = Some(RepeaterAction::ForwardToDownstream(ds));
                                }
                            },
                        );
                        if out.edited {
                            edited = true;
                        }
                        if out.send_to_repeater_clicked {
                            action = Some(RepeaterAction::SendToNewRepeater);
                        }
                        if let Some(ai) = out.ai_action {
                            action = Some(RepeaterAction::AiAction(ai));
                        }
                        if let Some((inv, selection)) = out.plugin_action {
                            action = Some(RepeaterAction::RunPluginAction {
                                target: ActionTarget::Repeater,
                                selection,
                                selection_range: out.plugin_selection_range,
                                inline_head_only: false,
                                inv,
                            });
                        }
                    } else {
                        ui.column().fill().min_w(0).p(8).gap(6).children(|ui| {
                            let alert_title = match &rep.body {
                                floatsuite_core::http_wire::RequestBody::RawBytes(_) => {
                                    "不可变二进制 Body"
                                }
                                floatsuite_core::http_wire::RequestBody::Utf8(_) => {
                                    "不可变超大 Body"
                                }
                            };
                            let notice = rep
                                .body_preview_notice
                                .as_deref()
                                .unwrap_or("不可变原始 Body — 仅允许编辑请求头");
                            ui.alert(format_args!("{notice}")).title(alert_title).warning();
                            ui.text("请求头（可编辑）").text_size(11.5).muted();
                            let out = show_http_pane_canvas_with_menu(
                                &mut rep.req_canvas,
                                &mut rep.head_text,
                                "Request 请求头",
                                parse_failed,
                                "复制请求头",
                                (!parse_failed).then_some("保存为新 Request"),
                                ActionTarget::Repeater,
                                &repeater_plugin_actions,
                                clipboard,
                                ui,
                                |ui| {
                                    if !parse_failed
                                        && let Some(ds) =
                                            show_downstream_forward_menu(ui, &downstream_menu)
                                    {
                                        action = Some(RepeaterAction::ForwardToDownstream(ds));
                                    }
                                },
                            );
                            if out.edited {
                                edited = true;
                            }
                            if out.send_to_repeater_clicked {
                                action = Some(RepeaterAction::SendToNewRepeater);
                            }
                            if let Some(ai) = out.ai_action {
                                action = Some(RepeaterAction::AiAction(ai));
                            }
                            if let Some((inv, selection)) = out.plugin_action {
                                action = Some(RepeaterAction::RunPluginAction {
                                    target: ActionTarget::Repeater,
                                    selection,
                                    selection_range: out.plugin_selection_range,
                                    inline_head_only: true,
                                    inv,
                                });
                            }
                            ui.separator();
                            ui.text("原始 Body 预览（只读）").text_size(11.5).muted();
                            let body_resp = ui
                                .textarea(&mut rep.body_preview_text)
                                .unframed()
                                .mono()
                                .no_wrap()
                                .read_only()
                                .w_fill()
                                .h(140)
                                .aria_label("Request 只读原始 Body 预览")
                                .response();
                            ui.context_menu(&body_resp).children(|ui| {
                                if !parse_failed
                                    && ui
                                        .menu_item("保存为新 Request")
                                        .icon(IconName::Send)
                                        .clicked()
                                {
                                    action = Some(RepeaterAction::SendToNewRepeater);
                                }
                                if let Some(inv) = show_plugin_menu_items(
                                    ui,
                                    ActionTarget::Repeater,
                                    &repeater_plugin_actions,
                                    false,
                                    true,
                                ) {
                                    action = Some(RepeaterAction::RunPluginAction {
                                        target: ActionTarget::Repeater,
                                        selection: None,
                                        selection_range: None,
                                        inline_head_only: false,
                                        inv,
                                    });
                                }
                                if let Some(ai) = show_ai_context_submenu(ui, true, None, None, true) {
                                    action = Some(RepeaterAction::AiAction(ai));
                                }
                            });
                        });
                    }
                });
            })
            .second(|ui| {
                ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                    let resp_w = ui.available_width();
                    ui.flow()
                        .w_fill()
                        .min_w(0)
                        .px(10)
                        .py(4)
                        .gap_x(6)
                        .gap_y(4)
                        .items_center()
                        .bg(t.background)
                        .children(|ui| {
                            ui.text("Response").text_size(12.0);
                            if let Some((status_code, duration_ms, response_len, _)) = active_meta
                                && status_code > 0
                            {
                                ui.badge(format_args!("{status_code}"))
                                    .tone(status_tone(status_code));
                                if resp_w >= 340.0 {
                                    ui.text(format_args!(
                                        "{duration_ms}ms · {}",
                                        format_response_bytes(response_len)
                                    ))
                                    .text_size(11.0)
                                    .muted()
                                    .tabular_nums(true);
                                }
                            }
                            if ui
                                .segmented(&mut rep.view_mode)
                                .small()
                                .aria_label("Request 响应视图模式")
                                .children(|g| {
                                    g.item(PayloadViewMode::Raw, "Raw");
                                    g.item(PayloadViewMode::Pretty, "Pretty");
                                    g.item(PayloadViewMode::Render, "Render");
                                })
                            {
                                view_changed = true;
                            }
                        });
                    ui.separator();

                    if sending {
                        ui.column().fill().center().gap(8).children(|ui| {
                            ui.spinner();
                            ui.text("正在发送请求…").text_sm().muted();
                        });
                    } else if rep.error_is_send
                        && let Some(err) = &rep.error
                        && !parse_failed
                    {
                        let is_browser_cross_origin_fetch = rep.send_mode
                            == RepeaterSendMode::BrowserConsole
                            && resolved_browser.connected
                            && !resolved_browser.origin_matched
                            && err.contains("Failed to fetch");
                        ui.column().w_fill().p(12).gap(10).children(|ui| {
                            if is_browser_cross_origin_fetch {
                                let cur_tab_url = resolved_browser
                                    .target
                                    .as_ref()
                                    .map(|tg| tg.url.as_str())
                                    .unwrap_or("未知页面");
                                let want_origin =
                                    req_origin.as_deref().unwrap_or("当前请求目标");
                                ui.alert(format_args!(
                                    "当前执行标签页（{cur_tab_url}）与请求目标（{want_origin}）不同源，被浏览器 CORS 或混合内容策略拦截。\n原始错误：{err}"
                                ))
                                .title("浏览器跨源拦截（Failed to fetch）")
                                .danger();
                                ui.flow().gap_x(8).gap_y(6).items_center().children(|ui| {
                                    if resolved_browser.same_origin_candidate.is_some() {
                                        if ui
                                            .button("切到同源标签页并重发")
                                            .icon(IconName::Send)
                                            .small()
                                            .primary()
                                            .clicked()
                                        {
                                            action =
                                                Some(RepeaterAction::SwitchToSameOriginAndResend);
                                        }
                                    } else if let Some(origin) = &req_origin
                                        && ui
                                            .button(format_args!("在浏览器打开 {origin}"))
                                            .icon(IconName::Globe)
                                            .small()
                                            .primary()
                                            .clicked()
                                    {
                                        action = Some(RepeaterAction::BrowserPicker(
                                            BrowserPickerAction::OpenOriginInBrowser(
                                                origin.clone(),
                                            ),
                                        ));
                                    }
                                    if ui
                                        .button("刷新标签页")
                                        .icon(IconName::Refresh)
                                        .small()
                                        .outline()
                                        .clicked()
                                    {
                                        action = Some(RepeaterAction::BrowserPicker(
                                            BrowserPickerAction::RefreshTargets,
                                        ));
                                    }
                                    if ui
                                        .button("打开 console.browser")
                                        .icon(IconName::FileCode)
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        action = Some(RepeaterAction::BrowserPicker(
                                            BrowserPickerAction::OpenConsole,
                                        ));
                                    }
                                });
                            } else {
                                ui.alert(format_args!("请求失败: {err}")).danger();
                            }
                        });
                    } else if active_meta.is_some_and(|m| m.3) {
                        if rep.view_mode == PayloadViewMode::Render {
                            if let Some(rendered) = rep.resp_rendered.as_ref() {
                                let outcome = show_rendered_response(
                                    rendered,
                                    RenderViewConfig {
                                        base_url: base_url.as_deref(),
                                        allow_external,
                                        native_webview_available,
                                        content_key_salt: 0x5245_5045_u64
                                            ^ rep_id
                                            ^ ((hist_idx.unwrap_or(0) as u64) << 32),
                                        context_menu: Some(RenderContextMenu {
                                            send_to_repeater_label: "保存为新 Request",
                                            plugin_target: ActionTarget::RepeaterResponse,
                                            plugin_actions: &repeater_resp_plugin_actions,
                                        }),
                                    },
                                    ui,
                                );
                                webview_slot = outcome.webview_slot;
                                if outcome.menu_open {
                                    dropdown_open = true;
                                }
                                if let Some(ev) = outcome.action {
                                    match ev {
                                        RenderViewAction::OpenInBrowser => {
                                            action = Some(RepeaterAction::OpenInBrowser);
                                        }
                                        RenderViewAction::CopyText(text, msg) => {
                                            action = Some(RepeaterAction::CopyText(text, msg));
                                        }
                                        RenderViewAction::ToggleExternalResources(allow) => {
                                            action =
                                                Some(RepeaterAction::ToggleExternalResources(allow));
                                        }
                                        RenderViewAction::SendToRepeater => {
                                            action = Some(RepeaterAction::SendToNewRepeater);
                                        }
                                        RenderViewAction::AiAction(ai) => {
                                            action = Some(RepeaterAction::AiAction(ai));
                                        }
                                        RenderViewAction::RunPluginAction(inv) => {
                                            action = Some(RepeaterAction::RunPluginAction {
                                                target: ActionTarget::RepeaterResponse,
                                                selection: None,
                                                selection_range: None,
                                                inline_head_only: false,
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
                            if let Some(notice) = &rep.resp_view_notice {
                                ui.row().w_fill().px(10).pt(8).children(|ui| {
                                    ui.alert(format_args!("{notice}"))
                                        .title("响应体安全预览")
                                        .warning();
                                });
                            }
                            let out = show_http_pane_canvas_with_menu(
                                &mut rep.resp_canvas,
                                &mut rep.resp_view_text,
                                "Request 响应报文",
                                true,
                                "复制响应报文",
                                (!parse_failed).then_some("保存为新 Request"),
                                ActionTarget::RepeaterResponse,
                                &repeater_resp_plugin_actions,
                                clipboard,
                                ui,
                                |ui| {
                                    if !parse_failed
                                        && let Some(ds) =
                                            show_downstream_forward_menu(ui, &downstream_menu)
                                    {
                                        action = Some(RepeaterAction::ForwardToDownstream(ds));
                                    }
                                },
                            );
                            if out.send_to_repeater_clicked {
                                action = Some(RepeaterAction::SendToNewRepeater);
                            }
                            if let Some(ai) = out.ai_action {
                                action = Some(RepeaterAction::AiAction(ai));
                            }
                            if let Some((inv, selection)) = out.plugin_action {
                                action = Some(RepeaterAction::RunPluginAction {
                                    target: ActionTarget::RepeaterResponse,
                                    selection,
                                    selection_range: None,
                                    inline_head_only: false,
                                    inv,
                                });
                            }
                        }
                    } else {
                        ui.column().fill().center().children(|ui| {
                            show_quiet_empty(
                                ui,
                                IconName::Send,
                                format_args!("点击「发送」或按 {send_key} 重放请求"),
                            );
                        });
                    }
                });
            });
        if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
            rep.split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
        }
    });

    if target_edited && !rep.parse_failed && !rep.error_is_send && rep.validated_target().is_ok() {
        rep.error = None;
    }
    if edited && !rep.parse_failed {
        let now_dirty = rep.compute_dirty();
        rep.dirty = now_dirty;
        if now_dirty && rep.path.is_some() {
            rep.auto_save_due_at = Some(ui.elapsed() + REPEATER_AUTO_SAVE_DEBOUNCE);
            ui.request_repaint_after(REPEATER_AUTO_SAVE_DEBOUNCE);
        } else {
            rep.auto_save_due_at = None;
        }
    }
    if view_changed {
        rep.sync_response_view();
    }
    if let Some(act) = &action {
        match act {
            RepeaterAction::StepPrev => rep.step_history(-1),
            RepeaterAction::StepNext => rep.step_history(1),
            RepeaterAction::SetSendMode(m) => {
                rep.send_mode = *m;
            }
            RepeaterAction::BrowserPicker(BrowserPickerAction::SetSelection(sel)) => {
                rep.browser_target = sel.clone();
            }
            RepeaterAction::BrowserPicker(BrowserPickerAction::OpenOriginInBrowser(_)) => {
                rep.browser_target = BrowserTargetSelection::AutoOrigin;
            }
            RepeaterAction::SwitchToSameOriginAndResend => {
                rep.browser_target = BrowserTargetSelection::AutoOrigin;
            }
            RepeaterAction::Send
            | RepeaterAction::Cancel
            | RepeaterAction::BrowserPicker(_)
            | RepeaterAction::SendToNewRepeater
            | RepeaterAction::OpenAsSource(_)
            | RepeaterAction::OpenInBrowser
            | RepeaterAction::ToggleExternalResources(_)
            | RepeaterAction::CopyText(..)
            | RepeaterAction::AiAction(_)
            | RepeaterAction::RunPluginAction { .. }
            | RepeaterAction::ForwardToDownstream(_) => {}
        }
    }

    if dropdown_open {
        app.preview_webview_obscured = true;
    }
    if webview_slot.is_some() {
        app.preview_webview_slot = webview_slot;
    }

    if auto_save_due_fired {
        app.auto_save_repeater_tab(tab_id, rep_id, false);
    }
    if let Some(act) = action {
        match act {
            RepeaterAction::Send => app.send_repeater_tab(rep_id),
            RepeaterAction::Cancel => app.cancel_repeater_tab(rep_id),
            RepeaterAction::SwitchToSameOriginAndResend => app.send_repeater_tab(rep_id),
            RepeaterAction::BrowserPicker(ba) => match ba {
                BrowserPickerAction::SetSelection(_) => {}
                BrowserPickerAction::SetPickerStyle(style) => {
                    app.browser_console.picker_style = style;
                }
                BrowserPickerAction::OpenOriginInBrowser(origin) => {
                    app.browser_console_new_tab(Some(origin.clone()));
                    app.set_status_message(format!(
                        "已在浏览器打开同源标签页：{origin}（就绪后即可直接发送）"
                    ));
                }
                BrowserPickerAction::RefreshTargets => app.browser_console_refresh_targets(),
                BrowserPickerAction::OpenPreScript => app.open_browser_console_pre_script(),
                BrowserPickerAction::OpenConsole => app.open_browser_console_tab(),
            },
            RepeaterAction::SetSendMode(_) => {}
            RepeaterAction::SendToNewRepeater => app.duplicate_repeater_tab(rep_id),
            RepeaterAction::OpenAsSource(path) => {
                app.open_file_tab(path);
            }
            RepeaterAction::OpenInBrowser => {
                app.open_repeater_response_in_browser(rep_id);
            }
            RepeaterAction::ToggleExternalResources(allow) => {
                app.preview_allow_external = allow;
            }
            RepeaterAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.to_owned());
            }
            RepeaterAction::AiAction(ai) => app.trigger_repeater_ai_action(rep_id, ai),
            RepeaterAction::RunPluginAction {
                target,
                selection,
                selection_range,
                inline_head_only,
                inv,
            } => app.trigger_repeater_plugin_action(
                tab_id,
                rep_id,
                target,
                selection,
                selection_range,
                inline_head_only,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
            RepeaterAction::ForwardToDownstream(ds) => {
                app.forward_repeater_to_downstream(rep_id, ds.as_deref());
            }
            RepeaterAction::StepPrev | RepeaterAction::StepNext => {}
        }
    }
}
