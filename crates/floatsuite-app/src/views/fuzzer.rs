//! Two-stage full-width Fuzzer / Intruder view (`配置` ↔ `结果`, Caido Automate style)
//! rendered inside a `.http` request tab when `RepeaterMode::Fuzzer` is active.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;

use cpui::{Align, FileDialog, IconName, TableColumn, Tone, Ui};
use floatsuite_core::fuzzer::{
    AttackMode, BuiltInPreset, FuzzPlan, PayloadSourceKind, auto_mark_http_params, clear_markers,
    wrap_range_with_markers,
};
use floatsuite_plugin::ActionTarget;

use crate::file_dialog::DialogPurpose;
use crate::state::{
    BrowserTargetSelection, FloatSuiteApp, FuzzConfigTab, FuzzRunStatus, FuzzViewStage,
    PayloadViewMode, RepeaterFuzzState, RepeaterMode, RepeaterTabState, format_endpoint_origin,
};
use crate::views::file_editor::{
    AiContextAction, show_ai_context_submenu, show_http_pane_canvas,
    show_http_pane_canvas_with_menu,
};
use crate::views::proxy::show_downstream_forward_menu;
use crate::views::plugin_menu::{PluginMenuInvocation, show_plugin_menu_items};
use crate::views::repeater::{
    BrowserPickerAction, BrowserPickerSnapshot, short_target_display_name, show_bar_divider,
    show_browser_target_menu_items, show_target_address_group, tinted_outline_theme,
};
use crate::views::response_render::{
    RenderContextMenu, RenderViewAction, RenderViewConfig, show_rendered_response,
};
use crate::views::{
    responsive_split_bounds, show_quiet_empty, status_tone, with_chrome_icons,
    with_toolbar_controls,
};

/// Minimal accent-tinted stage tab used in the right zone of the Fuzz bar so it never competes
/// visually with the left `[重放 | Fuzz]` mode segmented control.
fn show_stage_tab_button(
    ui: &mut Ui<'_>,
    label: impl std::fmt::Display,
    active: bool,
    aria: &str,
) -> bool {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let active_bg = t.accent.alpha(if is_dark { 0.16 } else { 0.10 });
    let mut clicked = false;
    ui.row()
        .rounded(6)
        .when(active, |r| r.bg(active_bg).text_color(t.accent))
        .children(|ui| {
            if ui.button(label).small().ghost().aria_label(aria).clicked() {
                clicked = true;
            }
        });
    clicked
}

enum FuzzViewAction {
    Start,
    Pause,
    Resume,
    Stop,
    BrowserPicker(BrowserPickerAction),
    ClearResults,
    CopyCsv,
    AskAiGeneratePayloads,
    PickWordlistFile(usize),
    OpenResultInRepeater(usize),
    ForwardResultToDownstream(usize, Option<String>),
    ResultAiAction(usize, AiContextAction),
    CopyText(String, &'static str),
    OpenInBrowser,
    ToggleExternalResources(bool),
    TemplateAiAction(AiContextAction),
    TemplatePluginAction {
        inv: PluginMenuInvocation,
        selection: Option<String>,
        selection_range: Option<std::ops::Range<usize>>,
    },
    ResultPluginAction {
        vec_idx: usize,
        target: ActionTarget,
        selection: Option<String>,
        inv: PluginMenuInvocation,
    },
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

fn truncate_str_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

fn build_results_csv(rep: &RepeaterTabState, filtered_indices: &[usize]) -> String {
    let mut out =
        String::from("Index,Payload,Status,Length,Words,Lines,DurationMs,GrepMatch,Note,Error\n");
    for &idx in filtered_indices {
        let Some(item) = rep.fuzz.results.get(idx) else {
            continue;
        };
        let payload = csv_escape(&item.payloads.join(" | "));
        let note = csv_escape(&item.note);
        let err = csv_escape(item.error.as_deref().unwrap_or(""));
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{}",
            item.index + 1,
            payload,
            item.status_code,
            item.response_len,
            item.word_count,
            item.line_count,
            item.duration_ms,
            item.grep_matched,
            note,
            err
        );
    }
    out
}

fn format_number_sample(set: &floatsuite_core::fuzzer::PayloadSetConfig) -> Option<String> {
    let start = set.num_start.trim().parse::<i64>().ok()?;
    let end = set.num_end.trim().parse::<i64>().ok()?;
    let step = set.num_step.trim().parse::<i64>().ok()?;
    if step == 0 || (step > 0 && start > end) || (step < 0 && start < end) {
        return None;
    }
    let pad = set.num_pad.trim().parse::<usize>().unwrap_or(0).min(32);
    let fmt_one = |v: i64| {
        let raw = if set.num_hex {
            if pad > 0 {
                format!("{v:0pad$x}")
            } else {
                format!("{v:x}")
            }
        } else if pad > 0 {
            format!("{v:0pad$}")
        } else {
            v.to_string()
        };
        set.transform.apply(&raw)
    };
    let mut samples = Vec::new();
    let mut cur = start;
    for _ in 0..4 {
        if (step > 0 && cur > end) || (step < 0 && cur < end) {
            break;
        }
        samples.push(fmt_one(cur));
        match cur.checked_add(step) {
            Some(next) => cur = next,
            None => break,
        }
    }
    if samples.is_empty() {
        return None;
    }
    let more = (step > 0 && cur <= end) || (step < 0 && cur >= end);
    let joined = samples.join(", ");
    if more {
        Some(format!("示例: {joined} … {}", fmt_one(end)))
    } else {
        Some(format!("示例: {joined}"))
    }
}

/// Renders the two-stage full-width Fuzzer view (`配置` ↔ `结果`) for a `.http` request tab.
pub fn show_repeater_fuzzer_view(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    rep_id: u64,
    auto_save_due_fired: bool,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let mut action: Option<FuzzViewAction> = None;
    let native_webview_available = app.preview_webview.is_available(ui);
    let allow_external = app.preview_allow_external;
    let rep_plugin_actions = app.plugin_actions_for_target(ActionTarget::Repeater);
    let resp_plugin_actions = app.plugin_actions_for_target(ActionTarget::RepeaterResponse);
    let downstream_menu = app.proxy.downstream_menu_snapshot();
    let browser_snap = BrowserPickerSnapshot::capture(&app.browser_console);
    let mut webview_slot = None;
    let mut dropdown_open = false;
    let clipboard = &app.clipboard;

    let Some(rep) = app.repeaters.get_mut(&rep_id) else {
        return;
    };

    let base_url = rep.active_base_url();
    let req_origin = format_endpoint_origin(&rep.scheme, &rep.host, &rep.port);
    let resolved_browser = browser_snap.resolve(&rep.browser_target, req_origin.as_deref());
    let parse_failed = rep.parse_failed;
    let inline_editable = rep.is_inline_editable();
    let mut edited = false;
    let mut target_edited = false;
    let mut inspector_dirty = false;
    let mut note_edited = false;
    let mut note_save_due_fired = false;

    if let Some(due) = rep.fuzz.note_save_due_at {
        let now = ui.elapsed();
        if now >= due {
            rep.fuzz.note_save_due_at = None;
            note_save_due_fired = true;
        } else {
            ui.request_repaint_after(due - now);
        }
    }

    let need_previews = rep.fuzz.stage == FuzzViewStage::Config;
    let template_ref = if inline_editable {
        rep.raw_editor.as_str()
    } else {
        rep.head_text.as_str()
    };
    rep.fuzz.ensure_template_cached(template_ref, need_previews);
    let pos_count = rep.fuzz.cached_template.pos_count;
    let pos_previews = if need_previews {
        rep.fuzz.cached_template.pos_previews.clone()
    } else {
        Vec::new()
    };
    let template_err = rep.fuzz.cached_template.err.clone();
    let needed_sets = rep.fuzz.ensure_sets(pos_count);
    let set_counts = rep.fuzz.ensure_payload_set_counts_cached(needed_sets);
    let est_total = FuzzPlan::estimate_total(pos_count, rep.fuzz.attack_mode, &set_counts);

    let fuzz_status = rep.fuzz.status;
    let is_running = fuzz_status == FuzzRunStatus::Running;
    let is_paused = fuzz_status == FuzzRunStatus::Paused;
    let is_active = is_running || is_paused;
    let results_count = rep.fuzz.results.len();
    let completed_requests = rep.fuzz.completed_requests;
    let total_requests = rep.fuzz.total_requests;

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // Scheme A aligned with Repeater bar:
        // Left: [开始 Fuzz / 暂停 / 停止] | [Target Capsule]   <spacer>   Right: [Progress] [配置 / 结果] | [重放|Fuzz]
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
                match fuzz_status {
                    FuzzRunStatus::Running => {
                        if ui
                            .button("暂停")
                            .icon(IconName::Pause)
                            .small()
                            .outline()
                            .aria_label("暂停 Fuzz")
                            .clicked()
                        {
                            action = Some(FuzzViewAction::Pause);
                        }
                        if ui
                            .button("停止")
                            .icon(IconName::Close)
                            .small()
                            .danger()
                            .aria_label("停止 Fuzz")
                            .clicked()
                        {
                            action = Some(FuzzViewAction::Stop);
                        }
                    }
                    FuzzRunStatus::Paused => {
                        if ui
                            .button("继续")
                            .icon(IconName::Play)
                            .small()
                            .primary()
                            .aria_label("继续 Fuzz")
                            .clicked()
                        {
                            action = Some(FuzzViewAction::Resume);
                        }
                        if ui
                            .button("停止")
                            .icon(IconName::Close)
                            .small()
                            .outline()
                            .aria_label("停止 Fuzz")
                            .clicked()
                        {
                            action = Some(FuzzViewAction::Stop);
                        }
                    }
                    FuzzRunStatus::Idle | FuzzRunStatus::Completed | FuzzRunStatus::Stopped => {
                        if ui
                            .button("开始 Fuzz")
                            .icon(IconName::Play)
                            .small()
                            .primary()
                            .disabled(parse_failed)
                            .aria_label("开始 Fuzz")
                            .clicked()
                        {
                            action = Some(FuzzViewAction::Start);
                        }
                    }
                }

                // Self-explanatory single-pill Fuzzer execution transport & browser tab switcher
                let (fuzz_mode_label, fuzz_mode_tone, fuzz_mode_icon, fuzz_mode_tip) =
                    match rep.fuzz.send_mode {
                        crate::backend::FuzzerSendMode::Native => (
                            "直连并发 ▾".to_owned(),
                            None,
                            None,
                            "当前为直连并发发包（最高性能）。点击可切换 Browser Fetch（带登录态/签名）或 Browser DOM-XSS"
                                .to_owned(),
                        ),
                        crate::backend::FuzzerSendMode::BrowserFetch
                        | crate::backend::FuzzerSendMode::BrowserXhr => {
                            let mode_prefix =
                                if rep.fuzz.send_mode == crate::backend::FuzzerSendMode::BrowserXhr
                                {
                                    "XHR"
                                } else {
                                    "Fetch"
                                };
                            if !resolved_browser.connected {
                                (
                                    format!("{mode_prefix} · 未连接 ▾"),
                                    None,
                                    Some(IconName::Globe),
                                    format!(
                                        "已选 Browser {mode_prefix} 模式，但尚未连接浏览器。点击下拉打开 console.browser 启动浏览器"
                                    ),
                                )
                            } else if resolved_browser.origin_matched {
                                let tab_name = resolved_browser
                                    .target
                                    .as_ref()
                                    .map(|tg| short_target_display_name(tg, 14))
                                    .unwrap_or_else(|| "已匹配".to_owned());
                                (
                                    format!("{mode_prefix} · {tab_name} ▾"),
                                    Some(Tone::Success),
                                    Some(IconName::Globe),
                                    format!(
                                        "Browser {mode_prefix} 并发发包（已匹配同源：{} · 前置签名: {}）",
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
                                    format!("{mode_prefix} · 跨源 ▾"),
                                    Some(Tone::Warning),
                                    Some(IconName::Globe),
                                    format!(
                                        "当前浏览器未命中同源标签页（目标 {}），Browser {mode_prefix} 可能被 CORS/混合内容拦截",
                                        req_origin.as_deref().unwrap_or("未知")
                                    ),
                                )
                            }
                        }
                        crate::backend::FuzzerSendMode::BrowserDomXss => {
                            if resolved_browser.connected {
                                (
                                    "DOM-XSS · 已连接 ▾".to_owned(),
                                    Some(Tone::Success),
                                    Some(IconName::Globe),
                                    "当前为 Browser DOM-XSS 模式：每个 Payload 在临时标签页真实渲染并捕获 alert/confirm/prompt 与 JS 异常"
                                        .to_owned(),
                                )
                            } else {
                                (
                                    "DOM-XSS · 未连接 ▾".to_owned(),
                                    None,
                                    Some(IconName::Globe),
                                    "已选 Browser DOM-XSS 模式，但尚未连接浏览器。请先打开 console.browser 启动浏览器"
                                        .to_owned(),
                                )
                            }
                        }
                    };
                let fuzz_theme = tinted_outline_theme(&t, fuzz_mode_tone);
                let fuzz_mode_btn = ui.with_theme(fuzz_theme, |ui| {
                    let mut b = ui
                        .button(fuzz_mode_label)
                        .small()
                        .outline()
                        .disabled(is_active)
                        .aria_label("切换 Fuzzer 发包模式")
                        .tooltip(fuzz_mode_tip);
                    if let Some(ic) = fuzz_mode_icon {
                        b = b.icon(ic);
                    }
                    b.response()
                });
                ui.dropdown_menu(&fuzz_mode_btn).children(|ui| {
                    dropdown_open = true;
                    ui.with_theme(t, |ui| {
                        let is_native =
                            rep.fuzz.send_mode == crate::backend::FuzzerSendMode::Native;
                        if ui
                            .menu_item(if is_native {
                                "✓ 直连并发发包（最高性能）"
                            } else {
                                "直连并发发包（最高性能）"
                            })
                            .icon(IconName::Zap)
                            .clicked()
                        {
                            rep.fuzz.send_mode = crate::backend::FuzzerSendMode::Native;
                        }
                        let is_bf =
                            rep.fuzz.send_mode == crate::backend::FuzzerSendMode::BrowserFetch;
                        if ui
                            .menu_item(if is_bf {
                                "✓ Browser Fetch（页面内 fetch + 前置签名脚本）"
                            } else {
                                "Browser Fetch（页面内 fetch + 前置签名脚本）"
                            })
                            .icon(IconName::FileCode)
                            .clicked()
                        {
                            rep.fuzz.send_mode = crate::backend::FuzzerSendMode::BrowserFetch;
                        }
                        let is_bxhr =
                            rep.fuzz.send_mode == crate::backend::FuzzerSendMode::BrowserXhr;
                        if ui
                            .menu_item(if is_bxhr {
                                "✓ Browser XHR（页面内 XMLHttpRequest + 前置签名脚本）"
                            } else {
                                "Browser XHR（页面内 XMLHttpRequest + 前置签名脚本）"
                            })
                            .icon(IconName::Globe)
                            .clicked()
                        {
                            rep.fuzz.send_mode = crate::backend::FuzzerSendMode::BrowserXhr;
                        }
                        let is_dom =
                            rep.fuzz.send_mode == crate::backend::FuzzerSendMode::BrowserDomXss;
                        if ui
                            .menu_item(if is_dom {
                                "✓ Browser DOM-XSS（临时页导航捕获 alert/JS 异常）"
                            } else {
                                "Browser DOM-XSS（临时页导航捕获 alert/JS 异常）"
                            })
                            .icon(IconName::Globe)
                            .clicked()
                        {
                            rep.fuzz.send_mode = crate::backend::FuzzerSendMode::BrowserDomXss;
                        }

                        if resolved_browser.connected {
                            ui.menu_separator();
                            if let Some(ba) = show_browser_target_menu_items(
                                ui,
                                &browser_snap,
                                &rep.browser_target,
                                &resolved_browser,
                            ) {
                                action = Some(FuzzViewAction::BrowserPicker(ba));
                            }
                        }

                        ui.menu_separator();
                        let pre_item = if browser_snap.pre_enabled {
                            "配置前置签名脚本（已开启）…"
                        } else {
                            "配置前置签名脚本（未开启）…"
                        };
                        if ui.menu_item(pre_item).icon(IconName::FileCode).clicked() {
                            action = Some(FuzzViewAction::BrowserPicker(
                                BrowserPickerAction::OpenPreScript,
                            ));
                        }
                        let console_item = if resolved_browser.connected {
                            "打开 console.browser（已连接）"
                        } else {
                            "打开 console.browser（未连接）…"
                        };
                        if ui.menu_item(console_item).icon(IconName::Terminal).clicked() {
                            action = Some(FuzzViewAction::BrowserPicker(
                                BrowserPickerAction::OpenConsole,
                            ));
                        }
                    });
                });

                show_bar_divider(ui);

                let host_w = if bar_w < 740.0 {
                    120.0
                } else if bar_w < 980.0 {
                    168.0
                } else {
                    216.0
                };
                let target_out = show_target_address_group(
                    &mut rep.scheme,
                    &mut rep.host,
                    &mut rep.port,
                    parse_failed || is_active,
                    host_w,
                    ui,
                );
                if target_out.edited {
                    edited = true;
                    target_edited = true;
                }

                let est_top_row_w = 760.0
                    + if rep.fuzz.send_mode != crate::backend::FuzzerSendMode::Native {
                        160.0
                    } else {
                        0.0
                    }
                    + if rep.fuzz.total_requests > 0 || !rep.fuzz.results.is_empty() {
                        140.0
                    } else {
                        0.0
                    };
                if bar_w >= est_top_row_w {
                    ui.spacer();
                }

                // Live progress & throughput pill (right-aligned, quiet)
                if rep.fuzz.total_requests > 0 || !rep.fuzz.results.is_empty() {
                    let total = rep.fuzz.total_requests.max(rep.fuzz.results.len());
                    let done = rep.fuzz.completed_requests.min(total);
                    let ratio = if total > 0 {
                        Some((done as f64 / total as f64).clamp(0.0, 1.0))
                    } else {
                        None
                    };
                    ui.row().gap(6).items_center().children(|ui| {
                        if is_active {
                            ui.progress(ratio).w(64);
                        }
                        let state_tag = match fuzz_status {
                            FuzzRunStatus::Running => "运行中",
                            FuzzRunStatus::Paused => "已暂停",
                            FuzzRunStatus::Completed => "已完成",
                            FuzzRunStatus::Stopped => "已停止",
                            FuzzRunStatus::Idle => "",
                        };
                        if rep.fuzz.elapsed_secs > 0.05 && done > 0 {
                            let rps_val = done as f64 / rep.fuzz.elapsed_secs;
                            ui.text(format_args!(
                                "{state_tag} {done}/{total} · {rps_val:.0} req/s"
                            ))
                            .text_size(11.5)
                            .muted()
                            .tabular_nums(true);
                        } else {
                            ui.text(format_args!("{state_tag} {done}/{total}"))
                                .text_size(11.5)
                                .muted()
                                .tabular_nums(true);
                        }
                    });
                }

                // Clean subtle stage switch (no twin grey segmented box!)
                ui.row().gap(2).items_center().children(|ui| {
                    if show_stage_tab_button(
                        ui,
                        "配置",
                        rep.fuzz.stage == FuzzViewStage::Config,
                        "Fuzz 配置视图",
                    ) {
                        rep.fuzz.stage = FuzzViewStage::Config;
                    }
                    let results_clicked = if is_active && total_requests > 0 {
                        show_stage_tab_button(
                            ui,
                            format_args!("结果 {completed_requests}/{total_requests}"),
                            rep.fuzz.stage == FuzzViewStage::Results,
                            "Fuzz 结果视图",
                        )
                    } else if results_count > 0 {
                        show_stage_tab_button(
                            ui,
                            format_args!("结果 ({results_count})"),
                            rep.fuzz.stage == FuzzViewStage::Results,
                            "Fuzz 结果视图",
                        )
                    } else {
                        show_stage_tab_button(
                            ui,
                            "结果",
                            rep.fuzz.stage == FuzzViewStage::Results,
                            "Fuzz 结果视图",
                        )
                    };
                    if results_clicked {
                        rep.fuzz.stage = FuzzViewStage::Results;
                    }
                });

                show_bar_divider(ui);

                ui.segmented(&mut rep.mode)
                    .small()
                    .aria_label("请求工作模式")
                    .children(|g| {
                        g.item(RepeaterMode::Repeater, "重放");
                        g.item(RepeaterMode::Fuzzer, "Fuzz");
                    });
            });

        ui.separator();

        if let Some(err) = rep.fuzz.error.as_deref() {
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
                });
        }

        match rep.fuzz.stage {
            FuzzViewStage::Config => {
                // =========================================================================
                // STAGE 1: CONFIG — Left 55% Request Template | Right 45% Spacious Payloads
                // =========================================================================
                let avail_w = ui.available_width();
                let (mut split_w, min_pane, max_first) =
                    responsive_split_bounds(avail_w, rep.split_ratio);
                let before_w = split_w;
                ui.resizable(&mut split_w)
                    .min(min_pane)
                    .max(max_first)
                    .min_rest(min_pane)
                    .first(|ui| {
                        ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                            let left_hdr_w = ui.available_width();
                            ui.flow()
                                .w_fill()
                                .min_w(0)
                                .min_h(34)
                                .px(12)
                                .py(6)
                                .gap_x(6)
                                .gap_y(4)
                                .items_center()
                                .bg(t.background)
                                .children(|ui| {
                                    ui.text("请求模板").text_size(12.0);
                                    if let Some(err_msg) = template_err.as_deref() {
                                        ui.badge("§ 未闭合").tone(Tone::Danger).tooltip(err_msg);
                                    } else {
                                        ui.badge(format_args!("{pos_count} 位置")).tone(
                                            if pos_count > 0 {
                                                Tone::Accent
                                            } else {
                                                Tone::Neutral
                                            },
                                        );
                                    }

                                    if ui
                                        .button("添加 §")
                                        .small()
                                        .outline()
                                        .disabled(parse_failed || is_active)
                                        .tooltip("将当前选中文本包裹为 §...§ 注入点")
                                        .aria_label("添加 Fuzz 标记")
                                        .clicked()
                                    {
                                        let buf = if inline_editable {
                                            &mut rep.raw_editor
                                        } else {
                                            &mut rep.head_text
                                        };
                                        let (s, e) = if rep.req_canvas.anchor <= rep.req_canvas.cursor
                                        {
                                            (rep.req_canvas.anchor, rep.req_canvas.cursor)
                                        } else {
                                            (rep.req_canvas.cursor, rep.req_canvas.anchor)
                                        };
                                        let (next_text, inner) =
                                            wrap_range_with_markers(buf, s..e);
                                        *buf = next_text;
                                        rep.req_canvas.anchor = inner.start;
                                        rep.req_canvas.cursor = inner.end;
                                        edited = true;
                                    }

                                    if ui
                                        .button("自动标记")
                                        .icon(IconName::Zap)
                                        .small()
                                        .ghost()
                                        .disabled(parse_failed || is_active)
                                        .tooltip("自动标记 Query / Cookie / Form / JSON 参数值")
                                        .aria_label("自动标记 HTTP 参数")
                                        .clicked()
                                    {
                                        let buf = if inline_editable {
                                            &mut rep.raw_editor
                                        } else {
                                            &mut rep.head_text
                                        };
                                        *buf = auto_mark_http_params(buf);
                                        edited = true;
                                    }

                                    if (pos_count > 0 || template_err.is_some())
                                        && ui
                                            .button("清除 §")
                                            .small()
                                            .ghost()
                                            .disabled(parse_failed || is_active)
                                            .aria_label("清除全部 Fuzz 标记")
                                            .clicked()
                                    {
                                        let buf = if inline_editable {
                                            &mut rep.raw_editor
                                        } else {
                                            &mut rep.head_text
                                        };
                                        *buf = clear_markers(buf);
                                        edited = true;
                                    }

                                    if left_hdr_w >= 430.0 {
                                        ui.spacer();
                                    }
                                    with_toolbar_controls(ui, |ui| {
                                        if ui
                                            .checkbox(&mut rep.auto_content_length, "Auto CL")
                                            .disabled(parse_failed || is_active)
                                            .aria_label("Fuzzer Auto Content-Length")
                                            .changed()
                                        {
                                            edited = true;
                                        }
                                    });
                                });
                            ui.separator();

                            let buf = if inline_editable {
                                &mut rep.raw_editor
                            } else {
                                &mut rep.head_text
                            };
                            let out = show_http_pane_canvas(
                                &mut rep.req_canvas,
                                buf,
                                "Fuzzer 请求模板",
                                parse_failed || is_active,
                                "复制请求模板",
                                None,
                                ActionTarget::Repeater,
                                &rep_plugin_actions,
                                clipboard,
                                ui,
                            );
                            if out.edited {
                                edited = true;
                            }
                            if let Some(ai) = out.ai_action {
                                action = Some(FuzzViewAction::TemplateAiAction(ai));
                            }
                            if let Some((inv, selection)) = out.plugin_action {
                                action = Some(FuzzViewAction::TemplatePluginAction {
                                    inv,
                                    selection,
                                    selection_range: out.plugin_selection_range,
                                });
                            }
                        });
                    })
                    .second(|ui| {
                        // Right Pane: Clean 2-tab config (载荷 | 并发与匹配)
                        ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                            let right_hdr_w = ui.available_width();
                            ui.flow()
                                .w_fill()
                                .min_w(0)
                                .min_h(34)
                                .px(12)
                                .py(6)
                                .gap_x(8)
                                .gap_y(4)
                                .items_center()
                                .bg(t.background)
                                .children(|ui| {
                                    ui.segmented(&mut rep.fuzz.config_tab)
                                        .small()
                                        .aria_label("Fuzz 配置分类")
                                        .children(|g| {
                                            g.item(FuzzConfigTab::Payloads, "载荷");
                                            g.item(FuzzConfigTab::Options, "并发与匹配");
                                        });
                                    if let Some(est) = est_total {
                                        ui.badge(format_args!("预计 {est} 请求"))
                                            .tone(if est > 0 {
                                                Tone::Accent
                                            } else {
                                                Tone::Neutral
                                            });
                                    } else {
                                        ui.badge("字典文件").tone(Tone::Neutral);
                                    }
                                    if right_hdr_w >= 430.0 {
                                        ui.spacer();
                                    }
                                    if ui
                                        .button("AI 生成载荷")
                                        .icon(IconName::Sparkle)
                                        .small()
                                        .ghost()
                                        .tooltip("将当前模板发给 AI 生成针对性测试载荷")
                                        .aria_label("AI 生成 Fuzz 载荷")
                                        .clicked()
                                    {
                                        action = Some(FuzzViewAction::AskAiGeneratePayloads);
                                    }
                                });
                            ui.separator();

                            ui.scroll()
                                .fill()
                                .min_h(0)
                                .p(14)
                                .gap(12)
                                .children(|ui| {
                                    let set_idx = rep
                                        .fuzz
                                        .active_set_index
                                        .min(rep.fuzz.payload_sets.len().saturating_sub(1));

                                    match rep.fuzz.config_tab {
                                        FuzzConfigTab::Payloads => {
                                            // Attack mode
                                            ui.row().w_fill().gap(10).items_center().children(|ui| {
                                                ui.text("攻击模式").text_size(12.0).muted().w(60);
                                                ui.select(
                                                    &mut rep.fuzz.attack_mode,
                                                    &AttackMode::OPTIONS,
                                                )
                                                .small()
                                                .w(212)
                                                .disabled(is_active)
                                                .aria_label("Fuzzer 攻击模式");
                                            });

                                            // Multi-set pills (Pitchfork / Cluster Bomb)
                                            if needed_sets > 1 {
                                                ui.row()
                                                    .w_fill()
                                                    .gap(10)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.text("载荷位置")
                                                            .text_size(12.0)
                                                            .muted()
                                                            .w(60);
                                                        ui.flow()
                                                            .w_fill()
                                                            .gap(6)
                                                            .items_center()
                                                            .children(|ui| {
                                                                for i in 0..needed_sets {
                                                                    ui.key(i, |ui| {
                                                                        let active =
                                                                            rep.fuzz.active_set_index
                                                                                == i;
                                                                        let preview = pos_previews
                                                                            .get(i)
                                                                            .map(String::as_str)
                                                                            .unwrap_or("");
                                                                        let label = if preview
                                                                            .is_empty()
                                                                        {
                                                                            format!(
                                                                                "载荷集 #{}",
                                                                                i + 1
                                                                            )
                                                                        } else {
                                                                            format!(
                                                                                "#{} {preview}",
                                                                                i + 1
                                                                            )
                                                                        };
                                                                        let btn =
                                                                            ui.button(label).small();
                                                                        let resp = if active {
                                                                            btn.primary().response()
                                                                        } else {
                                                                            btn.outline().response()
                                                                        };
                                                                        if resp.clicked() {
                                                                            rep.fuzz
                                                                                .active_set_index =
                                                                                i;
                                                                        }
                                                                    });
                                                                }
                                                            });
                                                    });
                                            }

                                            if let Some(set) =
                                                rep.fuzz.payload_sets.get_mut(set_idx)
                                            {
                                                let src_row_w = ui.available_width();
                                                ui.flow()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .gap_x(10)
                                                    .gap_y(6)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.text("载荷来源")
                                                            .text_size(12.0)
                                                            .muted()
                                                            .w(60);
                                                        ui.select(
                                                            &mut set.kind,
                                                            &PayloadSourceKind::OPTIONS,
                                                        )
                                                        .small()
                                                        .w(124)
                                                        .disabled(is_active)
                                                        .aria_label("Fuzzer 载荷来源");
                                                        if let Some(cnt) =
                                                            set_counts.get(set_idx).copied().flatten()
                                                        {
                                                            ui.text(format_args!(
                                                                "当前集 {cnt} 条"
                                                            ))
                                                            .text_size(11.5)
                                                            .muted()
                                                            .tabular_nums(true);
                                                        }
                                                        if src_row_w >= 360.0 {
                                                            ui.spacer();
                                                        }
                                                        if set.kind == PayloadSourceKind::List
                                                            && !set.list_text.is_empty()
                                                            && ui
                                                                .button("清空")
                                                                .small()
                                                                .ghost()
                                                                .disabled(is_active)
                                                                .clicked()
                                                        {
                                                            set.list_text.clear();
                                                        }
                                                    });

                                                match set.kind {
                                                    PayloadSourceKind::List => {
                                                        let mut ta = ui
                                                            .textarea(&mut set.list_text)
                                                            .placeholder(
                                                                "每行一条载荷，例如:\nadmin\ntest\n1001",
                                                            )
                                                            .mono()
                                                            .h(260)
                                                            .w_fill()
                                                            .aria_label("Fuzzer 手动载荷列表");
                                                        if is_active {
                                                            ta = ta.read_only();
                                                        }
                                                        let _ = ta.response();
                                                    }
                                                    PayloadSourceKind::Numbers => {
                                                        ui.flow()
                                                            .w_fill()
                                                            .gap_x(10)
                                                            .gap_y(8)
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.row()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        ui.text("起始")
                                                                            .text_size(12.0)
                                                                            .muted();
                                                                        let mut inp = ui
                                                                            .text_input(
                                                                                &mut set.num_start,
                                                                            )
                                                                            .mono()
                                                                            .small()
                                                                            .w(74)
                                                                            .aria_label(
                                                                                "数字序列起始",
                                                                            );
                                                                        if is_active {
                                                                            inp = inp.read_only();
                                                                        }
                                                                        let _ = inp.response();
                                                                    });
                                                                ui.row()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        ui.text("结束")
                                                                            .text_size(12.0)
                                                                            .muted();
                                                                        let mut inp = ui
                                                                            .text_input(
                                                                                &mut set.num_end,
                                                                            )
                                                                            .mono()
                                                                            .small()
                                                                            .w(74)
                                                                            .aria_label(
                                                                                "数字序列结束",
                                                                            );
                                                                        if is_active {
                                                                            inp = inp.read_only();
                                                                        }
                                                                        let _ = inp.response();
                                                                    });
                                                                ui.row()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        ui.text("步长")
                                                                            .text_size(12.0)
                                                                            .muted();
                                                                        let mut inp = ui
                                                                            .text_input(
                                                                                &mut set.num_step,
                                                                            )
                                                                            .mono()
                                                                            .small()
                                                                            .w(54)
                                                                            .aria_label(
                                                                                "数字序列步长",
                                                                            );
                                                                        if is_active {
                                                                            inp = inp.read_only();
                                                                        }
                                                                        let _ = inp.response();
                                                                    });
                                                                ui.row()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        ui.text("补零宽")
                                                                            .text_size(12.0)
                                                                            .muted();
                                                                        let mut inp = ui
                                                                            .text_input(
                                                                                &mut set.num_pad,
                                                                            )
                                                                            .mono()
                                                                            .small()
                                                                            .w(46)
                                                                            .aria_label(
                                                                                "数字序列补零宽度",
                                                                            );
                                                                        if is_active {
                                                                            inp = inp.read_only();
                                                                        }
                                                                        let _ = inp.response();
                                                                    });
                                                                with_toolbar_controls(ui, |ui| {
                                                                    ui.checkbox(
                                                                        &mut set.num_hex,
                                                                        "十六进制",
                                                                    )
                                                                    .disabled(is_active)
                                                                    .aria_label(
                                                                        "数字序列十六进制",
                                                                    );
                                                                });
                                                            });
                                                        if let Some(sample) =
                                                            format_number_sample(set)
                                                        {
                                                            ui.row()
                                                                .w_fill()
                                                                .p(10)
                                                                .rounded(6)
                                                                .bg(t.surface)
                                                                .border(1.0, t.border)
                                                                .children(|ui| {
                                                                    ui.text(sample.as_str())
                                                                        .mono()
                                                                        .text_size(11.5)
                                                                        .muted();
                                                                });
                                                        }
                                                    }
                                                    PayloadSourceKind::BuiltIn => {
                                                        ui.flow()
                                                            .w_fill()
                                                            .gap(8)
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.select(
                                                                    &mut set.builtin,
                                                                    &BuiltInPreset::OPTIONS,
                                                                )
                                                                .small()
                                                                .w(208)
                                                                .disabled(is_active)
                                                                .aria_label("Fuzzer 内置预设");
                                                                if ui
                                                                    .button("复制到手动列表编辑")
                                                                    .small()
                                                                    .outline()
                                                                    .disabled(is_active)
                                                                    .clicked()
                                                                {
                                                                    set.list_text = set
                                                                        .builtin
                                                                        .payloads()
                                                                        .join("\n");
                                                                    set.kind =
                                                                        PayloadSourceKind::List;
                                                                }
                                                            });
                                                        let preset = set.builtin;
                                                        let (preview_count, preview_text): (
                                                            usize,
                                                            Arc<String>,
                                                        ) = ui.local_mut(
                                                            ("fuzz_builtin_preview", set_idx),
                                                            || {
                                                                (
                                                                    None::<BuiltInPreset>,
                                                                    0usize,
                                                                    Arc::new(String::new()),
                                                                )
                                                            },
                                                            |cache| {
                                                                if cache.0 != Some(preset) {
                                                                    let preview_items =
                                                                        preset.payloads();
                                                                    let mut joined = String::new();
                                                                    for (i, s) in preview_items
                                                                        .iter()
                                                                        .take(10)
                                                                        .enumerate()
                                                                    {
                                                                        if i > 0 {
                                                                            joined.push('\n');
                                                                        }
                                                                        if s.is_empty() {
                                                                            joined.push_str(
                                                                                "(空串)",
                                                                            );
                                                                        } else {
                                                                            joined.push_str(s);
                                                                        }
                                                                    }
                                                                    cache.0 = Some(preset);
                                                                    cache.1 = preview_items.len();
                                                                    cache.2 = Arc::new(joined);
                                                                }
                                                                (cache.1, Arc::clone(&cache.2))
                                                            },
                                                        );
                                                        ui.column()
                                                            .w_fill()
                                                            .p(10)
                                                            .gap(4)
                                                            .rounded(6)
                                                            .bg(t.surface)
                                                            .border(1.0, t.border)
                                                            .children(|ui| {
                                                                ui.text(format_args!(
                                                                    "预设预览（共 {preview_count} 条）"
                                                                ))
                                                                .text_size(11.0)
                                                                .muted();
                                                                ui.text(preview_text.as_str())
                                                                    .mono()
                                                                    .text_size(11.5)
                                                                    .muted();
                                                            });
                                                    }
                                                    PayloadSourceKind::WordlistFile => {
                                                        ui.row()
                                                            .w_fill()
                                                            .gap(8)
                                                            .items_center()
                                                            .children(|ui| {
                                                                let mut inp = ui
                                                                    .text_input(&mut set.file_path)
                                                                    .placeholder(
                                                                        "相对工作区路径或本地字典绝对路径…",
                                                                    )
                                                                    .mono()
                                                                    .small()
                                                                    .w_fill()
                                                                    .aria_label(
                                                                        "Fuzzer 字典文件路径",
                                                                    );
                                                                if is_active {
                                                                    inp = inp.read_only();
                                                                }
                                                                let _ = inp.response();
                                                                if ui
                                                                    .button("选择文件")
                                                                    .icon(IconName::FolderOpen)
                                                                    .small()
                                                                    .outline()
                                                                    .disabled(is_active)
                                                                    .aria_label(
                                                                        "选择 Fuzzer 字典文件",
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        FuzzViewAction::PickWordlistFile(
                                                                            set_idx,
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                    }
                                                }

                                                // Clean quick encoding toggles
                                                ui.flow()
                                                    .w_fill()
                                                    .gap_x(12)
                                                    .gap_y(6)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.text("快速编码")
                                                            .text_size(11.5)
                                                            .muted();
                                                        with_toolbar_controls(ui, |ui| {
                                                            ui.checkbox(
                                                                &mut set.transform.url_encode,
                                                                "URL 编码",
                                                            )
                                                            .disabled(is_active);
                                                            ui.checkbox(
                                                                &mut set.transform.base64_encode,
                                                                "Base64",
                                                            )
                                                            .disabled(is_active);
                                                            ui.checkbox(
                                                                &mut set.transform.skip_empty,
                                                                "忽略空行",
                                                            )
                                                            .disabled(is_active);
                                                        });
                                                    });
                                            }
                                        }
                                        FuzzConfigTab::Options => {
                                            // Section 1: Concurrency & Throttle
                                            ui.column().w_fill().gap(8).children(|ui| {
                                                ui.text("并发与超时").text_size(12.5);
                                                ui.text("控制并发请求数与节奏，底层自动复用 proxy.toml 上游与 TLS 配置。")
                                                    .text_size(11.5)
                                                    .muted();
                                                ui.flow()
                                                    .w_fill()
                                                    .gap_x(12)
                                                    .gap_y(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.row()
                                                            .gap(6)
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.text("并发数")
                                                                    .text_size(12.0)
                                                                    .muted();
                                                                let mut conc: i32 = rep
                                                                    .fuzz
                                                                    .concurrency_text
                                                                    .trim()
                                                                    .parse::<i32>()
                                                                    .unwrap_or(10)
                                                                    .clamp(1, 64);
                                                                let mut ni = ui
                                                                    .number_input(&mut conc, 1..=64)
                                                                    .step(1)
                                                                    .small()
                                                                    .w(86)
                                                                    .aria_label("Fuzzer 并发数");
                                                                if is_active {
                                                                    ni = ni.disabled(true);
                                                                }
                                                                if ni.changed() && !is_active {
                                                                    rep.fuzz.concurrency_text =
                                                                        conc.to_string();
                                                                }
                                                            });
                                                        ui.row()
                                                            .gap(6)
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.text("延迟 (ms)")
                                                                    .text_size(12.0)
                                                                    .muted();
                                                                let mut delay: i32 = rep
                                                                    .fuzz
                                                                    .delay_ms_text
                                                                    .trim()
                                                                    .parse::<i32>()
                                                                    .unwrap_or(0)
                                                                    .clamp(0, 60_000);
                                                                let mut ni = ui
                                                                    .number_input(
                                                                        &mut delay,
                                                                        0..=60_000,
                                                                    )
                                                                    .step(50)
                                                                    .small()
                                                                    .w(96)
                                                                    .aria_label(
                                                                        "Fuzzer 请求延迟毫秒",
                                                                    );
                                                                if is_active {
                                                                    ni = ni.disabled(true);
                                                                }
                                                                if ni.changed() && !is_active {
                                                                    rep.fuzz.delay_ms_text =
                                                                        delay.to_string();
                                                                }
                                                            });
                                                        ui.row()
                                                            .gap(6)
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.text("超时 (s)")
                                                                    .text_size(12.0)
                                                                    .muted();
                                                                let mut timeout: i32 = rep
                                                                    .fuzz
                                                                    .timeout_secs_text
                                                                    .trim()
                                                                    .parse::<i32>()
                                                                    .unwrap_or(15)
                                                                    .clamp(1, 120);
                                                                let mut ni = ui
                                                                    .number_input(
                                                                        &mut timeout,
                                                                        1..=120,
                                                                    )
                                                                    .step(5)
                                                                    .small()
                                                                    .w(86)
                                                                    .aria_label("Fuzzer 超时秒数");
                                                                if is_active {
                                                                    ni = ni.disabled(true);
                                                                }
                                                                if ni.changed() && !is_active {
                                                                    rep.fuzz.timeout_secs_text =
                                                                        timeout.to_string();
                                                                }
                                                            });
                                                    });
                                            });

                                            ui.separator();

                                            // Section 2: Grep match rule
                                            ui.column().w_fill().gap(8).children(|ui| {
                                                ui.text("响应 Grep 高亮").text_size(12.5);
                                                ui.text("响应头或响应体命中关键词/正则时，在结果表中标绿高亮并支持一键筛选。")
                                                    .text_size(11.5)
                                                    .muted();
                                                ui.row()
                                                    .w_fill()
                                                    .gap(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                        let mut grep_inp = ui
                                                            .text_input(&mut rep.fuzz.grep_pattern)
                                                            .placeholder(
                                                                "例如: admin / flag\\{.+\\}",
                                                            )
                                                            .mono()
                                                            .small()
                                                            .w_fill()
                                                            .aria_label("Fuzzer Grep 匹配关键字");
                                                        if is_active {
                                                            grep_inp = grep_inp.read_only();
                                                        }
                                                        let _ = grep_inp.response();
                                                        with_toolbar_controls(ui, |ui| {
                                                            ui.checkbox(
                                                                &mut rep.fuzz.grep_regex,
                                                                "正则",
                                                            )
                                                            .disabled(is_active)
                                                            .aria_label("Fuzzer Grep 正则模式");
                                                        });
                                                    });
                                            });

                                            ui.separator();

                                            // Section 3: Active payload set prefix/suffix
                                            if let Some(set) =
                                                rep.fuzz.payload_sets.get_mut(set_idx)
                                            {
                                                ui.column().w_fill().gap(8).children(|ui| {
                                                    ui.text(format_args!(
                                                        "载荷前后缀（当前集 #{}）",
                                                        set_idx + 1
                                                    ))
                                                    .text_size(12.5);
                                                    ui.row()
                                                        .w_fill()
                                                        .gap(12)
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.row()
                                                                .w_fill()
                                                                .gap(6)
                                                                .items_center()
                                                                .children(|ui| {
                                                                    ui.text("前缀")
                                                                        .text_size(12.0)
                                                                        .muted();
                                                                    let mut inp = ui
                                                                        .text_input(
                                                                            &mut set
                                                                                .transform
                                                                                .prefix,
                                                                        )
                                                                        .mono()
                                                                        .small()
                                                                        .w_fill()
                                                                        .aria_label("载荷前缀");
                                                                    if is_active {
                                                                        inp = inp.read_only();
                                                                    }
                                                                    let _ = inp.response();
                                                                });
                                                            ui.row()
                                                                .w_fill()
                                                                .gap(6)
                                                                .items_center()
                                                                .children(|ui| {
                                                                    ui.text("后缀")
                                                                        .text_size(12.0)
                                                                        .muted();
                                                                    let mut inp = ui
                                                                        .text_input(
                                                                            &mut set
                                                                                .transform
                                                                                .suffix,
                                                                        )
                                                                        .mono()
                                                                        .small()
                                                                        .w_fill()
                                                                        .aria_label("载荷后缀");
                                                                    if is_active {
                                                                        inp = inp.read_only();
                                                                    }
                                                                    let _ = inp.response();
                                                                });
                                                        });
                                                });
                                            }
                                        }
                                    }
                                });
                            ui.row()
                                .w_fill()
                                .justify_center()
                                .px(16)
                                .py(14)
                                .bg(t.background)
                                .children(|ui| {
                                    ui.text("动态签名、加解密等复杂场景，可直接交给 AI 编写脚本")
                                        .text_size(11.5)
                                        .text_color(t.muted_foreground.alpha(0.65));
                                });
                        });
                    });

                if (split_w - before_w).abs() > 0.5 && avail_w > 1.0 {
                    rep.split_ratio = (split_w / avail_w).clamp(0.25, 0.75);
                }
            }

            FuzzViewStage::Results => {
                // =========================================================================
                // STAGE 2: RESULTS — Full-width Table + Bottom Side-by-Side Request/Response
                // =========================================================================
                let summary = rep.fuzz.cached_results_summary();
                let filtered_indices = rep.fuzz.ensure_filtered_sorted_indices_arc();
                let total_results = rep.fuzz.results.len();

                if total_results == 0 && !is_active {
                    ui.column().fill().center().gap(10).children(|ui| {
                        show_quiet_empty(
                            ui,
                            IconName::Zap,
                            "暂无 Fuzz 结果，回到「配置」标记 §...§ 与载荷后点击「开始 Fuzz」",
                        );
                        if ui
                            .button("返回配置")
                            .icon(IconName::ArrowLeft)
                            .small()
                            .outline()
                            .clicked()
                        {
                            rep.fuzz.stage = FuzzViewStage::Config;
                        }
                    });
                } else {
                    let (_, win_h) = ui.window_size();
                    let avail_h = (win_h - 140.0).max(340.0);
                    let min_v = 140.0_f32;
                    let max_v = (avail_h - min_v).max(min_v);
                    let mut top_h = (avail_h * rep.fuzz.right_vsplit_ratio).clamp(min_v, max_v);
                    let before_top_h = top_h;

                    ui.resizable(&mut top_h)
                        .vertical()
                        .min(min_v)
                        .max(max_v)
                        .min_rest(min_v)
                        .first(|ui| {
                            ui.column().fill().min_w(0).bg(t.background).children(|ui| {
                                // Clickable status-distribution pills + search/sort/anomaly controls
                                let bar_w = ui.available_width();
                                ui.flow()
                                    .w_fill()
                                    .min_w(0)
                                    .px(12)
                                    .py(6)
                                    .gap_x(6)
                                    .gap_y(6)
                                    .items_center()
                                    .bg(t.background)
                                    .children(|ui| {
                                        // Status distribution quick-filter pills
                                        let all_active = rep.fuzz.filter_status_code.is_none()
                                            && rep.fuzz.filter_status == "ALL";
                                        let all_btn = ui
                                            .button(format_args!("全部 {total_results}"))
                                            .small();
                                        if (if all_active {
                                            all_btn.primary().response()
                                        } else {
                                            all_btn.outline().response()
                                        })
                                        .clicked()
                                        {
                                            rep.fuzz.filter_status_code = None;
                                            rep.fuzz.filter_status = "ALL".to_owned();
                                        }

                                        for &(code, cnt) in summary.status_counts.iter().take(6) {
                                            ui.key(("st_pill", code), |ui| {
                                                let active =
                                                    rep.fuzz.filter_status_code == Some(code);
                                                let btn = ui
                                                    .button(format_args!("{code} ×{cnt}"))
                                                    .small();
                                                let resp = if active {
                                                    btn.primary().response()
                                                } else {
                                                    btn.outline().response()
                                                };
                                                if resp.clicked() {
                                                    if active {
                                                        rep.fuzz.filter_status_code = None;
                                                    } else {
                                                        rep.fuzz.filter_status_code = Some(code);
                                                        rep.fuzz.filter_status = "ALL".to_owned();
                                                    }
                                                }
                                            });
                                        }

                                        if summary.error_count > 0 {
                                            let active = rep.fuzz.filter_status_code.is_none()
                                                && rep.fuzz.filter_status == "ERR";
                                            let btn = ui
                                                .button(format_args!(
                                                    "错误 ×{}",
                                                    summary.error_count
                                                ))
                                                .small();
                                            if (if active {
                                                btn.danger().response()
                                            } else {
                                                btn.outline().response()
                                            })
                                            .clicked()
                                            {
                                                rep.fuzz.filter_status_code = None;
                                                rep.fuzz.filter_status = if active {
                                                    "ALL".to_owned()
                                                } else {
                                                    "ERR".to_owned()
                                                };
                                            }
                                        }

                                        if summary.grep_count > 0 {
                                            let active = rep.fuzz.filter_status_code.is_none()
                                                && rep.fuzz.filter_status == "GREP";
                                            let btn = ui
                                                .button(format_args!(
                                                    "★ Grep ×{}",
                                                    summary.grep_count
                                                ))
                                                .small();
                                            if (if active {
                                                btn.primary().response()
                                            } else {
                                                btn.outline().response()
                                            })
                                            .clicked()
                                            {
                                                rep.fuzz.filter_status_code = None;
                                                rep.fuzz.filter_status = if active {
                                                    "ALL".to_owned()
                                                } else {
                                                    "GREP".to_owned()
                                                };
                                            }
                                        }

                                        let est_filter_bar_w = 560.0
                                            + (summary.status_counts.len().min(6) as f32) * 78.0
                                            + if summary.error_count > 0 { 86.0 } else { 0.0 }
                                            + if summary.grep_count > 0 { 100.0 } else { 0.0 };
                                        if bar_w >= est_filter_bar_w.max(920.0) {
                                            ui.spacer();
                                        }

                                        ui.text_input(&mut rep.fuzz.filter_search)
                                            .placeholder("筛选 Payload / 状态码 / 备注")
                                            .icon(IconName::Search)
                                            .small()
                                            .w(188)
                                            .aria_label("筛选 Fuzz 结果");

                                        with_toolbar_controls(ui, |ui| {
                                            ui.checkbox(&mut rep.fuzz.hide_404, "隐藏 404");
                                            if summary.baseline_len.is_some()
                                                || summary.anomaly_count > 0
                                            {
                                                ui.checkbox(
                                                    &mut rep.fuzz.only_anomalies,
                                                    format_args!(
                                                        "仅看异常 ({})",
                                                        summary.anomaly_count
                                                    ),
                                                );
                                            }
                                        });

                                        with_chrome_icons(ui, |ui| {
                                            if ui
                                                .button("复制 CSV")
                                                .icon(IconName::Copy)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .tooltip("复制当前筛选结果为 CSV")
                                                .aria_label("复制 Fuzzer 结果 CSV")
                                                .clicked()
                                            {
                                                action = Some(FuzzViewAction::CopyCsv);
                                            }
                                            if ui
                                                .button("清空结果")
                                                .icon(IconName::Trash)
                                                .icon_only()
                                                .small()
                                                .ghost()
                                                .tooltip("清空全部 Fuzz 结果")
                                                .aria_label("清空 Fuzzer 结果")
                                                .clicked()
                                            {
                                                action = Some(FuzzViewAction::ClearResults);
                                            }
                                        });
                                    });
                                ui.separator();

                                if filtered_indices.is_empty() {
                                    ui.column().fill().center().gap(8).children(|ui| {
                                        if is_active && total_results == 0 {
                                            ui.spinner();
                                            ui.text("正在并发发送请求…").text_sm().muted();
                                        } else {
                                            show_quiet_empty(
                                                ui,
                                                IconName::Search,
                                                "当前筛选条件下无匹配结果",
                                            );
                                            if ui
                                                .button("重置筛选")
                                                .small()
                                                .outline()
                                                .clicked()
                                            {
                                                rep.fuzz.filter_search.clear();
                                                rep.fuzz.filter_status = "ALL".to_owned();
                                                rep.fuzz.filter_status_code = None;
                                                rep.fuzz.hide_404 = false;
                                                rep.fuzz.only_anomalies = false;
                                            }
                                        }
                                    });
                                } else {
                                    let columns = [
                                        TableColumn::new("#")
                                            .w(52)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Payload")
                                            .w_fill()
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Status")
                                            .w(74)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Length")
                                            .w(96)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Words")
                                            .w(74)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Lines")
                                            .w(68)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("Time")
                                            .w(78)
                                            .align(Align::End)
                                            .sortable()
                                            .resizable(),
                                        TableColumn::new("标记").w(84).sortable().resizable(),
                                        TableColumn::new("Note").w(156).sortable().resizable(),
                                    ];
                                    let mut selected_table_row = rep.fuzz.selected_filtered_row();
                                    let baseline_len = summary.baseline_len;
                                    let fuzz = &mut rep.fuzz;
                                    let results_ref = &fuzz.results;
                                    let table_resp = ui
                                        .table(&columns, filtered_indices.len())
                                        .row_height(28)
                                        .h_fill()
                                        .sort(&mut fuzz.table_sort)
                                        .column_widths(&mut fuzz.table_column_widths)
                                        .selected(&mut selected_table_row)
                                        .show(|row, visible_i| {
                                            let vec_idx = filtered_indices[visible_i];
                                            let item = &results_ref[vec_idx];
                                            let row_resp = row.response();
                                            let is_len_anomaly = baseline_len
                                                .is_some_and(|b| {
                                                    item.status_code > 0 && item.response_len != b
                                                });
                                            let is_anomaly = RepeaterFuzzState::is_item_anomaly(
                                                item,
                                                baseline_len,
                                            );
                                            let payload_str: Cow<'_, str> =
                                                match item.payloads.as_slice() {
                                                    [] => Cow::Borrowed(""),
                                                    [single] => Cow::Borrowed(single.as_str()),
                                                    many => Cow::Owned(many.join(" | ")),
                                                };
                                            row.text(format_args!("{}", item.index + 1))
                                                .tabular_nums(true)
                                                .muted();
                                            row.cell(|ui| {
                                                ui.text(payload_str.as_ref()).mono().truncate();
                                                ui.context_menu(&row_resp).children(|ui| {
                                                    dropdown_open = true;
                                                    if ui
                                                        .menu_item("保存为 Request")
                                                        .icon(IconName::Send)
                                                        .clicked()
                                                    {
                                                        action = Some(
                                                            FuzzViewAction::OpenResultInRepeater(
                                                                vec_idx,
                                                            ),
                                                        );
                                                    }
                                                    if let Some(ds) = show_downstream_forward_menu(
                                                        ui,
                                                        &downstream_menu,
                                                    ) {
                                                        action = Some(
                                                            FuzzViewAction::ForwardResultToDownstream(
                                                                vec_idx, ds,
                                                            ),
                                                        );
                                                    }
                                                    if ui
                                                        .menu_item("复制 Payload")
                                                        .icon(IconName::Copy)
                                                        .clicked()
                                                    {
                                                        action = Some(FuzzViewAction::CopyText(
                                                            payload_str.as_ref().to_owned(),
                                                            "已复制 Payload",
                                                        ));
                                                    }
                                                    if let Some(inv) = show_plugin_menu_items(
                                                        ui,
                                                        ActionTarget::Repeater,
                                                        &rep_plugin_actions,
                                                        false,
                                                        true,
                                                    ) {
                                                        action = Some(
                                                            FuzzViewAction::ResultPluginAction {
                                                                vec_idx,
                                                                target: ActionTarget::Repeater,
                                                                selection: None,
                                                                inv,
                                                            },
                                                        );
                                                    }
                                                    if let Some(ai) = show_ai_context_submenu(
                                                        ui, true, None, None, true,
                                                    ) {
                                                        action =
                                                            Some(FuzzViewAction::ResultAiAction(
                                                                vec_idx, ai,
                                                            ));
                                                    }
                                                });
                                            });
                                            if item.status_code > 0 {
                                                row.text(format_args!("{}", item.status_code))
                                                    .tabular_nums(true)
                                                    .text_color(status_color_for_fuzz(
                                                        item.status_code,
                                                        &t,
                                                    ));
                                            } else {
                                                row.text("ERR").text_color(t.danger);
                                            }
                                            if is_len_anomaly {
                                                row.text(format_args!("★ {}", item.response_len))
                                                    .tabular_nums(true)
                                                    .text_color(t.accent);
                                            } else {
                                                row.text(format_args!("{}", item.response_len))
                                                    .tabular_nums(true)
                                                    .muted();
                                            }
                                            row.text(format_args!("{}", item.word_count))
                                                .tabular_nums(true)
                                                .muted();
                                            row.text(format_args!("{}", item.line_count))
                                                .tabular_nums(true)
                                                .muted();
                                            row.text(format_args!("{}ms", item.duration_ms))
                                                .tabular_nums(true)
                                                .muted();
                                            row.cell(|ui| {
                                                ui.row().gap(4).items_center().children(|ui| {
                                                    if item.grep_matched {
                                                        ui.badge("Grep").tone(Tone::Success);
                                                    } else if let Some(err) =
                                                        item.error.as_deref()
                                                    {
                                                        ui.badge("错误")
                                                            .tone(Tone::Danger)
                                                            .tooltip(err);
                                                    } else if is_anomaly {
                                                        ui.badge("异常").tone(Tone::Accent);
                                                    } else if let Some(pos) =
                                                        item.position_index
                                                    {
                                                        ui.text(format_args!("§#{}", pos + 1))
                                                            .text_size(11.0)
                                                            .muted();
                                                    }
                                                });
                                            });
                                            row.cell(|ui| {
                                                if !item.note.is_empty() {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.text(item.note.as_str())
                                                                .text_size(11.5)
                                                                .muted()
                                                                .truncate()
                                                                .tooltip(item.note.as_str());
                                                        });
                                                }
                                            });
                                        });
                                    if table_resp.sort_changed() {
                                        fuzz.sync_sort_from_table();
                                    }
                                    let new_vec_idx = selected_table_row
                                        .and_then(|vi| filtered_indices.get(vi).copied());
                                    if new_vec_idx != rep.fuzz.selected_result_index {
                                        rep.fuzz.selected_result_index = new_vec_idx;
                                        inspector_dirty = true;
                                    }
                                }
                            });
                        })
                        .second(|ui| {
                            // Bottom full-width side-by-side Request | Response Inspector (matching History)
                            if let Some(vec_idx) = rep.fuzz.selected_result_index {
                                let sel_meta = rep.fuzz.results.get(vec_idx).map(|item| {
                                    (
                                        item.index + 1,
                                        item.payloads.join(" | "),
                                        item.status_code,
                                        item.duration_ms,
                                        item.response_len,
                                        item.response.is_some(),
                                    )
                                });
                                let avail_w = ui.available_width();
                                let (mut insp_w, min_p, max_p) = responsive_split_bounds(
                                    avail_w,
                                    rep.fuzz.inspector_split_ratio,
                                );
                                let before_insp_w = insp_w;

                                ui.resizable(&mut insp_w)
                                    .min(min_p)
                                    .max(max_p)
                                    .min_rest(min_p)
                                    .first(|ui| {
                                        // Left Inspector: Request
                                        ui.column()
                                            .fill()
                                            .min_w(0)
                                            .bg(t.background)
                                            .children(|ui| {
                                                let req_hdr_w = ui.available_width();
                                                let payload_cap =
                                                    if req_hdr_w < 480.0 { 12 } else { 24 };
                                                let note_w =
                                                    if req_hdr_w < 480.0 { 110.0 } else { 156.0 };
                                                let compact_save_btn = req_hdr_w < 400.0;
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
                                                        ui.text("Request").text_size(12.0);
                                                        if let Some((num, ref payload, ..)) =
                                                            sel_meta
                                                        {
                                                            ui.text(format_args!("#{num}"))
                                                                .text_size(11.5)
                                                                .muted()
                                                                .tabular_nums(true);
                                                            if !payload.is_empty() {
                                                                let short = truncate_str_chars(
                                                                    payload,
                                                                    payload_cap,
                                                                );
                                                                ui.badge(short)
                                                                    .tone(Tone::Neutral);
                                                            }
                                                        }
                                                        if let Some(item) =
                                                            rep.fuzz.results.get_mut(vec_idx)
                                                            && ui
                                                                .text_input(&mut item.note)
                                                                .placeholder("添加 Note 备注…")
                                                                .small()
                                                                .w(note_w)
                                                                .aria_label("Fuzzer 结果 Note 备注")
                                                                .changed()
                                                        {
                                                            note_edited = true;
                                                        }
                                                        ui.spacer();
                                                        let mut save_btn = ui
                                                            .button("保存为 Request")
                                                            .icon(IconName::Send)
                                                            .small()
                                                            .ghost()
                                                            .aria_label("保存为 Request")
                                                            .tooltip(
                                                                "以此结果新建 .http 请求标签页",
                                                            );
                                                        if compact_save_btn {
                                                            save_btn = save_btn.icon_only();
                                                        }
                                                        if save_btn.clicked() {
                                                            action = Some(
                                                                FuzzViewAction::OpenResultInRepeater(
                                                                    vec_idx,
                                                                ),
                                                            );
                                                        }
                                                    });
                                                ui.separator();
                                                let sel_payload_copy = sel_meta
                                                    .as_ref()
                                                    .map(|(_, p, ..)| p.clone())
                                                    .unwrap_or_default();
                                                let out = show_http_pane_canvas_with_menu(
                                                    &mut rep.fuzz.inspector_req_canvas,
                                                    &mut rep.fuzz.inspector_req_text,
                                                    "Fuzzer 请求报文",
                                                    true,
                                                    "复制请求报文",
                                                    None,
                                                    ActionTarget::Repeater,
                                                    &rep_plugin_actions,
                                                    clipboard,
                                                    ui,
                                                    |ui| {
                                                        ui.menu_separator();
                                                        if ui
                                                            .menu_item("保存为 Request")
                                                            .icon(IconName::Send)
                                                            .clicked()
                                                        {
                                                            action = Some(
                                                                FuzzViewAction::OpenResultInRepeater(
                                                                    vec_idx,
                                                                ),
                                                            );
                                                        }
                                                        if let Some(ds) =
                                                            show_downstream_forward_menu(
                                                                ui,
                                                                &downstream_menu,
                                                            )
                                                        {
                                                            action = Some(
                                                                FuzzViewAction::ForwardResultToDownstream(
                                                                    vec_idx, ds,
                                                                ),
                                                            );
                                                        }
                                                        if !sel_payload_copy.is_empty()
                                                            && ui
                                                                .menu_item("复制 Payload")
                                                                .icon(IconName::Copy)
                                                                .clicked()
                                                        {
                                                            action =
                                                                Some(FuzzViewAction::CopyText(
                                                                    sel_payload_copy.clone(),
                                                                    "已复制 Payload",
                                                                ));
                                                        }
                                                    },
                                                );
                                                if out.send_to_repeater_clicked {
                                                    action = Some(
                                                        FuzzViewAction::OpenResultInRepeater(
                                                            vec_idx,
                                                        ),
                                                    );
                                                }
                                                if let Some(ai) = out.ai_action {
                                                    action = Some(FuzzViewAction::ResultAiAction(
                                                        vec_idx, ai,
                                                    ));
                                                }
                                                if let Some((inv, selection)) = out.plugin_action {
                                                    action =
                                                        Some(FuzzViewAction::ResultPluginAction {
                                                            vec_idx,
                                                            target: ActionTarget::Repeater,
                                                            selection,
                                                            inv,
                                                        });
                                                }
                                            });
                                    })
                                    .second(|ui| {
                                        // Right Inspector: Response
                                        ui.column()
                                            .fill()
                                            .min_w(0)
                                            .bg(t.background)
                                            .children(|ui| {
                                                let resp_hdr_w = ui.available_width();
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
                                                        ui.text("Response").text_size(12.0);
                                                        if let Some((_, _, status, dur, len, _)) =
                                                            sel_meta
                                                            && status > 0
                                                        {
                                                            ui.badge(format_args!("{status}"))
                                                                .tone(status_tone(status));
                                                            if resp_hdr_w >= 390.0 {
                                                                ui.text(format_args!(
                                                                    "{dur}ms · {}",
                                                                    ByteSizeDisplay(len)
                                                                ))
                                                                .text_size(11.0)
                                                                .muted()
                                                                .tabular_nums(true);
                                                            }
                                                        }
                                                        ui.spacer();
                                                        if ui
                                                            .segmented(
                                                                &mut rep.fuzz.inspector_view_mode,
                                                            )
                                                            .small()
                                                            .aria_label("Fuzzer 响应格式")
                                                            .children(|g| {
                                                                g.item(PayloadViewMode::Raw, "Raw");
                                                                g.item(
                                                                    PayloadViewMode::Pretty,
                                                                    "Pretty",
                                                                );
                                                                g.item(
                                                                    PayloadViewMode::Render,
                                                                    "Render",
                                                                );
                                                            })
                                                        {
                                                            inspector_dirty = true;
                                                        }
                                                    });
                                                ui.separator();

                                                let has_resp = sel_meta.as_ref().is_some_and(|m| m.5);
                                                if rep.fuzz.inspector_view_mode
                                                    == PayloadViewMode::Render
                                                    && has_resp
                                                {
                                                    if let Some(rendered) =
                                                        rep.fuzz.inspector_rendered.as_ref()
                                                    {
                                                        let outcome = show_rendered_response(
                                                            rendered,
                                                            RenderViewConfig {
                                                                base_url: base_url.as_deref(),
                                                                allow_external,
                                                                native_webview_available,
                                                                content_key_salt: 0x4655_5A5A_u64
                                                                    ^ rep_id
                                                                    ^ ((vec_idx as u64) << 32),
                                                                context_menu: Some(
                                                                    RenderContextMenu {
                                                                        send_to_repeater_label:
                                                                            "保存为 Request",
                                                                        plugin_target:
                                                                            ActionTarget::RepeaterResponse,
                                                                        plugin_actions: &resp_plugin_actions,
                                                                    },
                                                                ),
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
                                                                    action = Some(
                                                                        FuzzViewAction::OpenInBrowser,
                                                                    );
                                                                }
                                                                RenderViewAction::CopyText(
                                                                    text,
                                                                    msg,
                                                                ) => {
                                                                    action = Some(
                                                                        FuzzViewAction::CopyText(
                                                                            text, msg,
                                                                        ),
                                                                    );
                                                                }
                                                                RenderViewAction::ToggleExternalResources(
                                                                    allow,
                                                                ) => {
                                                                    action = Some(
                                                                        FuzzViewAction::ToggleExternalResources(
                                                                            allow,
                                                                        ),
                                                                    );
                                                                }
                                                                RenderViewAction::SendToRepeater => {
                                                                    action = Some(
                                                                        FuzzViewAction::OpenResultInRepeater(
                                                                            vec_idx,
                                                                        ),
                                                                    );
                                                                }
                                                                RenderViewAction::AiAction(ai) => {
                                                                    action = Some(
                                                                        FuzzViewAction::ResultAiAction(
                                                                            vec_idx, ai,
                                                                        ),
                                                                    );
                                                                }
                                                                RenderViewAction::RunPluginAction(
                                                                    inv,
                                                                ) => {
                                                                    action = Some(
                                                                        FuzzViewAction::ResultPluginAction {
                                                                            vec_idx,
                                                                            target: ActionTarget::RepeaterResponse,
                                                                            selection: None,
                                                                            inv,
                                                                        },
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    } else {
                                                        ui.column().fill().center().children(
                                                            |ui| {
                                                                show_quiet_empty(
                                                                    ui,
                                                                    IconName::Eye,
                                                                    "正在准备渲染预览…",
                                                                );
                                                            },
                                                        );
                                                    }
                                                } else {
                                                    if let Some(notice) =
                                                        rep.fuzz.inspector_resp_notice.as_deref()
                                                    {
                                                        ui.row().w_fill().px(10).pt(6).children(
                                                            |ui| {
                                                                ui.alert(format_args!("{notice}"))
                                                                    .title("响应体安全预览")
                                                                    .warning();
                                                            },
                                                        );
                                                    }
                                                    let sel_payload_copy = sel_meta
                                                        .as_ref()
                                                        .map(|(_, p, ..)| p.clone())
                                                        .unwrap_or_default();
                                                    let out = show_http_pane_canvas_with_menu(
                                                        &mut rep.fuzz.inspector_resp_canvas,
                                                        &mut rep.fuzz.inspector_resp_text,
                                                        "Fuzzer 响应报文",
                                                        true,
                                                        "复制响应报文",
                                                        None,
                                                        ActionTarget::RepeaterResponse,
                                                        &resp_plugin_actions,
                                                        clipboard,
                                                        ui,
                                                        |ui| {
                                                            ui.menu_separator();
                                                            if ui
                                                                .menu_item("保存为 Request")
                                                                .icon(IconName::Send)
                                                                .clicked()
                                                            {
                                                                action = Some(
                                                                    FuzzViewAction::OpenResultInRepeater(
                                                                        vec_idx,
                                                                    ),
                                                                );
                                                            }
                                                            if let Some(ds) =
                                                                show_downstream_forward_menu(
                                                                    ui,
                                                                    &downstream_menu,
                                                                )
                                                            {
                                                                action = Some(
                                                                    FuzzViewAction::ForwardResultToDownstream(
                                                                        vec_idx, ds,
                                                                    ),
                                                                );
                                                            }
                                                            if !sel_payload_copy.is_empty()
                                                                && ui
                                                                    .menu_item("复制 Payload")
                                                                    .icon(IconName::Copy)
                                                                    .clicked()
                                                            {
                                                                action =
                                                                    Some(FuzzViewAction::CopyText(
                                                                        sel_payload_copy.clone(),
                                                                        "已复制 Payload",
                                                                    ));
                                                            }
                                                        },
                                                    );
                                                    if out.send_to_repeater_clicked {
                                                        action = Some(
                                                            FuzzViewAction::OpenResultInRepeater(
                                                                vec_idx,
                                                            ),
                                                        );
                                                    }
                                                    if let Some(ai) = out.ai_action {
                                                        action = Some(
                                                            FuzzViewAction::ResultAiAction(
                                                                vec_idx, ai,
                                                            ),
                                                        );
                                                    }
                                                    if let Some((inv, selection)) =
                                                        out.plugin_action
                                                    {
                                                        action = Some(
                                                            FuzzViewAction::ResultPluginAction {
                                                                vec_idx,
                                                                target:
                                                                    ActionTarget::RepeaterResponse,
                                                                selection,
                                                                inv,
                                                            },
                                                        );
                                                    }
                                                }
                                            });
                                    });

                                if (insp_w - before_insp_w).abs() > 0.5 && avail_w > 1.0 {
                                    rep.fuzz.inspector_split_ratio =
                                        (insp_w / avail_w).clamp(0.25, 0.75);
                                }
                            } else {
                                ui.column().fill().center().bg(t.background).children(|ui| {
                                    show_quiet_empty(
                                        ui,
                                        IconName::Eye,
                                        "点击上方任意 Fuzz 结果行即可左右对照 Request 与 Response",
                                    );
                                });
                            }
                        });

                    if (top_h - before_top_h).abs() > 0.5 && avail_h > 1.0 {
                        rep.fuzz.right_vsplit_ratio = (top_h / avail_h).clamp(0.22, 0.78);
                    }
                }
            }
        }
    });

    if target_edited && !rep.parse_failed && !rep.error_is_send && rep.validated_target().is_ok() {
        rep.error = None;
    }
    if edited && !rep.parse_failed {
        let now_dirty = rep.compute_dirty();
        rep.dirty = now_dirty;
        if now_dirty && rep.path.is_some() {
            rep.auto_save_due_at = Some(ui.elapsed() + std::time::Duration::from_millis(300));
            ui.request_repaint_after(std::time::Duration::from_millis(300));
        } else {
            rep.auto_save_due_at = None;
        }
    }
    if inspector_dirty {
        rep.fuzz.sync_inspector();
    }
    if note_edited {
        rep.fuzz.bump_results_rev();
        rep.fuzz.note_save_due_at = Some(ui.elapsed() + std::time::Duration::from_millis(400));
        ui.request_repaint_after(std::time::Duration::from_millis(400));
    }

    let csv_to_copy = if matches!(action, Some(FuzzViewAction::CopyCsv)) {
        let filtered = rep.fuzz.filtered_sorted_indices();
        Some(build_results_csv(rep, &filtered))
    } else {
        None
    };

    if dropdown_open {
        app.preview_webview_obscured = true;
    }
    if webview_slot.is_some() {
        app.preview_webview_slot = webview_slot;
    }
    if auto_save_due_fired {
        app.auto_save_repeater_tab(tab_id, rep_id, false);
    }
    if note_save_due_fired {
        app.persist_fuzz_results_for_tab(rep_id, false);
    }

    if let Some(act) = action {
        match act {
            FuzzViewAction::Start => app.start_repeater_fuzz(rep_id),
            FuzzViewAction::Pause => app.pause_repeater_fuzz(rep_id),
            FuzzViewAction::Resume => app.resume_repeater_fuzz(rep_id),
            FuzzViewAction::Stop => app.stop_repeater_fuzz(rep_id),
            FuzzViewAction::BrowserPicker(ba) => match ba {
                BrowserPickerAction::SetSelection(sel) => {
                    if let Some(rep) = app.repeaters.get_mut(&rep_id) {
                        rep.browser_target = sel;
                    }
                }
                BrowserPickerAction::OpenOriginInBrowser(origin) => {
                    if let Some(rep) = app.repeaters.get_mut(&rep_id) {
                        rep.browser_target = BrowserTargetSelection::AutoOrigin;
                    }
                    app.browser_console_new_tab(Some(origin.clone()));
                    app.set_status_message(format!(
                        "已在浏览器打开同源标签页：{origin}（就绪后即可开始 Fuzz）"
                    ));
                }
                BrowserPickerAction::RefreshTargets => app.browser_console_refresh_targets(),
                BrowserPickerAction::OpenPreScript => app.open_browser_console_pre_script(),
                BrowserPickerAction::OpenConsole => app.open_browser_console_tab(),
            },
            FuzzViewAction::ClearResults => app.clear_repeater_fuzz_results(rep_id),
            FuzzViewAction::CopyCsv => {
                if let Some(csv) = csv_to_copy {
                    app.clipboard.write_text(ui, &csv);
                    app.status_message = Some("已复制 Fuzzer 结果 CSV".to_owned());
                }
            }
            FuzzViewAction::AskAiGeneratePayloads => app.ask_ai_generate_fuzz_payloads(rep_id),
            FuzzViewAction::PickWordlistFile(set_idx) => {
                app.pending_fuzz_wordlist_target = Some((rep_id, set_idx));
                let dialog = FileDialog::open_file()
                    .title("选择 Fuzzer 字典文件")
                    .filter("文本字典", &["txt", "dict", "lst", "csv", "json"]);
                app.show_file_dialog(ui, DialogPurpose::PickFuzzWordlist, dialog);
            }
            FuzzViewAction::OpenResultInRepeater(vec_idx) => {
                app.open_fuzz_result_in_new_repeater(rep_id, vec_idx);
            }
            FuzzViewAction::ForwardResultToDownstream(vec_idx, ds) => {
                app.forward_fuzz_result_to_downstream(rep_id, vec_idx, ds.as_deref());
            }
            FuzzViewAction::ResultAiAction(vec_idx, ai) => {
                app.trigger_fuzz_result_ai_action(rep_id, vec_idx, ai);
            }
            FuzzViewAction::CopyText(text, msg) => {
                app.clipboard.write_text(ui, &text);
                app.status_message = Some(msg.to_owned());
            }
            FuzzViewAction::OpenInBrowser => app.open_repeater_response_in_browser(rep_id),
            FuzzViewAction::ToggleExternalResources(allow) => {
                app.preview_allow_external = allow;
            }
            FuzzViewAction::TemplateAiAction(ai) => app.trigger_repeater_ai_action(rep_id, ai),
            FuzzViewAction::TemplatePluginAction {
                inv,
                selection,
                selection_range,
            } => app.trigger_repeater_plugin_action(
                tab_id,
                rep_id,
                ActionTarget::Repeater,
                selection,
                selection_range,
                !inline_editable,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
            FuzzViewAction::ResultPluginAction {
                vec_idx,
                target,
                selection,
                inv,
            } => app.trigger_fuzz_result_plugin_action(
                rep_id,
                vec_idx,
                target,
                selection,
                inv.plugin_id,
                inv.plugin_name,
                inv.action_id,
                inv.action_title,
            ),
        }
    }
}

fn status_color_for_fuzz(code: u16, t: &cpui::Theme) -> cpui::Color {
    match code {
        200..=299 => t.success,
        300..=399 => t.accent,
        400..=499 => t.warning,
        500..=599 => t.danger,
        _ => t.muted_foreground,
    }
}
