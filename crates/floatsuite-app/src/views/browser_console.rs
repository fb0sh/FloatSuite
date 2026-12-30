//! Authentic Chrome DevTools-inspired interactive `.floatsuite/console.browser` REPL:
//! - Clean hairline-separated DevTools log stream (no heavy cards, syntax-colored return values,
//!   inline expand/collapse, one-click copy & re-run, auto-scroll to newest entry)
//! - Seamless bottom `›` REPL prompt: `Enter` executes (`Shift+Enter` or unclosed brackets insert
//!   newline), `↑`/`↓` cycles command history preserving draft, `Tab` accepts live DevTools
//!   completions (`document.*`, `localStorage`, `location.*`, `await fetch(...)`, `$(...)`, `clear()`),
//!   and `⌘/Ctrl+L` clears the console.

use cpui::{Color, FontKind, IconName, Key, Sizing, Tone, Ui};

use crate::backend::BrowserConsoleSource;
use crate::state::{FloatSuiteApp, SettingsSection};

enum ConsoleAction {
    LaunchGuiBrowser(Option<String>),
    StartMoli,
    RescanBrowsers,
    OpenBrowserSettings,
    ConnectManualCdp,
    Disconnect,
    RefreshTargets,
    SelectTarget(String),
    NewTab,
    Navigate,
    RunJs(String),
    LoadIntoPrompt(String),
    AcceptCompletion(String),
    HistoryPrev,
    HistoryNext,
    SetFilter(Option<BrowserConsoleSource>),
    TogglePreRequestPanel,
    TogglePreRequestEnabled(bool),
    ToggleExpandEntry(u64),
    SaveConsoleFile,
    ClearEntries,
    DismissError,
    CopyText(String),
}

/// Curated Chrome DevTools Console completions (`(snippet, short_hint)`).
const DEVTOOLS_COMPLETIONS: &[(&str, &str)] = &[
    ("document.cookie", "读取当前页面 Cookie"),
    ("document.title", "当前页面标题"),
    ("document.URL", "当前页面完整 URL"),
    (
        "Array.from(document.scripts).map(s => s.src).filter(Boolean)",
        "列出页面所有外链 JS",
    ),
    ("Array.from(document.forms).map(f => ({ action: f.action, method: f.method }))", "列出页面表单"),
    ("document.querySelector('')", "查找单个 DOM 元素"),
    ("document.querySelectorAll('')", "查找全部匹配 DOM 元素"),
    ("localStorage", "查看 localStorage"),
    ("({ ...localStorage })", "展开全部 localStorage 键值"),
    ("({ ...sessionStorage })", "展开全部 sessionStorage 键值"),
    ("location.href", "当前地址栏 URL"),
    ("location.origin", "当前站点 Origin"),
    ("({ title: document.title, href: location.href, origin: location.origin })", "页面基础元信息"),
    ("Object.keys(window).filter(k => !k.startsWith('webkit'))", "列出全局 window 键"),
    (
        "await fetch('/api/', { credentials: 'include' }).then(r => r.text())",
        "复用登录态发送 fetch 请求",
    ),
    ("navigator.userAgent", "当前浏览器 User-Agent"),
    ("$('form')", "DevTools 选择器 $()"),
    ("$$('a[href]').map(a => a.href)", "DevTools 选择器 $$() 提取链接"),
    ("$_", "上一次求值结果"),
    ("clear()", "清空控制台输出"),
];

fn matching_completions(input: &str) -> Vec<(&'static str, &'static str)> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return Vec::new();
    }
    let low = trimmed.to_ascii_lowercase();
    let mut exact_prefix = Vec::new();
    let mut contains = Vec::new();
    for &(cand, hint) in DEVTOOLS_COMPLETIONS {
        let clow = cand.to_ascii_lowercase();
        if clow == low {
            continue;
        }
        if clow.starts_with(&low) {
            exact_prefix.push((cand, hint));
        } else if low.len() >= 2 && clow.contains(&low) {
            contains.push((cand, hint));
        }
    }
    exact_prefix.extend(contains);
    exact_prefix.truncate(5);
    exact_prefix
}

/// Returns `true` when `code` appears incomplete (unclosed brackets/braces/parens or trailing `=>`),
/// so pressing `Enter` inserts a newline like Chrome DevTools Console instead of throwing a syntax error.
fn has_unclosed_delimiters(code: &str) -> bool {
    let mut parens = 0i32;
    let mut brackets = 0i32;
    let mut braces = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in code.chars() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' | '`' => in_quote = Some(ch),
            '(' => parens += 1,
            ')' => parens -= 1,
            '[' => brackets += 1,
            ']' => brackets -= 1,
            '{' => braces += 1,
            '}' => braces -= 1,
            _ => {}
        }
    }
    let trimmed = code.trim_end();
    in_quote.is_some()
        || parens > 0
        || brackets > 0
        || braces > 0
        || trimmed.ends_with("=>")
        || trimmed.ends_with('\\')
}

fn source_tone(src: BrowserConsoleSource) -> Tone {
    match src {
        BrowserConsoleSource::Manual => Tone::Accent,
        BrowserConsoleSource::Repeater => Tone::Success,
        BrowserConsoleSource::Fuzzer => Tone::Warning,
        BrowserConsoleSource::Proxy => Tone::Accent,
        BrowserConsoleSource::Agent => Tone::Accent,
        BrowserConsoleSource::Plugin => Tone::Neutral,
    }
}

fn short_target_label(title: &str, url: &str) -> String {
    let base = if !title.trim().is_empty() {
        title.trim()
    } else if !url.trim().is_empty() {
        url.trim()
    } else {
        "空白标签页"
    };
    let mut out = String::new();
    for (idx, ch) in base.chars().enumerate() {
        if idx >= 28 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Hard-wraps ultra-long unbroken lines (such as `document.cookie` or minified JS) at `max_cols`
/// display characters so monospace output never pushes the right floating card past the viewport.
/// Returns `(wrapped_text, was_truncated, total_wrapped_lines)`.
fn soft_wrap_long_lines(
    text: &str,
    max_cols: usize,
    max_lines: Option<usize>,
) -> (String, bool, usize) {
    let cap = max_cols.max(36);
    let mut all_lines: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            all_lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cols = 0usize;
        for ch in raw_line.chars() {
            let w = if ch.is_ascii() { 1 } else { 2 };
            if cols + w > cap && !cur.is_empty() {
                all_lines.push(std::mem::take(&mut cur));
                cols = 0;
            }
            cur.push(ch);
            cols += w;
        }
        if !cur.is_empty() {
            all_lines.push(cur);
        }
    }
    let total = all_lines.len();
    if let Some(limit) = max_lines
        && total > limit
    {
        let sliced = all_lines[..limit].join("\n");
        return (sliced, true, total);
    }
    (all_lines.join("\n"), false, total)
}

fn value_color(value_type: &str, ok: bool, is_dark: bool, t: &cpui::Theme) -> Color {
    if !ok || value_type == "error" {
        return t.danger;
    }
    match value_type {
        "string" => {
            if is_dark {
                Color::hex(0x5eead4)
            } else {
                Color::hex(0x0f766e)
            }
        }
        "number" | "boolean" | "bigint" => {
            if is_dark {
                Color::hex(0x60a5fa)
            } else {
                Color::hex(0x1d4ed8)
            }
        }
        "undefined" | "null" | "symbol" => t.muted_foreground,
        "http" => {
            if is_dark {
                Color::hex(0x86efac)
            } else {
                Color::hex(0x15803d)
            }
        }
        _ => t.foreground,
    }
}

/// Renders the interactive Chrome DevTools-style `console.browser` REPL tab.
pub fn show_browser_console_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let divider_color = if is_dark {
        Color::hex(0x28303e)
    } else {
        Color::hex(0xe7ebf2)
    };
    let row_divider = if is_dark {
        Color::hex(0x232a36)
    } else {
        Color::hex(0xf0f2f7)
    };
    let err_bg = if is_dark {
        Color::hex(0x31191f)
    } else {
        Color::hex(0xfef2f2)
    };
    let err_border = if is_dark {
        Color::hex(0x6b2833)
    } else {
        Color::hex(0xfecaca)
    };
    let prompt_focus_bg = if is_dark {
        Color::hex(0x1a202c)
    } else {
        Color::hex(0xf9fbff)
    };
    let completion_bg = if is_dark {
        Color::hex(0x1e2430)
    } else {
        Color::hex(0xf7f9fc)
    };

    let gui_browsers: Vec<(String, String)> = app
        .browser
        .detected
        .iter()
        .filter(|b| b.supports_gui)
        .map(|b| (b.id.clone(), b.name.clone()))
        .collect();
    let moli_installed = app
        .browser
        .detected
        .iter()
        .any(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli);
    let preferred_browser = app.effective_config().browser.preferred_browser;

    let connected = app.browser_console.connected;
    let connecting = app.browser_console.connecting;
    let managed_moli = app.browser_console.managed_moli;
    let engine_label = app.browser_console.engine_label.clone();
    let browser_product = app.browser_console.browser_product.clone();
    let cdp_http_url = app.browser_console.cdp_http_url.clone();
    let targets = app.browser_console.targets.clone();
    let selected_target_id = app.browser_console.selected_target_id.clone();
    let selected_target_label = app
        .browser_console
        .selected_target()
        .map(|tg| short_target_label(&tg.title, &tg.url))
        .unwrap_or_else(|| "选择标签页".to_owned());
    let eval_busy = app.browser_console.eval_busy;
    let nav_busy = app.browser_console.nav_busy;
    let source_filter = app.browser_console.source_filter;
    let pre_enabled = app.browser_console.pre_request_enabled;
    let pre_expanded = app.browser_console.pre_request_expanded;
    let snippets = app.browser_console.snippets.clone();
    let last_error = app.browser_console.last_error.clone();
    let expanded_entries = app.browser_console.expanded_entries.clone();

    let distinct_sources = {
        let mut seen: Vec<BrowserConsoleSource> = Vec::new();
        for e in &app.browser_console.entries {
            if !seen.contains(&e.source) {
                seen.push(e.source);
            }
        }
        seen
    };
    let show_source_filter = distinct_sources.len() > 1 || source_filter.is_some();

    let avail_w = ui.available_width().max(320.0);
    let wrap_cols = (((avail_w - 76.0) / 7.4).floor() as usize).clamp(44, 150);

    let completions = matching_completions(&app.browser_console.js_input);
    let mut action: Option<ConsoleAction> = None;

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .bg(t.background)
        .children(|ui| {
            // 1) Compact single-row Winc top bar (zero gray background bar).
            ui.flow()
                .w_fill()
                .min_w(0)
                .px(14)
                .py(7)
                .gap_x(8)
                .gap_y(6)
                .items_center()
                .bg(t.background)
                .children(|ui| {
                    // Status badge
                    if connected {
                        let label = if !engine_label.is_empty() {
                            format!("● {engine_label}")
                        } else if !browser_product.is_empty() {
                            format!("● {browser_product}")
                        } else {
                            "● CDP".to_owned()
                        };
                        ui.badge(&label)
                            .tone(Tone::Success)
                            .tooltip(format_args!("已连接 CDP：{cdp_http_url}"));
                    } else if connecting {
                        ui.badge("◌ 连接中...").tone(Tone::Accent);
                    } else {
                        ui.badge("○ 未连接").tone(Tone::Neutral);
                    }

                    // Engine launcher dropdown
                    let engine_btn = ui
                        .button("启动浏览器 ▾")
                        .icon(IconName::Globe)
                        .outline()
                        .small()
                        .aria_label("启动或切换浏览器引擎")
                        .response();
                    ui.dropdown_menu(&engine_btn).children(|ui| {
                        app.preview_webview_obscured = true;
                        if gui_browsers.is_empty() {
                            if ui
                                .menu_item("重新扫描本机浏览器")
                                .icon(IconName::Refresh)
                                .clicked()
                            {
                                action = Some(ConsoleAction::RescanBrowsers);
                            }
                        } else {
                            for (idx, (bid, bname)) in gui_browsers.iter().enumerate() {
                                let is_def = if preferred_browser.trim().is_empty() {
                                    idx == 0
                                } else {
                                    bid.eq_ignore_ascii_case(preferred_browser.trim())
                                };
                                let label = if is_def {
                                    format!("启动 {bname}（可见窗口 · 自动代理+CDP）")
                                } else {
                                    format!("启动 {bname}（可见窗口 · 代理+CDP）")
                                };
                                if ui.menu_item(&label).icon(IconName::Globe).clicked() {
                                    action = Some(ConsoleAction::LaunchGuiBrowser(Some(
                                        bid.clone(),
                                    )));
                                }
                            }
                        }
                        ui.menu_separator();
                        let moli_label = if moli_installed {
                            "启动无头 Moli (CDP 后台模式)"
                        } else {
                            "启动无头 Moli（尚未安装，点击查看说明）"
                        };
                        if ui.menu_item(moli_label).icon(IconName::Terminal).clicked() {
                            action = Some(ConsoleAction::StartMoli);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("浏览器与 Moli 设置…")
                            .icon(IconName::Settings)
                            .clicked()
                        {
                            action = Some(ConsoleAction::OpenBrowserSettings);
                        }
                    });

                    // Show manual CDP endpoint input when disconnected; when connected, free space
                    // for active tab selector & URL bar!
                    if !connected {
                        let cdp_input = ui
                            .text_input(&mut app.browser_console.cdp_url_input)
                            .placeholder("http://127.0.0.1:9222")
                            .w(176)
                            .small()
                            .aria_label("CDP 端点地址")
                            .response();
                        if cdp_input.focused() && ui.key_pressed(Key::Enter) {
                            action = Some(ConsoleAction::ConnectManualCdp);
                        }
                        if ui
                            .button("连接 CDP")
                            .primary()
                            .small()
                            .disabled(connecting)
                            .aria_label("连接到 CDP 端点")
                            .clicked()
                        {
                            action = Some(ConsoleAction::ConnectManualCdp);
                        }
                    } else {
                        let target_btn = ui
                            .button(format!("{selected_target_label} ▾"))
                            .outline()
                            .small()
                            .aria_label("切换浏览器标签页")
                            .response();
                        ui.dropdown_menu(&target_btn).children(|ui| {
                            app.preview_webview_obscured = true;
                            if targets.is_empty() {
                                if ui.menu_item("新建空白标签页").icon(IconName::Plus).clicked() {
                                    action = Some(ConsoleAction::NewTab);
                                }
                            } else {
                                for tg in &targets {
                                    let is_cur =
                                        selected_target_id.as_deref() == Some(tg.id.as_str());
                                    let title = short_target_label(&tg.title, &tg.url);
                                    let item_label = if is_cur {
                                        format!("✓ {title}")
                                    } else {
                                        title
                                    };
                                    if ui.menu_item(&item_label).clicked() {
                                        action = Some(ConsoleAction::SelectTarget(tg.id.clone()));
                                    }
                                }
                                ui.menu_separator();
                                if ui.menu_item("新建标签页").icon(IconName::Plus).clicked() {
                                    action = Some(ConsoleAction::NewTab);
                                }
                            }
                            if ui
                                .menu_item("刷新标签页列表")
                                .icon(IconName::Refresh)
                                .clicked()
                            {
                                action = Some(ConsoleAction::RefreshTargets);
                            }
                        });

                        let url_resp = ui
                            .text_input(&mut app.browser_console.nav_url_input)
                            .placeholder("https://target.example.com/")
                            .w(240)
                            .small()
                            .aria_label("浏览器导航 URL")
                            .response();
                        if url_resp.focused() && ui.key_pressed(Key::Enter) {
                            action = Some(ConsoleAction::Navigate);
                        }
                        if ui
                            .button(if nav_busy { "跳转中..." } else { "跳转" })
                            .outline()
                            .small()
                            .disabled(nav_busy)
                            .clicked()
                        {
                            action = Some(ConsoleAction::Navigate);
                        }
                    }

                    if show_source_filter {
                        let cur_label = match source_filter {
                            None => "来源: 全部 ▾".to_owned(),
                            Some(s) => format!("来源: {} ▾", s.label()),
                        };
                        let filter_btn = ui
                            .button(cur_label)
                            .ghost()
                            .small()
                            .aria_label("按来源筛选控制台日志")
                            .response();
                        ui.dropdown_menu(&filter_btn).children(|ui| {
                            app.preview_webview_obscured = true;
                            let opts: [(Option<BrowserConsoleSource>, &str); 7] = [
                                (None, "全部来源"),
                                (Some(BrowserConsoleSource::Manual), "手动"),
                                (Some(BrowserConsoleSource::Repeater), "Repeater"),
                                (Some(BrowserConsoleSource::Fuzzer), "Fuzzer"),
                                (Some(BrowserConsoleSource::Proxy), "Proxy"),
                                (Some(BrowserConsoleSource::Agent), "AI Agent"),
                                (Some(BrowserConsoleSource::Plugin), "插件"),
                            ];
                            for (opt, lbl) in opts {
                                let label = if source_filter == opt {
                                    format!("✓ {lbl}")
                                } else {
                                    lbl.to_owned()
                                };
                                if ui.menu_item(label).clicked() {
                                    action = Some(ConsoleAction::SetFilter(opt));
                                }
                            }
                        });
                    }

                    let pre_label = if pre_enabled {
                        "前置签名脚本 ●"
                    } else {
                        "前置签名脚本"
                    };
                    let pre_btn = if pre_expanded || pre_enabled {
                        ui.button(pre_label).outline().small()
                    } else {
                        ui.button(pre_label).ghost().small()
                    };
                    if pre_btn
                        .tooltip("配置 Repeater / Fuzzer 经浏览器发包前自动执行的前置签名 JS 钩子")
                        .clicked()
                    {
                        action = Some(ConsoleAction::TogglePreRequestPanel);
                    }

                    if !app.browser_console.entries.is_empty()
                        && ui
                            .button("清空")
                            .ghost()
                            .small()
                            .tooltip("清空控制台 (⌘/Ctrl+L 或输入 clear())")
                            .clicked()
                    {
                        action = Some(ConsoleAction::ClearEntries);
                    }

                    if connected {
                        let disc_label = if managed_moli { "停止 Moli" } else { "断开" };
                        if ui
                            .button(disc_label)
                            .ghost()
                            .small()
                            .aria_label("断开 Browser Console 连接")
                            .tooltip(format_args!("断开 {cdp_http_url}"))
                            .clicked()
                        {
                            action = Some(ConsoleAction::Disconnect);
                        }
                    }
                });

            ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

            // 2) Inline error notice if any.
            if let Some(err) = last_error.as_deref() {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .px(14)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .bg(err_bg)
                    .children(|ui| {
                        ui.text(err)
                            .text_size(12)
                            .text_color(t.danger)
                            .w(Sizing::Grow(1.0));
                        if ui.button("关闭").ghost().small().clicked() {
                            action = Some(ConsoleAction::DismissError);
                        }
                    });
                ui.row().w_fill().h(1).bg(err_border).children(|_| {});
            }

            // 3) Collapsible workspace `pre_request_js` signing hook editor.
            if pre_expanded {
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(14)
                    .py(8)
                    .gap(6)
                    .bg(t.background)
                    .children(|ui| {
                        ui.row().w_fill().min_w(0).gap(8).items_center().children(|ui| {
                            let mut en = app.browser_console.pre_request_enabled;
                            if ui
                                .checkbox(
                                    &mut en,
                                    "Repeater / Fuzzer 经 Browser Console 发包前自动执行此脚本（async (req) => req）",
                                )
                                .changed()
                            {
                                action = Some(ConsoleAction::TogglePreRequestEnabled(en));
                            }
                            ui.spacer();
                            if ui.button("保存到 console.browser").outline().small().clicked() {
                                action = Some(ConsoleAction::SaveConsoleFile);
                            }
                        });

                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .rounded(6)
                            .border(1, divider_color)
                            .p(6)
                            .bg(t.background)
                            .children(|ui| {
                                ui.key("browser_console_pre_js", |ui| {
                                    ui.text_input(&mut app.browser_console.pre_request_js)
                                        .unframed()
                                        .multiline(4)
                                        .max_rows(8)
                                        .w_fill()
                                        .aria_label("前置签名脚本")
                                        .response();
                                });
                            });
                    });
                ui.row().w_fill().h(1).bg(divider_color).children(|_| {});
            }

            // 4) Authentic Chrome DevTools Console Log Stream (NO `.overflow_hidden()` on auto-height
            //    items so rows always preserve their full intrinsic height!).
            let filtered_indices: Vec<usize> = app
                .browser_console
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| source_filter.is_none() || source_filter == Some(e.source))
                .map(|(i, _)| i)
                .collect();

            let (_, scroll_resp) = ui
                .scroll()
                .fill()
                .w_fill()
                .min_w(0)
                .min_h(0)
                .bg(t.background)
                .children_with_response(|ui| {
                    if filtered_indices.is_empty() {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .p(28)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                ui.icon(IconName::FileCode)
                                    .size(22)
                                    .text_color(t.muted_foreground.alpha(0.55));
                                ui.text("Browser Console · 实时浏览器 JavaScript 控制台")
                                    .text_size(13.5);
                                ui.text(
                                    "直接像 Chrome DevTools Console 一样在下方输入 JS：Enter 执行 · Shift+Enter 换行 · ↑↓ 历史 · Tab 补全 · ⌘L 清屏",
                                )
                                .text_size(12)
                                .muted();
                                ui.text(
                                    "支持顶层 await 与 DevTools 命令行 API（$ / $$ / $_ / keys / values / clear()），并实时与 Repeater / Fuzz / AI Agent / 插件共享同一真实会话。",
                                )
                                .text_size(12)
                                .muted();
                            });
                    } else {
                        ui.column().w_fill().min_w(0).children(|ui| {
                            for idx in filtered_indices {
                                let entry = &app.browser_console.entries[idx];
                                let is_expanded = expanded_entries.contains(&entry.id);
                                let row_bg = if entry.ok { t.background } else { err_bg };
                                let (wrapped_code, _, _) =
                                    soft_wrap_long_lines(&entry.code_or_summary, wrap_cols, Some(8));
                                let (wrapped_res, res_truncated, total_res_lines) =
                                    soft_wrap_long_lines(
                                        &entry.result_text,
                                        wrap_cols,
                                        if is_expanded { None } else { Some(14) },
                                    );
                                let val_col =
                                    value_color(&entry.value_type, entry.ok, is_dark, &t);

                                ui.key(("bc_row", entry.id), |ui| {
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .bg(row_bg)
                                        .px(14)
                                        .py(7)
                                        .gap(4)
                                        .children(|ui| {
                                            // Input expression row (`› expr` + quiet right-side actions)
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(6)
                                                .items_start()
                                                .children(|ui| {
                                                    ui.text("›")
                                                        .font(FontKind::Mono)
                                                        .text_size(13)
                                                        .text_color(t.accent);
                                                    let code_resp = ui
                                                        .text(&wrapped_code)
                                                        .font(FontKind::Mono)
                                                        .text_size(12)
                                                        .w(Sizing::Grow(1.0))
                                                        .tooltip("点击回填到输入框")
                                                        .response();
                                                    if code_resp.clicked() {
                                                        action = Some(
                                                            ConsoleAction::LoadIntoPrompt(
                                                                entry.code_or_summary.clone(),
                                                            ),
                                                        );
                                                    }

                                                    // Show source badge only for non-manual origins so
                                                    // manual REPL stays clean like real Chrome DevTools.
                                                    if entry.source != BrowserConsoleSource::Manual
                                                    {
                                                        ui.badge(&entry.source_label)
                                                            .tone(source_tone(entry.source));
                                                    }
                                                    if entry.elapsed_ms > 0 {
                                                        ui.text(format_args!(
                                                            "{}ms",
                                                            entry.elapsed_ms
                                                        ))
                                                        .text_size(10.5)
                                                        .muted();
                                                    }
                                                    if ui
                                                        .button("复制")
                                                        .ghost()
                                                        .small()
                                                        .aria_label(format_args!(
                                                            "复制第 {} 条结果",
                                                            entry.id
                                                        ))
                                                        .clicked()
                                                    {
                                                        action = Some(ConsoleAction::CopyText(
                                                            entry.result_text.clone(),
                                                        ));
                                                    }
                                                    if entry.source == BrowserConsoleSource::Manual
                                                        && ui
                                                            .button("重跑")
                                                            .ghost()
                                                            .small()
                                                            .clicked()
                                                    {
                                                        action = Some(ConsoleAction::RunJs(
                                                            entry.code_or_summary.clone(),
                                                        ));
                                                    }
                                                });

                                            // Captured `console.*` lines
                                            for log_line in &entry.console_logs {
                                                let (wlog, _, _) =
                                                    soft_wrap_long_lines(log_line, wrap_cols, Some(6));
                                                let log_color = if log_line.starts_with("[error]") {
                                                    t.danger
                                                } else if log_line.starts_with("[warn") {
                                                    t.warning
                                                } else {
                                                    t.muted_foreground
                                                };
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .pl(14)
                                                    .children(|ui| {
                                                        ui.text(&wlog)
                                                            .font(FontKind::Mono)
                                                            .text_size(11.5)
                                                            .text_color(log_color)
                                                            .w(Sizing::Grow(1.0));
                                                    });
                                            }

                                            // Captured dialog alerts
                                            for dlg in &entry.dialogs {
                                                let (wdlg, _, _) =
                                                    soft_wrap_long_lines(dlg, wrap_cols, Some(4));
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .pl(14)
                                                    .children(|ui| {
                                                        ui.text(format_args!("[Dialog] {wdlg}"))
                                                            .font(FontKind::Mono)
                                                            .text_size(11.5)
                                                            .text_color(t.warning)
                                                            .w(Sizing::Grow(1.0));
                                                    });
                                            }

                                            // Return value row (`‹ value` with DevTools type coloring)
                                            if !wrapped_res.is_empty() {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .gap(6)
                                                    .items_start()
                                                    .children(|ui| {
                                                        let prefix = if entry.ok { "‹" } else { "✕" };
                                                        ui.text(prefix)
                                                            .font(FontKind::Mono)
                                                            .text_size(12.5)
                                                            .text_color(if entry.ok {
                                                                t.muted_foreground
                                                            } else {
                                                                t.danger
                                                            });
                                                        ui.text(&wrapped_res)
                                                            .font(FontKind::Mono)
                                                            .text_size(12)
                                                            .text_color(val_col)
                                                            .w(Sizing::Grow(1.0));
                                                    });
                                                if res_truncated || is_expanded {
                                                    ui.row()
                                                        .w_fill()
                                                        .min_w(0)
                                                        .pl(14)
                                                        .children(|ui| {
                                                            let toggle_lbl = if is_expanded {
                                                                "收起".to_owned()
                                                            } else {
                                                                format!(
                                                                    "展开全部（共 {total_res_lines} 行）"
                                                                )
                                                            };
                                                            if ui
                                                                .button(toggle_lbl)
                                                                .ghost()
                                                                .small()
                                                                .clicked()
                                                            {
                                                                action = Some(
                                                                    ConsoleAction::ToggleExpandEntry(
                                                                        entry.id,
                                                                    ),
                                                                );
                                                            }
                                                        });
                                                }
                                            }
                                        });
                                    ui.row().w_fill().h(1).bg(row_divider).children(|_| {});
                                });
                            }
                        });
                    }
                });

            if app.browser_console.auto_scroll_bottom {
                ui.scroll_to_end(&scroll_resp);
                app.browser_console.auto_scroll_bottom = false;
            }

            // 5) Live DevTools Autocomplete Suggestion Strip (appears cleanly above the `›` prompt
            //    as the user types — press Tab or click to accept!).
            if !completions.is_empty() {
                ui.row().w_fill().h(1).bg(divider_color).children(|_| {});
                ui.flow()
                    .w_fill()
                    .min_w(0)
                    .px(14)
                    .py(4)
                    .gap_x(6)
                    .gap_y(4)
                    .items_center()
                    .bg(completion_bg)
                    .children(|ui| {
                        ui.text("Tab 补全:").text_size(11).muted();
                        for (idx, (cand, hint)) in completions.iter().enumerate() {
                            let short_cand: String = cand.chars().take(42).collect();
                            let btn = if idx == 0 {
                                ui.button(&short_cand).outline().small()
                            } else {
                                ui.button(&short_cand).ghost().small()
                            };
                            if btn.tooltip(*hint).clicked() {
                                action = Some(ConsoleAction::AcceptCompletion((*cand).to_owned()));
                            }
                        }
                    });
            }

            ui.row().w_fill().h(1).bg(divider_color).children(|_| {});

            // 6) Seamless Chrome DevTools `›` REPL Prompt Dock (Enter executes, Shift+Enter wraps,
            //    ↑↓ cycles history, Tab completes, ⌘/Ctrl+L clears).
            let mut prompt_focused = false;
            let prompt_bg = if ui.local("bc_prompt_focused", || false) {
                prompt_focus_bg
            } else {
                t.background
            };
            ui.column()
                .w_fill()
                .min_w(0)
                .bg(prompt_bg)
                .px(14)
                .py(7)
                .gap(5)
                .children(|ui| {
                    // Intercept Enter / ↑ / ↓ / Tab / ⌘L BEFORE TextInput consumes them so
                    // single-Enter executes cleanly without leaving a trailing newline!
                    let was_focused = ui.local("bc_prompt_focused", || false);
                    let input_mods = ui.input();
                    let cmd_held = input_mods.command;
                    let shift_held = input_mods.shift;
                    let is_single_line = !app.browser_console.js_input.contains('\n');

                    if was_focused {
                        if ui.shortcut_pressed(cpui::Shortcut::command('l')) {
                            action = Some(ConsoleAction::ClearEntries);
                        } else if !completions.is_empty()
                            && !shift_held
                            && !cmd_held
                            && ui.take_key(Key::Tab)
                        {
                            action = Some(ConsoleAction::AcceptCompletion(
                                completions[0].0.to_owned(),
                            ));
                        } else if is_single_line
                            && !shift_held
                            && !cmd_held
                            && ui.take_key(Key::Up)
                        {
                            action = Some(ConsoleAction::HistoryPrev);
                        } else if is_single_line
                            && !shift_held
                            && !cmd_held
                            && ui.take_key(Key::Down)
                        {
                            action = Some(ConsoleAction::HistoryNext);
                        } else if cmd_held && ui.take_key(Key::Enter) {
                            let code = app.browser_console.js_input.clone();
                            if !code.trim().is_empty() {
                                action = Some(ConsoleAction::RunJs(code));
                            }
                        } else if !shift_held
                            && !cmd_held
                            && !app.browser_console.js_input.trim().is_empty()
                            && !has_unclosed_delimiters(&app.browser_console.js_input)
                            && ui.take_key(Key::Enter)
                        {
                            let code = app.browser_console.js_input.clone();
                            action = Some(ConsoleAction::RunJs(code));
                        }
                    }

                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(8)
                        .items_start()
                        .children(|ui| {
                            ui.text("›")
                                .font(FontKind::Mono)
                                .text_size(14.5)
                                .text_color(if eval_busy {
                                    t.muted_foreground
                                } else {
                                    t.accent
                                });
                            let resp = ui.key("browser_console_js_input", |ui| {
                                ui.text_input(&mut app.browser_console.js_input)
                                    .unframed()
                                    .mono()
                                    .placeholder(if connected {
                                        "输入 JS 表达式（Enter 执行 · Shift+Enter 换行 · ↑↓ 历史 · Tab 补全）"
                                    } else {
                                        "请先在顶部启动浏览器或连接 CDP，即可像 Chrome DevTools 一样执行 JS…"
                                    })
                                    .multiline(1)
                                    .max_rows(9)
                                    .w(Sizing::Grow(1.0))
                                    .aria_label("Browser Console JS 输入框")
                                    .response()
                            });
                            if app.browser_console.move_caret_to_end {
                                let end = app.browser_console.js_input.len();
                                ui.select_text(&resp, end..end);
                                app.browser_console.move_caret_to_end = false;
                            }
                            if app.browser_console.focus_js_input {
                                ui.focus(&resp);
                                app.browser_console.focus_js_input = false;
                            }
                            prompt_focused = resp.focused();

                            if ui
                                .button(if eval_busy { "…" } else { "执行" })
                                .ghost()
                                .small()
                                .disabled(
                                    eval_busy || app.browser_console.js_input.trim().is_empty(),
                                )
                                .aria_label("执行 JavaScript")
                                .tooltip("执行 (Enter)")
                                .clicked()
                            {
                                let code = app.browser_console.js_input.clone();
                                action = Some(ConsoleAction::RunJs(code));
                            }
                        });

                    // Quiet single-line quick snippets & shortcut hint footer
                    ui.flow()
                        .w_fill()
                        .min_w(0)
                        .gap_x(6)
                        .gap_y(4)
                        .items_center()
                        .children(|ui| {
                            for snip in &snippets {
                                if ui.button(&snip.name).ghost().small().clicked() {
                                    if connected {
                                        action = Some(ConsoleAction::RunJs(snip.code.clone()));
                                    } else {
                                        action = Some(ConsoleAction::LoadIntoPrompt(
                                            snip.code.clone(),
                                        ));
                                    }
                                }
                            }
                            ui.spacer();
                            ui.text("Enter 执行 · Shift+Enter 换行 · ↑↓ 历史 · Tab 补全 · ⌘L 清屏")
                                .text_size(10.5)
                                .muted();
                        });
                });
            ui.local_mut("bc_prompt_focused", || false, |slot| {
                *slot = prompt_focused;
            });
        });

    if let Some(act) = action {
        match act {
            ConsoleAction::LaunchGuiBrowser(bid) => {
                if let Err(err) = app.launch_gui_browser_with_proxy(bid.as_deref(), None, true) {
                    app.browser_console.last_error = Some(err);
                }
            }
            ConsoleAction::StartMoli => {
                app.browser_console_start_moli();
            }
            ConsoleAction::RescanBrowsers => {
                app.refresh_detected_browsers();
            }
            ConsoleAction::OpenBrowserSettings => {
                app.open_settings_tab(SettingsSection::Workbench);
            }
            ConsoleAction::ConnectManualCdp => {
                let url = app.browser_console.cdp_url_input.clone();
                app.browser_console_connect_cdp(url, "手动 CDP".to_owned(), false);
            }
            ConsoleAction::Disconnect => {
                app.browser_console_disconnect();
            }
            ConsoleAction::RefreshTargets => {
                app.browser_console_refresh_targets();
            }
            ConsoleAction::SelectTarget(id) => {
                app.browser_console_select_target(id);
            }
            ConsoleAction::NewTab => {
                app.browser_console_new_tab(None);
            }
            ConsoleAction::Navigate => {
                let url = app.browser_console.nav_url_input.clone();
                app.browser_console_navigate(url);
            }
            ConsoleAction::RunJs(code) => {
                if code == app.browser_console.js_input {
                    app.browser_console.js_input.clear();
                    app.browser_console.js_draft_backup.clear();
                }
                app.browser_console.focus_js_input = true;
                app.browser_console_eval(code, BrowserConsoleSource::Manual, "手动".to_owned());
            }
            ConsoleAction::LoadIntoPrompt(code) => {
                app.browser_console.js_input = code;
                app.browser_console.js_history_idx = None;
                app.browser_console.focus_js_input = true;
                app.browser_console.move_caret_to_end = true;
            }
            ConsoleAction::AcceptCompletion(cand) => {
                app.browser_console.js_input = cand;
                app.browser_console.focus_js_input = true;
                app.browser_console.move_caret_to_end = true;
            }
            ConsoleAction::HistoryPrev => {
                let len = app.browser_console.js_history.len();
                if len > 0 {
                    let next_idx = match app.browser_console.js_history_idx {
                        None => {
                            app.browser_console.js_draft_backup =
                                app.browser_console.js_input.clone();
                            len - 1
                        }
                        Some(0) => 0,
                        Some(i) => i - 1,
                    };
                    app.browser_console.js_history_idx = Some(next_idx);
                    app.browser_console.js_input =
                        app.browser_console.js_history[next_idx].clone();
                    app.browser_console.focus_js_input = true;
                    app.browser_console.move_caret_to_end = true;
                }
            }
            ConsoleAction::HistoryNext => {
                if let Some(cur) = app.browser_console.js_history_idx {
                    let len = app.browser_console.js_history.len();
                    if cur + 1 < len {
                        let next_idx = cur + 1;
                        app.browser_console.js_history_idx = Some(next_idx);
                        app.browser_console.js_input =
                            app.browser_console.js_history[next_idx].clone();
                    } else {
                        app.browser_console.js_history_idx = None;
                        app.browser_console.js_input =
                            app.browser_console.js_draft_backup.clone();
                    }
                    app.browser_console.focus_js_input = true;
                    app.browser_console.move_caret_to_end = true;
                }
            }
            ConsoleAction::SetFilter(f) => {
                app.browser_console.source_filter = f;
            }
            ConsoleAction::TogglePreRequestPanel => {
                app.browser_console.pre_request_expanded =
                    !app.browser_console.pre_request_expanded;
            }
            ConsoleAction::TogglePreRequestEnabled(en) => {
                app.browser_console.pre_request_enabled = en;
                app.save_browser_console_file();
            }
            ConsoleAction::ToggleExpandEntry(id) => {
                if !app.browser_console.expanded_entries.remove(&id) {
                    app.browser_console.expanded_entries.insert(id);
                }
            }
            ConsoleAction::SaveConsoleFile => {
                app.save_browser_console_file();
                app.set_status_message("已保存 console.browser 配置");
            }
            ConsoleAction::ClearEntries => {
                app.browser_console.entries.clear();
                app.browser_console.expanded_entries.clear();
                app.browser_console.focus_js_input = true;
            }
            ConsoleAction::DismissError => {
                app.browser_console.last_error = None;
            }
            ConsoleAction::CopyText(text) => {
                ui.copy_text(&text);
                app.set_status_message("已复制结果到剪贴板");
            }
        }
    }
}
