//! Right-side Winc AI assistant floating panel: slim single-row header, centered starter empty
//! state, editorial streaming conversation with collapsible reasoning and Markdown/syntax code
//! cards, and a unified floating composer with inline model/reasoning picker and HTTP context
//! attachment.

use std::f32::consts::{FRAC_PI_2, TAU};
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cpui::accesskit::Role;
use cpui::{Align, Color, Font, IconName, LineCap, Motion, Path, Rect, Side, Sizing, StrokeStyle, Ui};
use floatsuite_core::search::fuzzy_match_path;
use floatsuite_core::workspace::FileTreeNode;

use crate::actions::{Cmd, cmd_shortcut_label};
use crate::state::{
    AiImageAttachment, AiQueuedPrompt, AiRole, AiToolCallStep, FloatSuiteApp,
    MAX_AI_MESSAGE_IMAGES, SettingsSection, TabKind,
};
use crate::views::markdown::{MarkdownAction, show_markdown_streaming};
use crate::views::sidebar::icon_for_file;
use crate::views::{
    CARD_RADIUS, TopBarChrome, card_border, card_shadow, show_quiet_empty, sidebar_bg,
    with_chrome_icons,
};

/// User actions emitted by the AI panel and dispatched by the workbench host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiSidebarAction {
    Send,
    Queue,
    Steer,
    SteerQueued(u64),
    RemoveQueued(u64),
    NewSession,
    NewSessionTab,
    SelectSession(i64),
    DeleteSession(i64),
    SendStarter { prompt: String, attach_context: bool },
    Stop,
    RetryNow,
    Clear,
    Regenerate,
    ToggleContext,
    RemoveContext,
    PasteImage(cpui::ClipboardImage),
    PickImage,
    RemoveImage(u64),
    SavePluginCode { file_name: String, source: String },
    CopyText(String),
    OpenInEditor(String),
    ToggleReasoning(u64),
    CompactContext(Option<String>),
    ToggleCompactSummary(u64),
    ToggleCompactEarlier,
    ContinueAfterLimit,
    DismissCompactNotice,
    OpenSettings(SettingsSection),
    OpenAgentsMd,
    OpenMcpJson,
    OpenSkillsDir,
    RefreshMcp,
    PromoteToMainTab,
    DemoteToSidebar(u64),
    Close,
    RefreshModels,
    RefreshModelInfo,
    SelectModel(String),
    SetReasoning(String),
    SetPermissionMode(crate::ai_tools::AiPermissionMode),
}

/// Tightens `cpui::Popover`'s outer panel padding (`theme.spacing * 2.0`) from the default 16px
/// down to a crisp 5px Winc/macOS menu frame (inner content restores normal theme `t`).
fn with_compact_popover<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let mut pop_t = ui.theme();
    pop_t.spacing = 2.5;
    ui.with_theme(pop_t, f)
}

/// Formats a token count cleanly (e.g., `128000` → `128K`, `1000000` → `1M`).
pub(crate) fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        let millions = n as f64 / 1_000_000.0;
        if millions.fract().abs() < 0.005 {
            format!("{}M", millions.round() as u64)
        } else {
            format!("{millions:.1}M")
        }
    } else if n >= 1000 {
        format!("{}K", n / 1000)
    } else {
        n.to_string()
    }
}

/// Maps OpenAI/models.dev `reasoning_effort` values to crisp Chinese labels.
pub(crate) fn reasoning_label(level: &str) -> &str {
    match level {
        "" => "默认",
        "none" => "关闭",
        "minimal" => "极低",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "极高",
        "max" => "最高",
        other => other,
    }
}

fn compact_model_label(model: &str, max_chars: usize) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return "选择模型".to_owned();
    }
    let short = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let cap = max_chars.max(6);
    if short.chars().count() > cap {
        let mut s: String = short.chars().take(cap.saturating_sub(1)).collect();
        s.push('…');
        s
    } else {
        short.to_owned()
    }
}

/// Conservative horizontal text width estimate (px) used for responsive toolbar wrapping so right
/// action buttons (Send/Stop) are never sliced at any panel width.
fn estimate_label_px(s: &str, font_size: f32) -> f32 {
    let mut w = 0.0_f32;
    for ch in s.chars() {
        if ch.is_ascii() {
            w += font_size * 0.64;
        } else {
            w += font_size * 1.06;
        }
    }
    w
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}K", n / 1000)
    } else if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn looks_like_cloud_without_key(base_url: &str, api_key: &str) -> bool {
    if !api_key.trim().is_empty() {
        return false;
    }
    let lower = base_url.to_ascii_lowercase();
    lower.contains("api.openai.com")
        || lower.contains("api.deepseek.com")
        || lower.contains("openrouter.ai")
        || lower.contains("api.anthropic.com")
}

fn estimate_reasoning_box_height(text: &str, streaming: bool) -> f32 {
    let est_lines: usize = text
        .lines()
        .map(|line| {
            let units: usize = line
                .chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum();
            (units.max(1)).div_ceil(36)
        })
        .sum::<usize>()
        .max(1);
    let raw = est_lines as f32 * 17.5 + 16.0;
    if streaming {
        raw.clamp(56.0, 128.0)
    } else {
        raw.clamp(48.0, 220.0)
    }
}

/// Tracks the highest message ID already present when a session mounted so historical messages
/// never bounce on load, while newly appended live messages glide in smoothly.
#[derive(Clone, Default)]
struct AiSeenMessagesState {
    session_id: Option<i64>,
    initialized: bool,
    initial_max_id: u64,
}

#[derive(Default)]
struct CachedVisibleMsgIndices {
    session_id: Option<i64>,
    msg_count: usize,
    first_id: u64,
    last_id: u64,
    latest_compact_idx: Option<usize>,
    compact_earlier_expanded: bool,
    earlier_count: usize,
    valid: bool,
    indices: Arc<Vec<usize>>,
}

#[derive(Default)]
struct LiveThinkingTickerCache {
    msg_id: u64,
    reasoning_len: usize,
    tail_hash: u64,
    valid: bool,
    ticker: Option<Arc<str>>,
}

#[derive(Default)]
struct ModelPickerCache {
    models_ptr: usize,
    models_len: usize,
    models_sig: u64,
    custom_sig: u64,
    current_model: String,
    filter: String,
    valid: bool,
    items: Arc<Vec<(String, Option<String>)>>,
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn reasoning_tail_hash(reasoning: &str) -> u64 {
    let bytes = reasoning.as_bytes();
    let tail = if bytes.len() > 64 {
        &bytes[bytes.len() - 64..]
    } else {
        bytes
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tail.hash(&mut h);
    h.finish()
}

/// Computes `(opacity, translate_y_px)` for a message entrance. Historical messages snap to
/// `(1.0, 0.0)` with zero repaints; newly appended live messages glide smoothly over 220ms.
fn message_entrance_motion(
    ui: &mut Ui<'_>,
    is_main_tab: bool,
    msg_id: u64,
    animate_new: bool,
) -> (f32, f32) {
    if !animate_new || ui.theme().motion <= 0.0 {
        return (1.0, 0.0);
    }
    let now = ui.elapsed();
    let born_key = ("ai_msg_born_at", is_main_tab, msg_id);
    let born_at = ui.local(born_key, || now);
    let elapsed = now.saturating_sub(born_at).as_secs_f32();
    let dur = 0.22_f32;
    if elapsed >= dur {
        return (1.0, 0.0);
    }
    let raw = (elapsed / dur).clamp(0.0, 1.0);
    let ease = 1.0 - (1.0 - raw).powi(3);
    ui.request_repaint_after(Duration::from_millis(16));
    // Start at 0.35 opacity so frame-0 text/controls stay immediately readable & clickable.
    (0.35 + 0.65 * ease, (1.0 - ease) * 8.0)
}

/// Renders a refined 3-dot staggered breathing wave indicator for active AI streaming.
/// Requests repaints ONLY while rendered (i.e. strictly while `sending == true`).
#[derive(Clone, Copy, Default)]
struct ThinkTickerMotion {
    scroll_x: f32,
    last_elapsed: Duration,
    last_line_hash: u64,
}

/// Extracts the latest single-line live thinking snippet from a streaming `reasoning` buffer in
/// O(1) bounded tail time, stripping leading Markdown markers so it reads cleanly as a quiet
/// one-line ticker beside the streaming wave indicator.
fn extract_live_thinking_ticker(reasoning: &str) -> Option<String> {
    let trimmed = reasoning.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_TAIL_BYTES: usize = 960;
    let tail = if trimmed.len() > MAX_TAIL_BYTES {
        let mut start = trimmed.len() - MAX_TAIL_BYTES;
        while start < trimmed.len() && !trimmed.is_char_boundary(start) {
            start += 1;
        }
        &trimmed[start..]
    } else {
        trimmed
    };
    let latest_line = tail
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| {
            let cleaned = line.trim_start_matches(['#', '-', '*', '>', ' ', '\t']);
            !cleaned.is_empty()
        })?;
    let stripped = latest_line
        .trim_start_matches(['#', '-', '*', '>', ' ', '\t'])
        .trim();
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        if ch == '`' || ch == '*' {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let final_str = out.trim().to_owned();
    (!final_str.is_empty()).then_some(final_str)
}

fn show_live_streaming_wave(
    ui: &mut Ui<'_>,
    msg_id: u64,
    tokens_per_sec: Option<u32>,
    tps_calibrated: bool,
    thinking_line: Option<&str>,
    surface_bg: Color,
    is_dark: bool,
) -> bool {
    let t = ui.theme();
    let now = ui.elapsed();
    let phase = now.as_secs_f32() * 5.2;
    let reduce_motion = t.motion <= 0.0;
    if !reduce_motion {
        ui.request_repaint_after(Duration::from_millis(33));
    }
    let dot_base = t.accent;
    let halo_alpha = if is_dark { 0.22 } else { 0.14 };

    let ticker_key = ("ai_think_ticker", msg_id);
    let ticker_state = ui.local(ticker_key, ThinkTickerMotion::default);
    let line_hash = thinking_line.map_or(0u64, |s| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Hash the line prefix so appending tokens to the same line preserves smooth scroll_x,
        // while switching to a new thought line resets scroll cleanly.
        let prefix_len = s.len().min(24);
        let mut p = prefix_len;
        while p > 0 && !s.is_char_boundary(p) {
            p -= 1;
        }
        s[..p].hash(&mut h);
        h.finish()
    });
    let draw_scroll_x = if ticker_state.last_line_hash == line_hash {
        ticker_state.scroll_x
    } else {
        0.0
    };

    let mut measured_target: Option<f32> = None;
    let mut ticker_clicked = false;
    let text_col = t.muted_foreground.alpha(if is_dark { 0.68 } else { 0.74 });
    let bg_col = surface_bg;

    ui.row()
        .w_fill()
        .min_w(0)
        .gap(7)
        .items_center()
        .children(|ui| {
            ui.canvas(26, 14)
                .pointer_events_none()
                .aria_role(Role::Status)
                .aria_label("AI 正在生成")
                .paint(move |p| {
                    for i in 0..3 {
                        let s = if reduce_motion {
                            0.5
                        } else {
                            ((phase - (i as f32) * 0.85).sin() + 1.0) * 0.5
                        };
                        let cx = 5.0 + (i as f32) * 8.0;
                        let cy = 8.2 - s * 3.0;
                        let r = 2.0 + s * 0.65;
                        let a = 0.34 + s * 0.66;
                        if s > 0.55 {
                            let hr = r + 1.8;
                            p.rounded(
                                Rect::new(cx - hr, cy - hr, hr * 2.0, hr * 2.0),
                                hr,
                                dot_base.alpha(halo_alpha * s),
                            );
                        }
                        p.rounded(
                            Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                            r,
                            dot_base.alpha(a),
                        );
                    }
                });

            if let Some(tps) = tokens_per_sec {
                if tps_calibrated {
                    ui.text(format_args!("{tps} tok/s"))
                        .text_size(11.5)
                        .tabular_nums(true)
                        .muted();
                } else {
                    ui.text(format_args!("~{tps} tok/s"))
                        .text_size(11.5)
                        .tabular_nums(true)
                        .muted();
                }
            }

            if let Some(think_text) = thinking_line {
                if tokens_per_sec.is_some() {
                    ui.text("·")
                        .text_size(11.5)
                        .text_color(t.muted_foreground.alpha(0.50));
                }
                let think_owned = think_text.to_owned();
                let resp = ui
                    .canvas(Sizing::Grow(1.0), Sizing::Fixed(18.0))
                    .aria_role(Role::Button)
                    .aria_label(format_args!("实时思考链：{think_text}"))
                    .paint(|p| {
                        let (w, h) = p.size();
                        if w <= 4.0 || h <= 4.0 {
                            return;
                        }
                        let font = Font::ui(11.5);
                        let tw = p.measure(font, &think_owned);
                        let target_x = (tw - w + 10.0).max(0.0);
                        measured_target = Some(target_x);
                        let sx = if reduce_motion {
                            target_x
                        } else {
                            draw_scroll_x.clamp(0.0, target_x.max(draw_scroll_x))
                        };
                        let text_y = ((h - 14.0) * 0.5).max(0.0);
                        p.text(font, (-sx, text_y), &think_owned, text_col);

                        // Soft left & right edge fade masks so scrolling thoughts dissolve cleanly.
                        if sx > 1.5 {
                            let fade_w = 18.0_f32.min(w * 0.25);
                            let steps = 6usize;
                            let sw = fade_w / (steps as f32);
                            for i in 0..steps {
                                let frac = 1.0 - (i as f32) / (steps as f32);
                                p.rect(
                                    Rect::new((i as f32) * sw, 0.0, sw + 0.5, h),
                                    bg_col.alpha(frac * frac),
                                );
                            }
                        }
                        if tw - sx > w - 1.5 {
                            let fade_w = 14.0_f32.min(w * 0.2);
                            let steps = 5usize;
                            let sw = fade_w / (steps as f32);
                            for i in 0..steps {
                                let frac = ((i + 1) as f32) / (steps as f32);
                                p.rect(
                                    Rect::new(w - fade_w + (i as f32) * sw, 0.0, sw + 0.5, h),
                                    bg_col.alpha(frac * frac),
                                );
                            }
                        }
                    });
                if resp.clicked() {
                    ticker_clicked = true;
                }
            }
        });

    if let Some(target_x) = measured_target {
        ui.local_mut(ticker_key, ThinkTickerMotion::default, |st| {
            if st.last_line_hash != line_hash {
                st.scroll_x = if reduce_motion { target_x } else { 0.0 };
                st.last_line_hash = line_hash;
                st.last_elapsed = now;
            }
            let dt = now
                .saturating_sub(st.last_elapsed)
                .as_secs_f32()
                .clamp(0.0, 0.1);
            st.last_elapsed = now;
            if reduce_motion {
                st.scroll_x = target_x;
            } else {
                let alpha = 1.0 - (-dt * 10.5).exp();
                st.scroll_x += (target_x - st.scroll_x) * alpha.max(0.08);
                if (target_x - st.scroll_x).abs() < 0.35 {
                    st.scroll_x = target_x;
                }
            }
        });
    }
    ticker_clicked
}

enum AiChatSurface<'a> {
    Sidebar(TopBarChrome),
    MainTab { tab_id: u64, title: &'a str },
}

/// Renders the right-side Winc AI assistant floating card.
pub fn show_ai_panel(
    app: &mut FloatSuiteApp,
    chrome: TopBarChrome,
    ui: &mut Ui<'_>,
) -> Option<AiSidebarAction> {
    show_ai_surface(app, AiChatSurface::Sidebar(chrome), ui)
}

/// Renders an AI conversation (`.floatsuite/chat/*.chat`) as a full-width tab in the main editor
/// area (mirroring Terminal's main-tab mode), directly on `t.background` with zero grey bars.
pub fn show_ai_chat_tab(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) -> Option<AiSidebarAction> {
    show_ai_surface(app, AiChatSurface::MainTab { tab_id, title }, ui)
}

fn show_ai_surface(
    app: &mut FloatSuiteApp,
    surface: AiChatSurface<'_>,
    ui: &mut Ui<'_>,
) -> Option<AiSidebarAction> {
    let is_main_tab = matches!(surface, AiChatSurface::MainTab { .. });
    let t = ui.theme();
    let is_dark = t.is_dark();
    let border = card_border(is_dark);
    let shadow = card_shadow(is_dark);
    let toggle_ai_key = cmd_shortcut_label(ui, Cmd::ToggleAiPanel);
    let mut action: Option<AiSidebarAction> = None;
    let mut open_link: Option<String> = None;

    let has_workspace = app.workspace.is_some();
    let mention_active_info = if has_workspace {
        active_mention_query(&app.ai.input).map(|(at_idx, q)| (at_idx, q.to_owned()))
    } else {
        None
    };
    let mention_candidates: Arc<Vec<MentionCandidate>> = match mention_active_info.as_ref() {
        Some((_, q)) => get_or_collect_mention_candidates_cached(ui, is_main_tab, app, q, 10),
        None => Arc::new(Vec::new()),
    };
    let ws_history_db = app.cached_ws_history_db.as_deref();
    let active_tab_is_ai_chat = app
        .active_tab_id
        .and_then(|id| app.tabs.iter().find(|t| t.id == id))
        .is_some_and(|t| matches!(t.kind, TabKind::AiChat(_)));
    let dual_ai_surfaces = app.ai_panel_visible && active_tab_is_ai_chat;
    let has_active_ctx = has_workspace && app.ai.messages.is_empty() && app.has_active_ai_context();
    let ctx_usage = app.ai_context_usage();
    let effective_model_info = app.effective_ai_model_info_arc();
    let model_supports_image = app.active_ai_model_supports_image();
    let cfg = &app.global_dir.config;
    let base_url = cfg.ai_base_url.as_str();
    let api_key = cfg.ai_api_key.as_str();
    let model = cfg.ai_model.as_str();
    let custom_model_profiles = &cfg.ai_models;
    let reasoning_effort = cfg.ai_reasoning_effort.as_str();
    let clipboard = &app.clipboard;
    let ai = &mut app.ai;
    let live_tps = ai.stream_speed.display_tps();
    let live_tps_calibrated = ai.stream_speed.is_calibrated();

    // Clear stale `ai.model_filter` whenever the configured provider endpoint changes.
    let provider_changed = ui.local_mut(
        ("ai_model_provider_key", is_main_tab),
        || Option::<String>::None,
        |last| match last.as_deref() {
            Some(prev) if prev == base_url => false,
            Some(_) => {
                *last = Some(base_url.to_owned());
                true
            }
            None => {
                *last = Some(base_url.to_owned());
                false
            }
        },
    );
    if provider_changed {
        ai.model_filter.clear();
    }

    let confirm_clear_key = ("ai_confirm_clear", is_main_tab);
    let mut confirm_clear = ui.local(confirm_clear_key, || false);
    if ai.messages.is_empty() && !ai.sending {
        confirm_clear = false;
    }
    let mut hist_popover_rendered = false;
    let mut model_popover_rendered = false;
    let mut any_popover_open = false;

    let sending = ai.sending;
    let compacting = ai.compacting;
    let compacting_tokens_before = ai.compacting_tokens_before;
    let compacting_msg_count = ai.compacting_msg_count;
    let compacting_started_at = ai.compacting_started_at;
    let compact_earlier_expanded = ai.compact_earlier_expanded;
    let retry_notice = ai.retry_notice.as_ref();
    let hit_tool_round_limit = ai.hit_tool_round_limit;
    let last_rounds_used = ai.last_rounds_used;
    let truncated_by_length = ai.truncated_by_length;
    let active_session_id = ai.active_session_id;
    let input_ready = !ai.input.trim().is_empty() || !ai.pending_images.is_empty();
    let models_loading = ai.models_loading;
    let model_info_loading = ai.model_info_loading;
    let model_info_not_found = ai.model_info_not_found;
    let messages = &ai.messages;
    let latest_compact_idx = messages.iter().rposition(|m| m.role == AiRole::Compact);
    let visible_msg_count = messages
        .iter()
        .filter(|m| m.role != AiRole::Compact)
        .count();
    let uncompacted_count = {
        let start = latest_compact_idx.map_or(0, |i| i + 1);
        messages[start..]
            .iter()
            .filter(|m| m.role != AiRole::Compact)
            .count()
    };
    let pending_images = &ai.pending_images;
    let queued_prompts = &ai.queued_prompts;
    let sessions = &ai.sessions;
    let loaded_skills = &ai.loaded_skills;
    let mcp_servers = &ai.mcp_servers;
    let permission_mode = ai.permission_mode;
    let last_error = ai.last_error.as_deref();
    let models = &ai.models;
    let models_error = ai.models_error.as_deref();
    let model_info = effective_model_info.as_deref();
    let model_info_error = ai.model_info_error.as_deref();
    let attached_label = ai.attached_context.as_ref().map(|c| c.label.as_str());
    let ai_input = &mut ai.input;
    let ai_attached_mentions = &mut ai.attached_mentions;
    let ai_model_filter = &mut ai.model_filter;
    let ai_scroll_to_bottom = &mut ai.scroll_to_bottom_requested;
    let ai_focus_input = &mut ai.focus_input_requested;
    let ai_input_focused = &mut ai.input_focused;

    let composer_bg = if is_dark {
        Color::hex(0x1e232d)
    } else {
        Color::hex(0xffffff)
    };
    let starter_bg = if is_dark {
        Color::hex(0x212733)
    } else {
        Color::hex(0xf4f6fa)
    };
    let starter_hover = if is_dark {
        Color::hex(0x28303e)
    } else {
        Color::hex(0xebeef5)
    };

    let surface_bg = if is_main_tab {
        t.background
    } else {
        sidebar_bg(is_dark)
    };
    let header_h = match surface {
        AiChatSurface::Sidebar(chrome) => chrome.height,
        AiChatSurface::MainTab { .. } => 38.0,
    };
    let header_title = match surface {
        AiChatSurface::Sidebar(_) => "AI 助手",
        AiChatSurface::MainTab { title, .. } => title,
    };
    let main_col_max_w = 820.0_f32;

    ui.column()
        .fill()
        .bg(surface_bg)
        .when(!is_main_tab, |c| {
            c.rounded(CARD_RADIUS)
                .shadow(3.0, 0.5, shadow)
                .when(is_dark, |c| c.border(1.0, border))
        })
        .overflow_hidden()
        .children(|ui| {
            // 1) Slim single-row header aligned with the left sidebar & tab bar chrome.
            ui.row()
                .w_fill()
                .h(header_h)
                .pl(if is_main_tab { 18 } else { 12 })
                .pr(if is_main_tab { 14 } else { 8 })
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::MessageSquare).size(14).text_color(t.accent);
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            ui.text(header_title)
                                .text_size(if is_main_tab { 13.0 } else { 12.5 })
                                .truncate();
                            if is_main_tab && visible_msg_count > 0 {
                                ui.text(format_args!("{visible_msg_count} 条消息"))
                                    .text_size(11.0)
                                    .muted();
                            }
                        });
                    with_chrome_icons(ui, |ui| {
                        ui.row().gap(2).items_center().children(|ui| {
                        if has_workspace
                            && ui
                                .button("新建会话")
                                .icon(IconName::Plus)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("新建 AI 会话")
                                .tooltip(if is_main_tab {
                                    "在新标签页开启新会话（保留当前对话）"
                                } else {
                                    "开启新会话（自动保存到 .floatsuite/chat/）"
                                })
                                .clicked()
                        {
                            action = Some(if is_main_tab {
                                AiSidebarAction::NewSessionTab
                            } else {
                                AiSidebarAction::NewSession
                            });
                        }
                        if has_workspace {
                            let hist_trig = ui
                                .button("历史会话")
                                .icon(IconName::History)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("AI 历史会话")
                                .tooltip(format_args!("历史会话 ({})", sessions.len()))
                                .response();
                            with_compact_popover(ui, |ui| {
                                ui.popover(&hist_trig)
                                    .side(Side::Bottom)
                                    .align(Align::End)
                                    .children(|ui| {
                                        hist_popover_rendered = true;
                                        any_popover_open = true;
                                        ui.with_theme(t, |ui| {
                                            show_sessions_popover(
                                                ui,
                                                sessions,
                                                active_session_id,
                                                is_dark,
                                                is_main_tab,
                                                &mut action,
                                            );
                                        });
                                    });
                            });
                        }
                        {
                            let connected_mcp_tools: usize = mcp_servers
                                .iter()
                                .filter(|s| s.enabled && s.connected)
                                .map(|s| s.tool_count)
                                .sum();
                            let agent_cfg_tip = format!(
                                "Agent 配置（AGENTS.md · {} 技能 · {} 个 MCP 工具）",
                                loaded_skills.len(),
                                connected_mcp_tools
                            );
                            let agent_cfg_trig = ui
                                .button("Agent 配置")
                                .icon(IconName::FileText)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("Agent 配置（AGENTS.md、Skills 与 MCP）")
                                .tooltip(agent_cfg_tip)
                                .response();
                            with_compact_popover(ui, |ui| {
                                ui.popover(&agent_cfg_trig)
                                    .side(Side::Bottom)
                                    .align(Align::End)
                                    .children(|ui| {
                                        any_popover_open = true;
                                        ui.with_theme(t, |ui| {
                                            show_agent_resources_popover(
                                                ui,
                                                loaded_skills,
                                                mcp_servers,
                                                is_dark,
                                                &mut action,
                                            );
                                        });
                                    });
                            });
                        }
                        if ui
                            .button("清空 AI 对话")
                            .icon(IconName::Trash)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(messages.is_empty() && !sending)
                            .aria_label("清空 AI 对话")
                            .tooltip("清空当前对话")
                            .clicked()
                        {
                            confirm_clear = true;
                        }
                        if ui
                            .button("AI 设置")
                            .icon(IconName::Settings)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("打开 AI 配置")
                            .tooltip("打开 AI 助手设置")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                        }
                        match surface {
                            AiChatSurface::Sidebar(_) => {
                                if ui
                                    .button("移至主标签栏")
                                    .icon(IconName::PanelBottomToEditor)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("AI 移至主标签栏")
                                    .tooltip("在主标签栏打开 AI 对话")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::PromoteToMainTab);
                                }
                                if ui
                                    .button("收起 AI 面板")
                                    .icon(IconName::CollapseRight)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("收起 AI 面板")
                                    .tooltip(format_args!("收起 AI 面板 ({toggle_ai_key})"))
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::Close);
                                }
                            }
                            AiChatSurface::MainTab { tab_id, .. } => {
                                if ui
                                    .button("收回到右侧栏")
                                    .icon(IconName::CollapseRight)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .aria_label("AI 收回到右侧栏")
                                    .tooltip("收回到右侧 AI 面板")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::DemoteToSidebar(tab_id));
                                }
                            }
                        }
                        });
                    });
                });
            ui.separator();

            // 1.5) Inline destructive Clear confirmation banner (zero grey bar; subtle danger tint).
            if confirm_clear && (!messages.is_empty() || sending) {
                if ui.take_key(cpui::Key::Escape) {
                    confirm_clear = false;
                } else {
                    ui.row()
                        .w_fill()
                        .px(12)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .bg(t.danger.alpha(if is_dark { 0.16 } else { 0.09 }))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .children(|ui| {
                                    ui.text(format_args!(
                                        "清空当前对话（{} 条）？",
                                        messages.len()
                                    ))
                                    .text_size(11.5)
                                    .text_color(t.danger)
                                    .truncate();
                                });
                            if ui
                                .button("取消")
                                .small()
                                .ghost()
                                .aria_label("取消清空对话")
                                .clicked()
                            {
                                confirm_clear = false;
                            }
                            if ui
                                .button("确认清空")
                                .small()
                                .danger()
                                .aria_label("确认清空对话")
                                .clicked()
                            {
                                confirm_clear = false;
                                action = Some(AiSidebarAction::Clear);
                            }
                        });
                }
            }

            // 2) Actionable banner ONLY when a cloud endpoint is missing its API key.
            if has_workspace && looks_like_cloud_without_key(base_url, api_key) {
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(7)
                    .gap(8)
                    .items_center()
                    .bg(t.warning.alpha(if is_dark { 0.14 } else { 0.10 }))
                    .children(|ui| {
                        ui.text("尚未配置 API Key").text_size(11.5);
                        ui.spacer();
                        if ui
                            .button("去配置")
                            .small()
                            .outline()
                            .aria_label("配置 API Key")
                            .clicked()
                        {
                            action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                        }
                    });
            }

            // 3) Main scrollable conversation (virtualized via `ui.list`) / centered empty state.
            let list_pl = if is_main_tab { 24.0 } else { 12.0 };
            let list_pr = if is_main_tab { 18.0 } else { 10.0 };
            let list_py = if is_main_tab { 20.0 } else { 12.0 };
            let msg_gap = if is_main_tab { 22.0 } else { 17.0 };

            let (chat_scroll, vis_msg_len): (cpui::Response, usize) =
                if !has_workspace || messages.is_empty() {
                    let (_, resp) = ui
                        .scroll()
                        .w_fill()
                        .h_fill()
                        .pl(list_pl)
                        .pr(list_pr)
                        .py(list_py)
                        .stick_to_end()
                        .scrollbar_gutter()
                        .children_with_response(|ui| {
                            ui.column()
                                .w_fill()
                                .min_w(0)
                                .when(is_main_tab, |c| c.items_center())
                                .children(|ui| {
                                    let col_w = if is_main_tab {
                                        ui.available_width().min(main_col_max_w)
                                    } else {
                                        ui.available_width()
                                    };
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .when(is_main_tab, |c| c.max_w(main_col_max_w))
                                        .children(|ui| {
                if !has_workspace {
                    ui.column().w_fill().py(48).center().children(|ui| {
                        show_quiet_empty(
                            ui,
                            IconName::MessageSquare,
                            "打开工作区后即可使用 AI 助手与插件生成",
                        );
                    });
                } else {
                    let skill_count = loaded_skills.len();
                    let mcp_count = mcp_servers.len();
                    ui.column()
                        .w_fill()
                        .pt(if is_main_tab { 44 } else { 24 })
                        .pb(16)
                        .gap(if is_main_tab { 22 } else { 16 })
                        .items_center()
                        .children(|ui| {
                            // Quiet editorial hero with subtle accented emblem + live capability strip
                            ui.column().items_center().gap(7).children(|ui| {
                                let emblem_sz = if is_main_tab { 44 } else { 38 };
                                ui.row()
                                    .size(emblem_sz, emblem_sz)
                                    .rounded(if is_main_tab { 14 } else { 12 })
                                    .bg(t.accent.alpha(if is_dark { 0.16 } else { 0.09 }))
                                    .border(1, t.accent.alpha(if is_dark { 0.32 } else { 0.20 }))
                                    .center()
                                    .children(|ui| {
                                        ui.icon(IconName::Sparkle)
                                            .size(if is_main_tab { 20 } else { 17 })
                                            .text_color(t.accent);
                                    });
                                ui.text("HTTP 调试与插件助手")
                                    .text_size(if is_main_tab { 16.5 } else { 14.0 });
                                ui.text("分析抓包流量、编写热重载 QuickJS 插件，或管理 Skill 与 MCP")
                                    .text_size(if is_main_tab { 12.5 } else { 11.5 })
                                    .muted();
                                ui.flow()
                                    .gap_x(6)
                                    .gap_y(4)
                                    .items_center()
                                    .children(|ui| {
                                        if skill_count > 0 {
                                            ui.row()
                                                .px(7)
                                                .py(2)
                                                .gap(4)
                                                .rounded(999)
                                                .border(1, t.border)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.icon(IconName::Sparkle)
                                                        .size(10.5)
                                                        .text_color(t.accent);
                                                    ui.text(format_args!("{skill_count} 技能"))
                                                        .text_size(10.5)
                                                        .muted();
                                                });
                                        }
                                        if mcp_count > 0 {
                                            ui.row()
                                                .px(7)
                                                .py(2)
                                                .gap(4)
                                                .rounded(999)
                                                .border(1, t.border)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.icon(IconName::Plug)
                                                        .size(10.5)
                                                        .text_color(t.accent);
                                                    ui.text(format_args!("{mcp_count} MCP"))
                                                        .text_size(10.5)
                                                        .muted();
                                                });
                                        }
                                        if has_active_ctx {
                                            ui.row()
                                                .px(7)
                                                .py(2)
                                                .gap(4)
                                                .rounded(999)
                                                .bg(t.accent.alpha(if is_dark { 0.16 } else { 0.08 }))
                                                .border(
                                                    1,
                                                    t.accent.alpha(if is_dark { 0.30 } else { 0.20 }),
                                                )
                                                .items_center()
                                                .children(|ui| {
                                                    ui.icon(IconName::Zap)
                                                        .size(10.5)
                                                        .text_color(t.accent);
                                                    ui.text("已检测到选中流量")
                                                        .text_size(10.5)
                                                        .text_color(t.accent);
                                                });
                                        }
                                    });
                            });

                            let starters: [(IconName, &str, &str, bool); 5] = [
                                if has_active_ctx {
                                    (
                                        IconName::Zap,
                                        "分析当前选中的请求与响应",
                                        "请分析我附带的 HTTP 请求与响应，指出潜在问题、鉴权方式与可调试点。",
                                        true,
                                    )
                                } else {
                                    (
                                        IconName::Shield,
                                        "帮我排查一个 HTTP 401 / 403 请求",
                                        "我抓到一个返回 401/403 的 API 请求，应该按什么顺序排查请求头、Cookie 与签名？",
                                        false,
                                    )
                                },
                                (
                                    IconName::Plug,
                                    "写一个自动注入认证 Header 的插件",
                                    "请帮我写一个 FloatSuite 插件，对 api.example.com 的请求自动注入 X-Auth-Token 请求头。",
                                    false,
                                ),
                                (
                                    IconName::Globe,
                                    "写一个标记慢响应并打标签的插件",
                                    "请帮我写一个 FloatSuite 插件，在 onResponse 中检查响应状态码和体大小，为异常响应打标签并写备注。",
                                    false,
                                ),
                                (
                                    IconName::Sparkle,
                                    "添加一个 Skill",
                                    "请帮我在 ~/.floatsuite/agents/skills/ 中添加一个新 Skill（创建目录与 SKILL.md），请先询问我这个 Skill 的名称、触发条件与具体工作流。",
                                    false,
                                ),
                                (
                                    IconName::Terminal,
                                    "添加一个 MCP",
                                    "请帮我在 ~/.floatsuite/agents/mcp.json 中添加一个新的 MCP Server 配置（支持 stdio 命令或 HTTP URL），请先询问我服务名称、连接方式与所需参数/环境变量。",
                                    false,
                                ),
                            ];

                            let starter_hover_border =
                                t.accent.alpha(if is_dark { 0.42 } else { 0.34 });
                            let render_starter_card =
                                |ui: &mut Ui<'_>,
                                 s_idx: usize,
                                 icon: IconName,
                                 label: &str,
                                 prompt: &str,
                                 attach: bool,
                                 action: &mut Option<AiSidebarAction>| {
                                    ui.key(("ai_starter", s_idx), |ui| {
                                        let row_resp = ui
                                            .row()
                                            .w_fill()
                                            .min_w(0)
                                            .px(if is_main_tab { 13 } else { 11 })
                                            .py(if is_main_tab { 10 } else { 8 })
                                            .gap(9)
                                            .items_center()
                                            .rounded(if is_main_tab { 11 } else { 9 })
                                            .bg(starter_bg)
                                            .border(
                                                1,
                                                if attach {
                                                    t.accent.alpha(if is_dark { 0.34 } else { 0.24 })
                                                } else {
                                                    t.border
                                                },
                                            )
                                            .hover(|s| {
                                                s.bg(starter_hover)
                                                    .border(1, starter_hover_border)
                                            })
                                            .children_with_response(|ui| {
                                                ui.row()
                                                    .size(24, 24)
                                                    .rounded(7)
                                                    .bg(if attach {
                                                        t.accent.alpha(if is_dark {
                                                            0.20
                                                        } else {
                                                            0.11
                                                        })
                                                    } else {
                                                        t.muted.alpha(if is_dark {
                                                            0.55
                                                        } else {
                                                            0.75
                                                        })
                                                    })
                                                    .center()
                                                    .children(|ui| {
                                                        ui.icon(icon).size(12.5).text_color(
                                                            if attach {
                                                                t.accent
                                                            } else {
                                                                t.muted_foreground
                                                            },
                                                        );
                                                    });
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .overflow_hidden()
                                                    .children(|ui| {
                                                        ui.text(label)
                                                            .text_size(if is_main_tab {
                                                                12.5
                                                            } else {
                                                                12.0
                                                            })
                                                            .truncate();
                                                    });
                                                ui.icon(IconName::ChevronRight)
                                                    .size(12)
                                                    .text_color(t.muted_foreground.alpha(0.75));
                                            })
                                            .1;
                                        if row_resp.clicked() {
                                            *action = Some(AiSidebarAction::SendStarter {
                                                prompt: prompt.to_owned(),
                                                attach_context: attach,
                                            });
                                        }
                                    });
                                };

                            let use_two_col = is_main_tab && col_w >= 540.0;
                            ui.column()
                                .w_fill()
                                .when(is_main_tab, |c| c.max_w(580.0))
                                .gap(if is_main_tab { 8 } else { 6 })
                                .children(|ui| {
                                    if use_two_col {
                                        let (i0, l0, p0, a0) = starters[0];
                                        render_starter_card(ui, 0, i0, l0, p0, a0, &mut action);
                                        for pair in [(1usize, 2usize), (3usize, 4usize)] {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(8)
                                                .children(|ui| {
                                                    for idx in [pair.0, pair.1] {
                                                        let (ic, lb, pr, at) = starters[idx];
                                                        ui.column()
                                                            .w(cpui::Sizing::Grow(1.0))
                                                            .min_w(0)
                                                            .children(|ui| {
                                                                render_starter_card(
                                                                    ui,
                                                                    idx,
                                                                    ic,
                                                                    lb,
                                                                    pr,
                                                                    at,
                                                                    &mut action,
                                                                );
                                                            });
                                                    }
                                                });
                                        }
                                    } else {
                                        for (s_idx, (ic, lb, pr, at)) in
                                            starters.iter().enumerate()
                                        {
                                            render_starter_card(
                                                ui, s_idx, *ic, lb, pr, *at, &mut action,
                                            );
                                        }
                                    }
                                });
                        });
                }
                                        });
                                });
                        });
                    (resp, 0)
                } else {
                    let msg_count = messages.len();
                    let first_id = messages.first().map_or(0, |m| m.id);
                    let cur_max_msg_id = messages.last().map_or(0, |m| m.id);
                    let initial_max_id = ui.local_mut(
                        ("ai_seen_msgs", is_main_tab),
                        AiSeenMessagesState::default,
                        |st| {
                            if !st.initialized || st.session_id != active_session_id {
                                st.session_id = active_session_id;
                                st.initialized = true;
                                st.initial_max_id = cur_max_msg_id;
                            }
                            st.initial_max_id
                        },
                    );

                    // Memoized visible message indices (`Arc<Vec<usize>>`) so streaming ticks only
                    // render rows intersecting the viewport (O(visible) instead of O(total_messages)).
                    let (vis_indices, earlier_count): (Arc<Vec<usize>>, usize) = ui.local_mut(
                        ("ai_vis_msg_indices", is_main_tab),
                        CachedVisibleMsgIndices::default,
                        |cache| {
                            if !cache.valid
                                || cache.session_id != active_session_id
                                || cache.msg_count != msg_count
                                || cache.first_id != first_id
                                || cache.last_id != cur_max_msg_id
                                || cache.latest_compact_idx != latest_compact_idx
                                || cache.compact_earlier_expanded != compact_earlier_expanded
                            {
                                let start_idx = if compact_earlier_expanded {
                                    0
                                } else {
                                    latest_compact_idx.unwrap_or(0)
                                };
                                let indices: Vec<usize> = (start_idx..msg_count).collect();
                                let earlier = latest_compact_idx
                                    .filter(|&cidx| cidx > 0)
                                    .map_or(0, |cidx| {
                                        messages[..cidx]
                                            .iter()
                                            .filter(|m| m.role != AiRole::Compact)
                                            .count()
                                    });
                                cache.session_id = active_session_id;
                                cache.msg_count = msg_count;
                                cache.first_id = first_id;
                                cache.last_id = cur_max_msg_id;
                                cache.latest_compact_idx = latest_compact_idx;
                                cache.compact_earlier_expanded = compact_earlier_expanded;
                                cache.earlier_count = earlier;
                                cache.valid = true;
                                cache.indices = Arc::new(indices);
                            }
                            (Arc::clone(&cache.indices), cache.earlier_count)
                        },
                    );

                    let vis_len = vis_indices.len();
                    let bubble_pad_x = if is_main_tab { 14.0 } else { 12.0 };
                    let user_text_size = if is_main_tab { 13.5 } else { 12.5 };
                    let user_line_h = if is_main_tab { 21.0 } else { 19.0 };
                    let now_elapsed = ui.elapsed();

                    let list_resp = ui
                        .list(vis_len)
                        .estimated_row_height(96.0)
                        .fill()
                        .stick_to_end()
                        .scrollbar_gutter()
                        .row_key(|vi| messages[vis_indices[vi]].id)
                        .show(|ui, vi| {
                            let idx = vis_indices[vi];
                            let msg = &messages[idx];
                            let is_last = idx + 1 == msg_count;
                            let show_compact_divider =
                                latest_compact_idx == Some(idx) && idx > 0 && earlier_count > 0;

                            // `ui.list` wraps each row in `Style::row().w_fill()`; using
                            // `Sizing::Percent(1.0)` instead of `w_fill()` pins the row column to
                            // the exact list viewport width on the main axis instead of letting
                            // bottom-up child `min_w` (e.g. narrow-sidebar tables/code cards)
                            // push the row past the right edge.
                            ui.column()
                                .w(cpui::Sizing::Percent(1.0))
                                .min_w(0)
                                .pl(list_pl)
                                .pr(list_pr)
                                .pt(if vi == 0 { list_py } else { 0.0 })
                                .pb(if vi + 1 == vis_len { list_py } else { msg_gap })
                                .when(is_main_tab, |c| c.items_center())
                                .children(|ui| {
                                    let avail_w = ui.available_width();
                                    let col_w = if is_main_tab {
                                        avail_w.min(main_col_max_w)
                                    } else {
                                        avail_w
                                    };
                                    let bubble_max_w = if is_main_tab {
                                        (col_w * 0.76)
                                            .min(600.0)
                                            .min((col_w - 8.0).max(120.0))
                                            .max(120.0)
                                    } else {
                                        (col_w * 0.85)
                                            .min(480.0)
                                            .min((col_w - 8.0).max(120.0))
                                            .max(120.0)
                                    };
                                    let bubble_inner_max_w =
                                        (bubble_max_w - bubble_pad_x * 2.0).max(72.0);

                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .when(is_main_tab, |c| c.max_w(main_col_max_w))
                                        .when(show_compact_divider, |c| c.gap(msg_gap))
                                        .children(|ui| {
                            if show_compact_divider {
                                let chev = if compact_earlier_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                };
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .gap(8)
                                    .items_center()
                                    .children(|ui| {
                                        ui.row().w_fill().h(1).bg(t.border);
                                        let clicked = if compact_earlier_expanded {
                                            ui.button(format_args!(
                                                "收起较早消息（{earlier_count} 条）"
                                            ))
                                            .icon(chev)
                                            .small()
                                            .ghost()
                                            .aria_label("切换已压缩较早消息")
                                            .clicked()
                                        } else {
                                            ui.button(format_args!(
                                                "已压缩 {earlier_count} 条较早消息 · 展开查看"
                                            ))
                                            .icon(chev)
                                            .small()
                                            .ghost()
                                            .aria_label("切换已压缩较早消息")
                                            .clicked()
                                        };
                                        if clicked {
                                            action = Some(AiSidebarAction::ToggleCompactEarlier);
                                        }
                                        ui.row().w_fill().h(1).bg(t.border);
                                    });
                            }
                            ui.key(("ai_msg", msg.id), |ui| match msg.role {
                                AiRole::Compact => {
                                    let chev = if msg.compact_expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    };
                                    let reveal = disclosure_open_progress(
                                        ui,
                                        ("ai_compact_reveal", is_main_tab, msg.id),
                                        msg.compact_expanded,
                                        0.18,
                                    );
                                    let mut muted_btn_theme = t;
                                    muted_btn_theme.foreground = t.muted_foreground;
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .py(2)
                                        .gap(6)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(8)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.row().w_fill().h(1).bg(t.border);
                                                    ui.with_theme(muted_btn_theme, |ui| {
                                                        let prefix = if msg.compact_auto {
                                                            "已自动压缩上下文"
                                                        } else {
                                                            "已压缩上下文"
                                                        };
                                                        let clicked = if msg.compact_tokens_before > 0
                                                        {
                                                            let before_s = format_compact_tokens(
                                                                msg.compact_tokens_before,
                                                            );
                                                            let after_s = format_compact_tokens(
                                                                msg.compact_tokens_after,
                                                            );
                                                            let freed_s = format_compact_tokens(
                                                                msg.compact_tokens_before
                                                                    .saturating_sub(
                                                                        msg.compact_tokens_after,
                                                                    ),
                                                            );
                                                            ui.button(format_args!(
                                                                "{prefix} · {before_s} → {after_s} tokens（释放 {freed_s} · {} 条）",
                                                                msg.compacted_count
                                                            ))
                                                            .icon(chev)
                                                            .small()
                                                            .ghost()
                                                            .aria_label("切换上下文摘要")
                                                            .tooltip(if msg.compact_expanded {
                                                                "收起上下文压缩摘要"
                                                            } else {
                                                                "展开查看上下文压缩摘要"
                                                            })
                                                            .clicked()
                                                        } else {
                                                            ui.button(format_args!(
                                                                "{prefix} · 共 {} 条消息",
                                                                msg.compacted_count
                                                            ))
                                                            .icon(chev)
                                                            .small()
                                                            .ghost()
                                                            .aria_label("切换上下文摘要")
                                                            .tooltip(if msg.compact_expanded {
                                                                "收起上下文压缩摘要"
                                                            } else {
                                                                "展开查看上下文压缩摘要"
                                                            })
                                                            .clicked()
                                                        };
                                                        if clicked {
                                                            action = Some(
                                                                AiSidebarAction::ToggleCompactSummary(
                                                                    msg.id,
                                                                ),
                                                            );
                                                        }
                                                    });
                                                    ui.row().w_fill().h(1).bg(t.border);
                                                });
                                            if msg.compact_expanded && !msg.content.is_empty() {
                                                ui.row()
                                                    .w_fill()
                                                    .min_w(0)
                                                    .pl(6)
                                                    .gap(10)
                                                    .opacity(reveal)
                                                    .translate(0.0, (1.0 - reveal) * -4.0)
                                                    .children(|ui| {
                                                        ui.row().w(2).h_fill().bg(t.border_strong);
                                                        ui.column()
                                                            .w_fill()
                                                            .min_w(0)
                                                            .py(2)
                                                            .children(|ui| {
                                                                let mut md_act: Option<
                                                                    MarkdownAction,
                                                                > = None;
                                                                show_markdown_streaming(
                                                                    ui,
                                                                    msg.id,
                                                                    &msg.content,
                                                                    false,
                                                                    &mut md_act,
                                                                );
                                                                if let Some(
                                                                    MarkdownAction::CopyCode(code),
                                                                ) = md_act
                                                                {
                                                                    action = Some(
                                                                        AiSidebarAction::CopyText(
                                                                            code,
                                                                        ),
                                                                    );
                                                                }
                                                            });
                                                    });
                                            }
                                        });
                                }
                                AiRole::User => {
                                    let (enter_op, enter_y) = message_entrance_motion(
                                        ui,
                                        is_main_tab,
                                        msg.id,
                                        msg.id > initial_max_id,
                                    );
                                    let bubble_bg =
                                        t.accent.alpha(if is_dark { 0.18 } else { 0.085 });
                                    let bubble_border =
                                        t.accent.alpha(if is_dark { 0.28 } else { 0.16 });
                                    let copied_key = ("ai_copied_until", is_main_tab, msg.id);
                                    let copied_until =
                                        ui.local(copied_key, || Option::<Duration>::None);
                                    let is_copied = copied_until
                                        .is_some_and(|until| now_elapsed < until);
                                    if let Some(until) = copied_until
                                        && now_elapsed < until
                                    {
                                        ui.request_repaint_after(
                                            until.saturating_sub(now_elapsed),
                                        );
                                    }
                                    let mut user_just_copied = false;
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .gap(4)
                                        .opacity(enter_op)
                                        .translate(0.0, enter_y)
                                        .children(|ui| {
                                        ui.row().w_fill().min_w(0).justify_end().children(|ui| {
                                            ui.column()
                                                .max_w(bubble_max_w)
                                                .min_w(0)
                                                .px(bubble_pad_x)
                                                .py(if is_main_tab { 10 } else { 8 })
                                                .gap(5)
                                                .rounded(if is_main_tab { 15 } else { 12 })
                                                .bg(bubble_bg)
                                                .border(1, bubble_border)
                                                .children(|ui| {
                                                    if let Some(ctx_label) =
                                                        msg.context_label.as_deref()
                                                    {
                                                        ui.row()
                                                            .max_w(bubble_inner_max_w)
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .gap(4)
                                                            .px(6)
                                                            .py(2)
                                                            .rounded(5)
                                                            .bg(t.accent.alpha(if is_dark {
                                                                0.24
                                                            } else {
                                                                0.12
                                                            }))
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.icon(IconName::Zap)
                                                                    .size(11)
                                                                    .text_color(t.accent);
                                                                ui.text(format_args!("{ctx_label}"))
                                                                    .text_size(10.5)
                                                                    .mono()
                                                                    .truncate();
                                                            });
                                                    }
                                                    if !msg.images.is_empty() {
                                                        ui.column().gap(6).children(|ui| {
                                                            for chunk in msg.images.chunks(2) {
                                                                ui.row()
                                                                    .gap(6)
                                                                    .items_center()
                                                                    .children(|ui| {
                                                                        for img in chunk {
                                                                            ui.key(
                                                                                (
                                                                                    "ai-msg-img",
                                                                                    img.id,
                                                                                ),
                                                                                |ui| {
                                                                                    show_sent_image_thumb(
                                                                                        ui, img,
                                                                                        is_dark,
                                                                                    );
                                                                                },
                                                                            );
                                                                        }
                                                                    });
                                                            }
                                                        });
                                                    }
                                                    if !msg.content.is_empty() {
                                                        ui.rich_text::<()>(|rt| {
                                                            rt.text(&msg.content);
                                                        })
                                                        .w_fill()
                                                        .text_size(user_text_size)
                                                        .line_height(user_line_h)
                                                        .selectable();
                                                    }
                                                });
                                        });
                                        if !msg.content.is_empty() {
                                            ui.row()
                                                .w_fill()
                                                .justify_end()
                                                .items_center()
                                                .gap(4)
                                                .children(|ui| {
                                                    let copy_btn = |ui: &mut Ui<'_>| {
                                                        if ui
                                                            .button("复制")
                                                            .icon(if is_copied {
                                                                IconName::Check
                                                            } else {
                                                                IconName::Copy
                                                            })
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label("复制用户消息")
                                                            .tooltip(if is_copied {
                                                                "已复制"
                                                            } else {
                                                                "复制消息"
                                                            })
                                                            .clicked()
                                                        {
                                                            user_just_copied = true;
                                                            action = Some(
                                                                AiSidebarAction::CopyText(
                                                                    msg.content.clone(),
                                                                ),
                                                            );
                                                        }
                                                    };
                                                    if is_copied {
                                                        let mut ok_t = ui.theme();
                                                        ok_t.foreground = t.success;
                                                        ui.with_theme(ok_t, copy_btn);
                                                    } else {
                                                        with_chrome_icons(ui, copy_btn);
                                                    }
                                                });
                                        }
                                    });
                                    if user_just_copied {
                                        ui.local_mut(
                                            copied_key,
                                            || Option::<Duration>::None,
                                            |v| {
                                                *v = Some(
                                                    now_elapsed + Duration::from_millis(1400),
                                                );
                                            },
                                        );
                                    }
                                }
                                AiRole::Assistant => {
                                    let is_streaming_here = sending && is_last;
                                    let (enter_op, enter_y) = message_entrance_motion(
                                        ui,
                                        is_main_tab,
                                        msg.id,
                                        msg.id > initial_max_id,
                                    );
                                    let copied_key = ("ai_copied_until", is_main_tab, msg.id);
                                    let copied_until =
                                        ui.local(copied_key, || Option::<Duration>::None);
                                    let is_copied = copied_until
                                        .is_some_and(|until| now_elapsed < until);
                                    if let Some(until) = copied_until
                                        && now_elapsed < until
                                    {
                                        ui.request_repaint_after(
                                            until.saturating_sub(now_elapsed),
                                        );
                                    }
                                    let mut asst_just_copied = false;
                                    let mut trace_has_live_spinner = false;
                                    ui.column()
                                        .w_fill()
                                        .min_w(0)
                                        .gap(9)
                                        .opacity(enter_op)
                                        .translate(0.0, enter_y)
                                        .children(|ui| {
                                        // Quiet editorial execution trace (thinking + tool calls)
                                        if !msg.tool_calls.is_empty() {
                                            trace_has_live_spinner = show_agent_execution_trace(
                                                ui,
                                                msg.id,
                                                &msg.reasoning,
                                                msg.thinking_secs,
                                                msg.reasoning_expanded,
                                                &msg.tool_calls,
                                                is_streaming_here,
                                                !msg.content.is_empty(),
                                                is_dark,
                                                &mut action,
                                            );
                                        } else if !msg.reasoning.is_empty() {
                                            show_quiet_reasoning_block(
                                                ui,
                                                msg.id,
                                                &msg.reasoning,
                                                msg.thinking_secs,
                                                msg.reasoning_expanded,
                                                is_streaming_here && msg.content.is_empty(),
                                                &mut action,
                                            );
                                        }

                                        // Markdown editorial body + syntax-highlighted code cards
                                        if !msg.content.is_empty() {
                                            let mut md_act: Option<MarkdownAction> = None;
                                            show_markdown_streaming(
                                                ui,
                                                msg.id,
                                                &msg.content,
                                                is_streaming_here,
                                                &mut md_act,
                                            );
                                            if let Some(ma) = md_act {
                                                match ma {
                                                    MarkdownAction::CopyCode(code) => {
                                                        action =
                                                            Some(AiSidebarAction::CopyText(code));
                                                    }
                                                    MarkdownAction::SavePlugin {
                                                        file_name,
                                                        source,
                                                    } => {
                                                        action = Some(
                                                            AiSidebarAction::SavePluginCode {
                                                                file_name,
                                                                source,
                                                            },
                                                        );
                                                    }
                                                    MarkdownAction::OpenLink(href) => {
                                                        open_link = Some(href);
                                                    }
                                                }
                                            }
                                        }

                                        // Bespoke 3-dot wave streaming indicator + live tok/s + scrolling gray thinking ticker
                                        if is_streaming_here
                                            && (!msg.content.is_empty() || !trace_has_live_spinner)
                                        {
                                            let r_len = msg.reasoning.len();
                                            let live_think: Option<Arc<str>> = if r_len == 0 {
                                                None
                                            } else {
                                                let r_tail_hash =
                                                    reasoning_tail_hash(&msg.reasoning);
                                                ui.local_mut(
                                                    ("ai_live_think_cache", is_main_tab, msg.id),
                                                    LiveThinkingTickerCache::default,
                                                    |cache| {
                                                        if !cache.valid
                                                            || cache.msg_id != msg.id
                                                            || cache.reasoning_len != r_len
                                                            || cache.tail_hash != r_tail_hash
                                                        {
                                                            cache.msg_id = msg.id;
                                                            cache.reasoning_len = r_len;
                                                            cache.tail_hash = r_tail_hash;
                                                            cache.valid = true;
                                                            cache.ticker =
                                                                extract_live_thinking_ticker(
                                                                    &msg.reasoning,
                                                                )
                                                                .map(Arc::<str>::from);
                                                        }
                                                        cache.ticker.as_ref().map(Arc::clone)
                                                    },
                                                )
                                            };
                                            if show_live_streaming_wave(
                                                ui,
                                                msg.id,
                                                live_tps,
                                                live_tps_calibrated,
                                                live_think.as_deref(),
                                                surface_bg,
                                                is_dark,
                                            ) && !msg.reasoning.trim().is_empty()
                                            {
                                                action = Some(AiSidebarAction::ToggleReasoning(
                                                    msg.id,
                                                ));
                                            }
                                        } else if !is_streaming_here
                                            && (!msg.content.is_empty() || msg.interrupted)
                                        {
                                            // Quiet turn action footer
                                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                                if msg.interrupted {
                                                    ui.row()
                                                        .px(6)
                                                        .py(1)
                                                        .rounded(5)
                                                        .bg(t.warning.alpha(if is_dark {
                                                            0.18
                                                        } else {
                                                            0.12
                                                        }))
                                                        .children(|ui| {
                                                            ui.text("已打断")
                                                                .text_size(10.5)
                                                                .text_color(t.warning);
                                                        });
                                                }
                                                if !msg.content.is_empty() {
                                                    let copy_btn = |ui: &mut Ui<'_>| {
                                                        if ui
                                                            .button("复制")
                                                            .icon(if is_copied {
                                                                IconName::Check
                                                            } else {
                                                                IconName::Copy
                                                            })
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label("复制 AI 回复")
                                                            .tooltip(if is_copied {
                                                                "已复制全文"
                                                            } else {
                                                                "复制回复全文"
                                                            })
                                                            .clicked()
                                                        {
                                                            asst_just_copied = true;
                                                            action = Some(
                                                                AiSidebarAction::CopyText(
                                                                    msg.content.clone(),
                                                                ),
                                                            );
                                                        }
                                                    };
                                                    if is_copied {
                                                        let mut ok_t = ui.theme();
                                                        ok_t.foreground = t.success;
                                                        ui.with_theme(ok_t, copy_btn);
                                                    } else {
                                                        with_chrome_icons(ui, copy_btn);
                                                    }
                                                }
                                                with_chrome_icons(ui, |ui| {
                                                    if is_last
                                                        && !sending
                                                        && ui
                                                            .button("重新生成")
                                                            .icon(IconName::Refresh)
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label("重新生成回复")
                                                            .tooltip("重新生成")
                                                            .clicked()
                                                    {
                                                        action =
                                                            Some(AiSidebarAction::Regenerate);
                                                    }
                                                    if !msg.content.is_empty()
                                                        && ui
                                                            .button("在编辑器里打开")
                                                            .icon(IconName::Edit)
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label("在编辑器里打开")
                                                            .tooltip("在编辑器里打开（新建空白缓冲区）")
                                                            .clicked()
                                                    {
                                                        action = Some(
                                                            AiSidebarAction::OpenInEditor(
                                                                msg.content.clone(),
                                                            ),
                                                        );
                                                    }
                                                });
                                            });
                                        }
                                    });
                                    if asst_just_copied {
                                        ui.local_mut(
                                            copied_key,
                                            || Option::<Duration>::None,
                                            |v| {
                                                *v = Some(
                                                    now_elapsed + Duration::from_millis(1400),
                                                );
                                            },
                                        );
                                    }
                                }
                            });
                                        });
                                });
                        });
                    (list_resp, vis_len)
                };
            if *ai_scroll_to_bottom {
                if vis_msg_len > 0 {
                    ui.scroll_to_row(&chat_scroll, vis_msg_len - 1);
                }
                ui.scroll_to_end(&chat_scroll);
                *ai_scroll_to_bottom = false;
            }

            // Smooth animated floating "回到底部" pill when scrolled up >120px in a conversation
            let scrolled_up = !messages.is_empty()
                && ui
                    .scroll_metrics(&chat_scroll)
                    .is_some_and(|m| m.max_offset() - m.offset > 120.0);
            let jump_t = ui.animate_with(
                ("ai_jump_bottom_t", is_main_tab),
                if scrolled_up { 1.0 } else { 0.0 },
                Motion::new(0.18).cubic_bezier(0.2, 0.0, 0.0, 1.0),
            );
            if jump_t > 0.02 {
                ui.row()
                    .w_fill()
                    .justify_center()
                    .pb(4)
                    .opacity(jump_t)
                    .translate(0.0, (1.0 - jump_t) * 8.0)
                    .children(|ui| {
                        let pill_bg = if is_dark {
                            Color::hex(0x232936)
                        } else {
                            Color::hex(0xffffff)
                        };
                        let pill_resp = ui
                            .row()
                            .px(10)
                            .py(4)
                            .gap(5)
                            .rounded(999)
                            .bg(pill_bg)
                            .border(1, t.border_strong)
                            .shadow_sm()
                            .hover(|s| s.bg(t.muted).border(1, t.accent.alpha(0.45)))
                            .items_center()
                            .children_with_response(|ui| {
                                ui.icon(IconName::ArrowDown)
                                    .size(11.5)
                                    .text_color(t.accent);
                                ui.text("回到底部").text_size(11.0);
                            })
                            .1;
                        if pill_resp.clicked() {
                            if vis_msg_len > 0 {
                                ui.scroll_to_row(&chat_scroll, vis_msg_len - 1);
                            }
                            ui.scroll_to_end(&chat_scroll);
                        }
                    });
            }

            // 4) Inline error strip (if last request failed)
            if let Some(err) = last_error {
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(if is_main_tab { 24 } else { 10 })
                    .pb(4)
                    .when(is_main_tab, |c| c.items_center())
                    .children(|ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |r| r.max_w(main_col_max_w))
                            .px(9)
                            .py(6)
                            .gap(6)
                            .rounded(8)
                            .bg(t.danger.alpha(if is_dark { 0.16 } else { 0.09 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(format_args!("{err}"))
                                    .text_size(11.5)
                                    .text_color(t.danger)
                                    .w_fill();
                                if !messages.is_empty()
                                    && !sending
                                    && ui
                                        .button("重试")
                                        .small()
                                        .ghost()
                                        .aria_label("重试 AI 消息")
                                        .clicked()
                                {
                                    action = Some(AiSidebarAction::Regenerate);
                                }
                            });
                    });
            }

            // 4.1) Inline tool-round / output-length cutoff notice strip with one-click Continue
            if !sending && !compacting && (hit_tool_round_limit || truncated_by_length) {
                let notice_text = if hit_tool_round_limit {
                    format!(
                        "已达到最大工具调用轮数上限（{last_rounds_used} 轮），可在 AI 设置中将 max_tool_rounds 设为 0（不限）"
                    )
                } else {
                    "本次回复因达到输出长度上限（length）而被截断".to_owned()
                };
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(if is_main_tab { 24 } else { 10 })
                    .pb(4)
                    .when(is_main_tab, |c| c.items_center())
                    .children(|ui| {
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |r| r.max_w(main_col_max_w))
                            .px(9)
                            .py(6)
                            .gap_x(6)
                            .gap_y(4)
                            .rounded(8)
                            .bg(t.warning.alpha(if is_dark { 0.16 } else { 0.09 }))
                            .border(1, t.warning.alpha(if is_dark { 0.30 } else { 0.24 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(format_args!("{notice_text}"))
                                    .text_size(11.5);
                                if ui
                                    .button("AI 设置")
                                    .small()
                                    .ghost()
                                    .aria_label("打开 AI 设置调整轮数")
                                    .clicked()
                                {
                                    action =
                                        Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                                }
                                if ui
                                    .button("继续执行")
                                    .small()
                                    .primary()
                                    .aria_label("继续执行")
                                    .clicked()
                                {
                                    action = Some(AiSidebarAction::ContinueAfterLimit);
                                }
                            });
                    });
            }

            // 4.1) Live infinite-retry backoff notice (clearly reports the error + countdown + immediate retry)
            if let Some(rn) = retry_notice {
                let now_inst = std::time::Instant::now();
                let rem_secs = rn
                    .retry_at
                    .checked_duration_since(now_inst)
                    .map(|d| d.as_secs().saturating_add(u64::from(d.subsec_millis() > 0)))
                    .unwrap_or(0);
                if rem_secs > 0 {
                    ui.request_repaint_after(Duration::from_millis(250));
                }
                let wait_label = if rem_secs == 0 {
                    "正在重试…".to_owned()
                } else if rem_secs >= 60 {
                    let mins = rem_secs / 60;
                    let secs = rem_secs % 60;
                    if secs == 0 {
                        format!("{mins}m 后重试")
                    } else {
                        format!("{mins}m {secs}s 后重试")
                    }
                } else {
                    format!("{rem_secs}s 后重试")
                };
                let warn_bg = t.warning.alpha(if is_dark { 0.14 } else { 0.08 });
                let warn_border = t.warning.alpha(if is_dark { 0.34 } else { 0.24 });
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(if is_main_tab { 24 } else { 12 })
                    .pb(6)
                    .when(is_main_tab, |c| c.items_center())
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |c| c.max_w(main_col_max_w))
                            .px(10)
                            .py(7)
                            .gap(4)
                            .rounded(8)
                            .bg(warn_bg)
                            .border(1, warn_border)
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .gap(6)
                                    .items_center()
                                    .justify_between()
                                    .children(|ui| {
                                        ui.row()
                                            .gap(6)
                                            .items_center()
                                            .min_w(0)
                                            .w_fill()
                                            .children(|ui| {
                                                ui.spinner();
                                                ui.text(format_args!(
                                                    "第 {} 次自动重试 · {wait_label}",
                                                    rn.attempt
                                                ))
                                                .text_size(11.5)
                                                .font_medium()
                                                .tabular_nums(true)
                                                .text_color(t.warning)
                                                .truncate();
                                            });
                                        if rem_secs > 0
                                            && ui
                                                .button("立即重试")
                                                .icon(IconName::Refresh)
                                                .small()
                                                .ghost()
                                                .aria_label("跳过倒计时立即重试")
                                                .clicked()
                                        {
                                            action = Some(AiSidebarAction::RetryNow);
                                        }
                                    });
                                ui.text(format_args!("{}", rn.error))
                                    .text_size(11.5)
                                    .text_color(t.muted_foreground)
                                    .w_fill();
                            });
                    });
            }

            // 4.2) Live tool-call-style context compaction animation (quiet muted row, non-dismissible)
            if compacting {
                let pulse = if t.motion > 0.0 {
                    let phase = (ui.elapsed().as_secs_f32() * 3.0).sin() * 0.5 + 0.5;
                    ui.request_repaint_after(Duration::from_millis(48));
                    0.55 + phase * 0.45
                } else {
                    1.0
                };
                let elapsed_s = compacting_started_at.map(|st| st.elapsed().as_secs_f32());
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .px(if is_main_tab { 24 } else { 12 })
                    .pb(6)
                    .when(is_main_tab, |c| c.items_center())
                    .children(|ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |r| r.max_w(main_col_max_w))
                            .px(4)
                            .py(3)
                            .gap(7)
                            .items_center()
                            .children(|ui| {
                                ui.spinner();
                                ui.icon(IconName::History)
                                    .size(12)
                                    .text_color(t.muted_foreground.alpha(pulse));
                                if compacting_tokens_before > 0 {
                                    let tok_s = format_compact_tokens(compacting_tokens_before);
                                    if let Some(secs) = elapsed_s {
                                        ui.text(format_args!(
                                            "正在压缩上下文 · 整理 {tok_s} tokens（{compacting_msg_count} 条消息）… {secs:.1}s"
                                        ))
                                        .text_size(11.5)
                                        .tabular_nums(true)
                                        .text_color(t.muted_foreground.alpha(pulse))
                                        .w_fill()
                                        .truncate();
                                    } else {
                                        ui.text(format_args!(
                                            "正在压缩上下文 · 整理 {tok_s} tokens（{compacting_msg_count} 条消息）…"
                                        ))
                                        .text_size(11.5)
                                        .tabular_nums(true)
                                        .text_color(t.muted_foreground.alpha(pulse))
                                        .w_fill()
                                        .truncate();
                                    }
                                } else {
                                    ui.text("正在压缩上下文…")
                                        .text_size(11.5)
                                        .text_color(t.muted_foreground.alpha(pulse))
                                        .w_fill()
                                        .truncate();
                                }
                            });
                    });
            }

            // 4.5) Pending Steer / Follow-up Queue strip (auto-sends when current reply finishes)
            if !queued_prompts.is_empty() {
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .when(is_main_tab, |c| c.px(14).items_center())
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |c| c.max_w(main_col_max_w))
                            .children(|ui| {
                                show_queued_prompts_strip(
                                    ui,
                                    queued_prompts,
                                    sending,
                                    is_dark,
                                    &mut action,
                                );
                            });
                    });
            }

            // 5) Unified seamless floating Composer dock (unframed multiline input + sleek bottom bar)
            let surface_focus_key = ("ai_surface_input_focused", is_main_tab);
            let prev_surface_focused = ui.local(surface_focus_key, || false);
            let was_focused = if dual_ai_surfaces {
                prev_surface_focused
            } else {
                prev_surface_focused || *ai_input_focused
            };
            let focus_t = ui.animate_with(
                ("ai_composer_focus_t", is_main_tab),
                if was_focused { 1.0 } else { 0.0 },
                Motion::new(0.16).ease_out(),
            );
            let composer_border = t.border_strong.mix(
                t.accent,
                focus_t * if is_dark { 0.72 } else { 0.60 },
            );
            let mod_key = if cfg!(target_os = "macos") {
                "⌘"
            } else {
                "Ctrl+"
            };

            // Track `@` file-mention picker state (keyboard highlight + Escape dismissal).
            let mention_state_key = ("ai_mention_popup_state", is_main_tab);
            let mut mention_selected: usize = 0;
            let mut mention_dismissed = false;
            ui.local_mut(
                mention_state_key,
                MentionPopupState::default,
                |st| {
                    match mention_active_info.as_ref() {
                        Some((_, q)) => {
                            if st.dismissed_input.as_deref() == Some(ai_input.as_str()) {
                                mention_dismissed = true;
                            } else {
                                st.dismissed_input = None;
                                if st.last_query != *q {
                                    st.last_query.clone_from(q);
                                    st.selected = 0;
                                }
                                if !mention_candidates.is_empty() {
                                    st.selected = st.selected.min(mention_candidates.len() - 1);
                                } else {
                                    st.selected = 0;
                                }
                            }
                        }
                        None => {
                            st.dismissed_input = None;
                            st.last_query.clear();
                            st.selected = 0;
                        }
                    }
                    mention_selected = st.selected;
                },
            );
            let mut mention_popup_open =
                mention_active_info.is_some() && !mention_dismissed && has_workspace && !compacting;
            let mut mention_consumed_key = false;
            let mut mention_insert_now: Option<(usize, String)> = None;

            // Track `/` slash-command & skill picker state (`/` or `/skill:...` completion).
            let slash_state_key = ("ai_slash_popup_state", is_main_tab);
            let slash_active_info = if has_workspace && !mention_popup_open {
                active_slash_query(ai_input).map(|(idx, q)| (idx, q.to_owned()))
            } else {
                None
            };
            let mut slash_force_open = ui.local(slash_state_key, SlashPopupState::default).force_open;
            if mention_popup_open || !has_workspace || compacting {
                slash_force_open = false;
            }
            let slash_query_str = slash_active_info
                .as_ref()
                .map(|(_, q)| q.as_str())
                .unwrap_or("");
            let slash_candidates: Arc<Vec<SlashCandidate>> =
                if slash_active_info.is_some() || slash_force_open {
                    get_or_collect_slash_candidates_cached(
                        ui,
                        is_main_tab,
                        loaded_skills,
                        slash_query_str,
                        10,
                    )
                } else {
                    Arc::new(Vec::new())
                };
            let mut slash_selected: usize = 0;
            let mut slash_dismissed = false;
            ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                if mention_popup_open || !has_workspace || compacting {
                    st.force_open = false;
                }
                if slash_active_info.is_some() || st.force_open {
                    if !st.force_open
                        && st.dismissed_input.as_deref() == Some(ai_input.as_str())
                    {
                        slash_dismissed = true;
                    } else {
                        st.dismissed_input = None;
                        if st.last_query != slash_query_str {
                            st.last_query = slash_query_str.to_owned();
                            st.selected = 0;
                        }
                        if !slash_candidates.is_empty() {
                            st.selected = st.selected.min(slash_candidates.len() - 1);
                        } else {
                            st.selected = 0;
                        }
                    }
                } else {
                    st.dismissed_input = None;
                    st.last_query.clear();
                    st.selected = 0;
                }
                slash_selected = st.selected;
            });
            let slash_has_trigger = slash_force_open
                || (slash_active_info.is_some()
                    && (slash_query_str.is_empty()
                        || slash_query_str.to_ascii_lowercase().starts_with("skill:")
                        || !slash_candidates.is_empty()));
            let mut slash_popup_open = slash_has_trigger
                && !slash_dismissed
                && !mention_popup_open
                && has_workspace
                && !compacting;
            let mut slash_insert_now: Option<(Option<usize>, String, bool)> = None;

            if mention_popup_open && was_focused && ui.input().preedit.is_empty() {
                if !mention_candidates.is_empty() && ui.take_key(cpui::Key::Down) {
                    let next = (mention_selected + 1) % mention_candidates.len();
                    mention_selected = next;
                    ui.local_mut(mention_state_key, MentionPopupState::default, |st| {
                        st.selected = next;
                    });
                    mention_consumed_key = true;
                } else if !mention_candidates.is_empty() && ui.take_key(cpui::Key::Up) {
                    let prev = (mention_selected + mention_candidates.len() - 1)
                        % mention_candidates.len();
                    mention_selected = prev;
                    ui.local_mut(mention_state_key, MentionPopupState::default, |st| {
                        st.selected = prev;
                    });
                    mention_consumed_key = true;
                } else if !mention_candidates.is_empty()
                    && (ui.take_key(cpui::Key::Tab)
                        || (!ui.input().shift
                            && !ui.input().command
                            && ui.take_key(cpui::Key::Enter)))
                {
                    if let Some((at_idx, _)) = mention_active_info.as_ref()
                        && let Some(cand) = mention_candidates.get(mention_selected)
                    {
                        mention_insert_now = Some((*at_idx, cand.insert_path.clone()));
                    }
                    mention_consumed_key = true;
                } else if ui.take_key(cpui::Key::Escape) {
                    let snap = ai_input.clone();
                    ui.local_mut(mention_state_key, MentionPopupState::default, |st| {
                        st.dismissed_input = Some(snap);
                    });
                    mention_popup_open = false;
                    mention_consumed_key = true;
                }
            } else if slash_popup_open && was_focused && ui.input().preedit.is_empty() {
                if !slash_candidates.is_empty() && ui.take_key(cpui::Key::Down) {
                    let next = (slash_selected + 1) % slash_candidates.len();
                    slash_selected = next;
                    ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                        st.selected = next;
                    });
                    mention_consumed_key = true;
                } else if !slash_candidates.is_empty() && ui.take_key(cpui::Key::Up) {
                    let prev = (slash_selected + slash_candidates.len() - 1)
                        % slash_candidates.len();
                    slash_selected = prev;
                    ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                        st.selected = prev;
                    });
                    mention_consumed_key = true;
                } else if !slash_candidates.is_empty()
                    && (ui.take_key(cpui::Key::Tab)
                        || (!ui.input().shift
                            && !ui.input().command
                            && ui.take_key(cpui::Key::Enter)))
                {
                    if let Some(cand) = slash_candidates.get(slash_selected) {
                        let replace_idx = slash_active_info.as_ref().map(|(idx, _)| *idx);
                        slash_insert_now =
                            Some((replace_idx, cand.insert_text.clone(), cand.is_skill));
                    }
                    mention_consumed_key = true;
                } else if ui.take_key(cpui::Key::Escape) {
                    let snap = ai_input.clone();
                    ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                        st.dismissed_input = Some(snap);
                        st.force_open = false;
                    });
                    slash_popup_open = false;
                    mention_consumed_key = true;
                }
            }

            ui.column()
                .w_fill()
                .min_w(0)
                .px(if is_main_tab { 24 } else { 10 })
                .pt(if is_main_tab { 6 } else { 4 })
                .pb(if is_main_tab { 16 } else { 10 })
                .gap(6)
                .when(is_main_tab, |c| c.items_center())
                .children(|ui| {
                if mention_popup_open
                    && let Some((at_idx, ref query_str)) = mention_active_info
                {
                    ui.key("ai_mention_popup", |ui| {
                    ui.column()
                        .w_fill()
                        .min_w(0)
                        .when(is_main_tab, |c| c.max_w(main_col_max_w))
                        .p(5)
                        .gap(1)
                        .rounded(10)
                        .bg(t.background)
                        .border(1, border)
                        .shadow(4.0, 1.5, shadow)
                        .children(|ui| {
                            let popup_avail_w = ui.available_width();
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .px(6)
                                .py(3)
                                .gap(6)
                                .items_center()
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .overflow_hidden()
                                        .gap(6)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text("引用文件或目录")
                                                .text_size(10.5)
                                                .muted()
                                                .truncate();
                                            if !query_str.is_empty() {
                                                ui.text(format_args!("@{query_str}"))
                                                    .text_size(10.5)
                                                    .mono()
                                                    .text_color(t.accent)
                                                    .truncate();
                                            }
                                        });
                                    if popup_avail_w >= 340.0 {
                                        ui.text("↑↓ · Tab/Enter · Esc")
                                            .text_size(10.0)
                                            .muted();
                                    }
                                });
                            if mention_candidates.is_empty() {
                                ui.row().w_fill().px(8).py(6).children(|ui| {
                                    ui.text("未找到匹配的文件或目录")
                                        .text_size(11.5)
                                        .muted();
                                });
                            } else {
                                let sel_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.12 });
                                for (idx, cand) in mention_candidates.iter().enumerate() {
                                    let is_sel = idx == mention_selected;
                                    let icon = if cand.is_dir {
                                        mention_folder_icon(&cand.insert_path)
                                    } else {
                                        icon_for_file(
                                            &cand.full_path,
                                            ws_history_db,
                                        )
                                    };
                                    ui.key(("ai_mention_row", &cand.insert_path), |ui| {
                                        let mut hit_clicked = false;
                                        ui.stack()
                                            .w_fill()
                                            .min_w(0)
                                            .overflow_hidden()
                                            .h(26)
                                            .rounded(6)
                                            .when(is_sel, |r| r.bg(sel_bg))
                                            .when(!is_sel, |r| r.hover(|s| s.bg(t.muted)))
                                            .children(|ui| {
                                                ui.row()
                                                    .w_fill()
                                                    .h_fill()
                                                    .min_w(0)
                                                    .overflow_hidden()
                                                    .px(7)
                                                    .gap(6)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.icon(icon)
                                                            .size(13)
                                                            .text_color(if is_sel {
                                                                t.accent
                                                            } else {
                                                                t.muted_foreground
                                                            });
                                                        ui.row()
                                                            .max_w(160)
                                                            .min_w(0)
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                ui.text(cand.file_name.as_str())
                                                                    .text_size(12.0)
                                                                    .when(is_sel, |txt| {
                                                                        txt.text_color(t.accent)
                                                                    })
                                                                    .truncate();
                                                            });
                                                        if !cand.dir_label.is_empty() {
                                                            ui.text(cand.dir_label.as_str())
                                                                .text_size(10.5)
                                                                .mono()
                                                                .muted()
                                                                .w_fill()
                                                                .truncate();
                                                        } else {
                                                            ui.spacer();
                                                        }
                                                        if cand.is_dir {
                                                            ui.row()
                                                                .px(5)
                                                                .py(1)
                                                                .rounded(4)
                                                                .bg(t.muted)
                                                                .children(|ui| {
                                                                    ui.text("目录")
                                                                        .text_size(9.5)
                                                                        .muted();
                                                                });
                                                        }
                                                        if cand.is_global {
                                                            ui.row()
                                                                .px(5)
                                                                .py(1)
                                                                .rounded(4)
                                                                .bg(t.muted)
                                                                .children(|ui| {
                                                                    ui.text("全局")
                                                                        .text_size(9.5)
                                                                        .muted();
                                                                });
                                                        }
                                                    });
                                                let hit = ui
                                                    .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                                                    .aria_role(cpui::accesskit::Role::Button)
                                                    .aria_label(format_args!(
                                                        "引用{} {}",
                                                        if cand.is_dir { "目录" } else { "文件" },
                                                        cand.insert_path
                                                    ))
                                                    .paint(|_| {});
                                                if hit.clicked() {
                                                    hit_clicked = true;
                                                }
                                            });
                                        if hit_clicked {
                                            mention_insert_now =
                                                Some((at_idx, cand.insert_path.clone()));
                                        }
                                    });
                                }
                            }
                        });
                    });
                }

                if slash_popup_open {
                    ui.key("ai_slash_popup", |ui| {
                        ui.column()
                            .w_fill()
                            .min_w(0)
                            .when(is_main_tab, |c| c.max_w(main_col_max_w))
                            .p(5)
                            .gap(1)
                            .rounded(10)
                            .bg(t.background)
                            .border(1, border)
                            .shadow(4.0, 1.5, shadow)
                            .children(|ui| {
                                let slash_popup_avail_w = ui.available_width();
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .overflow_hidden()
                                    .px(6)
                                    .py(3)
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .overflow_hidden()
                                            .gap(6)
                                            .items_center()
                                            .children(|ui| {
                                                ui.text("调用技能与斜杠命令")
                                                    .text_size(10.5)
                                                    .muted()
                                                    .truncate();
                                                if !slash_query_str.is_empty() {
                                                    ui.text(format_args!("/{slash_query_str}"))
                                                        .text_size(10.5)
                                                        .mono()
                                                        .text_color(t.accent)
                                                        .truncate();
                                                }
                                            });
                                        if slash_popup_avail_w >= 340.0 {
                                            ui.text("↑↓ · Tab/Enter · Esc")
                                                .text_size(10.0)
                                                .muted();
                                        }
                                    });
                                if slash_candidates.is_empty() {
                                    ui.row().w_fill().px(8).py(6).children(|ui| {
                                        ui.text("未找到匹配的技能或命令")
                                            .text_size(11.5)
                                            .muted();
                                    });
                                } else {
                                    let sel_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.12 });
                                    for (idx, cand) in slash_candidates.iter().enumerate() {
                                        let is_sel = idx == slash_selected;
                                        let icon = if cand.is_skill {
                                            IconName::Sparkle
                                        } else {
                                            IconName::Refresh
                                        };
                                        ui.key(("ai_slash_row", &cand.insert_text), |ui| {
                                            let mut hit_clicked = false;
                                            ui.stack()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .h(28)
                                                .rounded(6)
                                                .when(is_sel, |r| r.bg(sel_bg))
                                                .when(!is_sel, |r| r.hover(|s| s.bg(t.muted)))
                                                .children(|ui| {
                                                    ui.row()
                                                        .w_fill()
                                                        .h_fill()
                                                        .min_w(0)
                                                        .overflow_hidden()
                                                        .px(7)
                                                        .gap(6)
                                                        .items_center()
                                                        .children(|ui| {
                                                            ui.icon(icon)
                                                                .size(13)
                                                                .text_color(if is_sel {
                                                                    t.accent
                                                                } else {
                                                                    t.muted_foreground
                                                                });
                                                            ui.row()
                                                                .max_w(160)
                                                                .min_w(0)
                                                                .overflow_hidden()
                                                                .children(|ui| {
                                                                    ui.text(
                                                                        cand.display_cmd.as_str(),
                                                                    )
                                                                    .text_size(12.0)
                                                                    .mono()
                                                                    .when(is_sel, |txt| {
                                                                        txt.text_color(t.accent)
                                                                    })
                                                                    .truncate();
                                                                });
                                                            if !cand.description.is_empty() {
                                                                ui.text(cand.description.as_str())
                                                                    .text_size(10.5)
                                                                    .muted()
                                                                    .w_fill()
                                                                    .truncate();
                                                            } else {
                                                                ui.spacer();
                                                            }
                                                            ui.row()
                                                                .px(5)
                                                                .py(1)
                                                                .rounded(4)
                                                                .bg(t.muted)
                                                                .children(|ui| {
                                                                    ui.text(cand.badge)
                                                                        .text_size(9.5)
                                                                        .muted();
                                                                });
                                                        });
                                                    let hit = ui
                                                        .canvas(
                                                            cpui::Sizing::FILL,
                                                            cpui::Sizing::FILL,
                                                        )
                                                        .aria_role(cpui::accesskit::Role::Button)
                                                        .aria_label(format_args!(
                                                            "插入{} {}",
                                                            if cand.is_skill { "技能" } else { "命令" },
                                                            cand.insert_text
                                                        ))
                                                        .paint(|_| {});
                                                    if hit.clicked() {
                                                        hit_clicked = true;
                                                    }
                                                });
                                            if hit_clicked {
                                                let replace_idx =
                                                    slash_active_info.as_ref().map(|(i, _)| *i);
                                                slash_insert_now = Some((
                                                    replace_idx,
                                                    cand.insert_text.clone(),
                                                    cand.is_skill,
                                                ));
                                            }
                                        });
                                    }
                                }
                            });
                    });
                }

                // Stable `ui.key` keeps the composer and its `text_input` widget ID invariant
                // when the `@` mention popup or attachment chips appear/disappear (preventing
                // immediate-mode positional ID shifts from dropping keyboard focus!).
                ui.key("ai_composer_card", |ui| {
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .when(is_main_tab, |c| {
                        c.max_w(main_col_max_w).shadow(2.0, 0.5, shadow)
                    })
                    .px(if is_main_tab { 14 } else { 11 })
                    .pt(if is_main_tab { 11 } else { 9 })
                    .pb(if is_main_tab { 8 } else { 7 })
                    .gap(if is_main_tab { 8 } else { 6 })
                    .rounded(if is_main_tab { 14 } else { 12 })
                    .bg(composer_bg)
                    .border(1, composer_border)
                    .children(|ui| {
                        // Attached HTTP flow / Repeater context chip
                        if let Some(ctx_label) = attached_label {
                            ui.key("ai_attached_ctx_chip", |ui| {
                            ui.row()
                                .w_fill()
                                .px(7)
                                .py(3)
                                .gap(5)
                                .rounded(6)
                                .bg(t.accent.alpha(if is_dark { 0.18 } else { 0.09 }))
                                .items_center()
                                .children(|ui| {
                                    ui.icon(IconName::Zap).size(12).text_color(t.accent);
                                    ui.text(format_args!("{ctx_label}"))
                                        .text_size(11.0)
                                        .mono()
                                        .w_fill()
                                        .truncate();
                                    if ui
                                        .button("移除上下文")
                                        .icon(IconName::Close)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("移除流量上下文")
                                        .tooltip("移除附带的流量上下文")
                                        .clicked()
                                    {
                                        action = Some(AiSidebarAction::RemoveContext);
                                    }
                                });
                            });
                        }

                        // Live recognition chips for ALL `/skill:<name>` invocations (single-line
                        // or multi-line, supporting multiple skills simultaneously)
                        let skill_tokens: Vec<(usize, usize, String, bool)> =
                            if contains_ignore_ascii_case(ai_input, "/skill:") {
                                detect_skill_tokens(ai_input)
                                    .into_iter()
                                    .map(|(s, e, name, trail)| (s, e, name.to_owned(), trail))
                                    .collect()
                            } else {
                                Vec::new()
                            };
                        let mut remove_skill_range: Option<(usize, usize)> = None;
                        let visible_skill_chips: Vec<_> = if skill_tokens.is_empty() {
                            Vec::new()
                        } else {
                            skill_tokens
                                .iter()
                                .filter_map(|(start, end, raw_skill_name, has_trailing)| {
                                    let matched = loaded_skills
                                        .iter()
                                        .find(|s| s.name.eq_ignore_ascii_case(raw_skill_name));
                                    if let Some(skill) = matched {
                                        Some((*start, *end, raw_skill_name.as_str(), Some(skill)))
                                    } else if *has_trailing {
                                        Some((*start, *end, raw_skill_name.as_str(), None))
                                    } else {
                                        None
                                    }
                                })
                                .collect()
                        };
                        if !visible_skill_chips.is_empty() {
                            let single_chip = visible_skill_chips.len() == 1;
                            ui.key("ai_active_skill_chips", |ui| {
                                ui.flow()
                                    .w_fill()
                                    .gap_x(5)
                                    .gap_y(4)
                                    .children(|ui| {
                                        for (start, end, raw_skill_name, matched_skill) in
                                            &visible_skill_chips
                                        {
                                            if let Some(skill) = matched_skill {
                                                let scope_lbl = match skill.source {
                                                    floatsuite_core::agent_resources::SkillSource::User => "全局技能",
                                                    floatsuite_core::agent_resources::SkillSource::Project => {
                                                        "工作区技能"
                                                    }
                                                };
                                                let tooltip_text = if skill.description.is_empty() {
                                                    format!(
                                                        "移除 /skill:{}（{} · {}）",
                                                        skill.name,
                                                        scope_lbl,
                                                        skill.file_path.display()
                                                    )
                                                } else {
                                                    format!(
                                                        "{} — {}（{}）",
                                                        skill.name, skill.description, scope_lbl
                                                    )
                                                };
                                                ui.key(
                                                    ("ai_active_skill_chip", skill.name.as_str()),
                                                    |ui| {
                                                        ui.row()
                                                            .when(single_chip, |r| r.w_fill())
                                                            .px(7)
                                                            .py(3)
                                                            .gap(5)
                                                            .rounded(6)
                                                            .bg(t.accent.alpha(if is_dark {
                                                                0.18
                                                            } else {
                                                                0.09
                                                            }))
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.icon(IconName::Sparkle)
                                                                    .size(12)
                                                                    .text_color(t.accent);
                                                                ui.text(format_args!(
                                                                    "技能 · {}",
                                                                    skill.name
                                                                ))
                                                                .text_size(11.0)
                                                                .mono()
                                                                .text_color(t.accent);
                                                                if single_chip
                                                                    && !skill.description.is_empty()
                                                                {
                                                                    ui.text(
                                                                        skill.description.as_str(),
                                                                    )
                                                                    .text_size(10.5)
                                                                    .muted()
                                                                    .w_fill()
                                                                    .truncate();
                                                                } else if single_chip {
                                                                    ui.spacer();
                                                                }
                                                                ui.text(scope_lbl)
                                                                    .text_size(10.0)
                                                                    .muted();
                                                                if ui
                                                                    .button("移除技能")
                                                                    .icon(IconName::Close)
                                                                    .icon_only()
                                                                    .small()
                                                                    .ghost()
                                                                    .aria_label(format_args!(
                                                                        "移除技能 {}",
                                                                        skill.name
                                                                    ))
                                                                    .tooltip(tooltip_text.as_str())
                                                                    .clicked()
                                                                {
                                                                    remove_skill_range =
                                                                        Some((*start, *end));
                                                                }
                                                            });
                                                    },
                                                );
                                            } else {
                                                ui.key(
                                                    ("ai_unknown_skill_chip", *raw_skill_name),
                                                    |ui| {
                                                        ui.row()
                                                            .when(single_chip, |r| r.w_fill())
                                                            .px(7)
                                                            .py(3)
                                                            .gap(5)
                                                            .rounded(6)
                                                            .bg(t.warning.alpha(if is_dark {
                                                                0.20
                                                            } else {
                                                                0.12
                                                            }))
                                                            .items_center()
                                                            .children(|ui| {
                                                                ui.icon(IconName::Info)
                                                                    .size(12)
                                                                    .text_color(t.warning);
                                                                ui.text(format_args!(
                                                                    "未找到技能 · {raw_skill_name}"
                                                                ))
                                                                .text_size(11.0)
                                                                .text_color(t.warning)
                                                                .when(single_chip, |txt| {
                                                                    txt.w_fill().truncate()
                                                                });
                                                                if ui
                                                                    .button("移除无效技能")
                                                                    .icon(IconName::Close)
                                                                    .icon_only()
                                                                    .small()
                                                                    .ghost()
                                                                    .aria_label(format_args!(
                                                                        "移除技能 {raw_skill_name}"
                                                                    ))
                                                                    .tooltip(format_args!(
                                                                        "移除无效技能 /skill:{raw_skill_name}"
                                                                    ))
                                                                    .clicked()
                                                                {
                                                                    remove_skill_range =
                                                                        Some((*start, *end));
                                                                }
                                                            });
                                                    },
                                                );
                                            }
                                        }
                                    });
                            });
                        }
                        if let Some((start, end)) = remove_skill_range {
                            strip_skill_token_range(ai_input, start, end);
                            *ai_focus_input = true;
                        }

                        // Attached `@file` / `@folder` chips (stored cleanly in `ai.attached_mentions`
                        // without duplicating raw `@path` text inside the composer input, plus any
                        // manually typed inline `@path` tokens).
                        let inline_mentions: Vec<String> = if has_workspace && ai_input.contains('@')
                        {
                            let prefix = match mention_active_info.as_ref() {
                                Some((at_idx, _)) if mention_popup_open => &ai_input[..*at_idx],
                                _ => ai_input.as_str(),
                            };
                            let mut extra = Vec::new();
                            for m in crate::ai_tools::extract_file_mentions(prefix) {
                                if !ai_attached_mentions.iter().any(|e| e == &m)
                                    && !extra.iter().any(|e| e == &m)
                                {
                                    extra.push(m);
                                }
                            }
                            extra
                        } else {
                            Vec::new()
                        };
                        let mut remove_mention_path: Option<String> = None;
                        if !ai_attached_mentions.is_empty() || !inline_mentions.is_empty() {
                            ui.key("ai_mention_chips", |ui| {
                                ui.flow()
                                    .w_fill()
                                    .gap_x(5)
                                    .gap_y(4)
                                    .children(|ui| {
                                        for mpath in ai_attached_mentions
                                            .iter()
                                            .chain(inline_mentions.iter())
                                        {
                                            let is_dir_mention = mpath.ends_with('/');
                                            let trimmed_m = mpath.trim_end_matches('/');
                                            let short_name = if is_dir_mention {
                                                format!(
                                                    "{}/",
                                                    trimmed_m
                                                        .rsplit('/')
                                                        .next()
                                                        .unwrap_or(trimmed_m)
                                                )
                                            } else {
                                                trimmed_m
                                                    .rsplit('/')
                                                    .next()
                                                    .unwrap_or(trimmed_m)
                                                    .to_owned()
                                            };
                                            let icon = if is_dir_mention {
                                                mention_folder_icon(mpath)
                                            } else {
                                                icon_for_file(
                                                    FsPath::new(mpath),
                                                    ws_history_db,
                                                )
                                            };
                                            ui.key(("ai_mchip", mpath.as_str()), |ui| {
                                                ui.row()
                                                    .px(6)
                                                    .py(2)
                                                    .gap(4)
                                                    .rounded(6)
                                                    .bg(t.accent.alpha(if is_dark {
                                                        0.18
                                                    } else {
                                                        0.10
                                                    }))
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.icon(icon)
                                                            .size(11.5)
                                                            .text_color(t.accent);
                                                        ui.text(short_name.as_str())
                                                            .text_size(11.0)
                                                            .mono()
                                                            .text_color(t.accent);
                                                        if ui
                                                            .button("移除引用")
                                                            .icon(IconName::Close)
                                                            .icon_only()
                                                            .small()
                                                            .ghost()
                                                            .aria_label(format_args!(
                                                                "移除引用文件 {mpath}"
                                                            ))
                                                            .tooltip(format_args!(
                                                                "移除引用 {mpath}"
                                                            ))
                                                            .clicked()
                                                        {
                                                            remove_mention_path =
                                                                Some(mpath.clone());
                                                        }
                                                    });
                                            });
                                        }
                                    });
                            });
                        }
                        if let Some(rm) = remove_mention_path {
                            ai_attached_mentions.retain(|p| p != &rm);
                            remove_file_mention_from_input(ai_input, &rm);
                            *ai_focus_input = true;
                        }

                        // Pending pasted / uploaded image thumbnail strip
                        if !pending_images.is_empty() {
                            ui.key("ai_pending_images_strip", |ui| {
                            ui.column().w_fill().gap(4).children(|ui| {
                                for chunk in pending_images.chunks(2) {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        for img in chunk {
                                            ui.key(("ai-pend-img", img.id), |ui| {
                                                show_pending_image_chip(
                                                    ui,
                                                    img,
                                                    is_dark,
                                                    &mut action,
                                                );
                                            });
                                        }
                                    });
                                }
                            });
                            });
                        }

                        // Keyboard handling inside focused composer:
                        // - Idle: Enter sends; Shift+Enter inserts newline.
                        // - Streaming (Option 2):
                        //     * Enter queues follow-up (auto-sends when current reply finishes);
                        //     * Cmd/Ctrl+Enter interrupts immediately and steers with composer
                        //       (or next queued item if composer is empty);
                        //     * Esc stops current generation.
                        // Never intercept Enter during IME preedit composition.
                        if !mention_consumed_key
                            && was_focused
                            && has_workspace
                            && !compacting
                            && ui.input().preedit.is_empty()
                        {
                            let is_mod_enter = ui.input().command && !ui.input().shift;
                            let is_plain_enter = !ui.input().shift && !ui.input().command;
                            if sending
                                && is_mod_enter
                                && (input_ready || !queued_prompts.is_empty())
                                && ui.take_key(cpui::Key::Enter)
                            {
                                action = Some(AiSidebarAction::Steer);
                            } else if !sending
                                && (is_plain_enter || is_mod_enter)
                                && input_ready
                                && ui.take_key(cpui::Key::Enter)
                            {
                                action = Some(AiSidebarAction::Send);
                            } else if sending
                                && is_plain_enter
                                && input_ready
                                && ui.take_key(cpui::Key::Enter)
                            {
                                action = Some(AiSidebarAction::Queue);
                            } else if (is_plain_enter || is_mod_enter)
                                && !input_ready
                                && ui.take_key(cpui::Key::Enter)
                            {
                                // Swallow bare Enter on an empty composer so it never fills
                                // the input with blank newlines (Shift+Enter still inserts `\n`).
                            } else if sending && ui.take_key(cpui::Key::Escape) {
                                action = Some(AiSidebarAction::Stop);
                            }
                        }

                        let mut move_caret_to_end = false;
                        if let Some((at_idx, insert_path)) = mention_insert_now.take()
                            && at_idx <= ai_input.len()
                            && ai_input.is_char_boundary(at_idx)
                        {
                            // Remove the temporary `@query` token from the input text and attach
                            // it cleanly as a top-bar chip (no redundant `@path` left in textarea).
                            ai_input.truncate(at_idx);
                            if !ai_attached_mentions.iter().any(|p| p == &insert_path)
                                && ai_attached_mentions.len() < 8
                            {
                                ai_attached_mentions.push(insert_path);
                            }
                            *ai_focus_input = true;
                            move_caret_to_end = true;
                            ui.local_mut(mention_state_key, MentionPopupState::default, |st| {
                                st.dismissed_input = None;
                                st.last_query.clear();
                                st.selected = 0;
                            });
                        }

                        if let Some((replace_idx, insert_text, is_skill)) = slash_insert_now.take()
                        {
                            if let Some(slash_idx) = replace_idx
                                && slash_idx <= ai_input.len()
                                && ai_input.is_char_boundary(slash_idx)
                            {
                                ai_input.truncate(slash_idx);
                                ai_input.push_str(&insert_text);
                                if is_skill {
                                    ai_input.push(' ');
                                }
                            } else if is_skill {
                                append_skill_token_dedup(ai_input, &insert_text);
                            } else {
                                *ai_input = insert_text;
                            }
                            *ai_focus_input = true;
                            move_caret_to_end = true;
                            let dismiss_after = (!is_skill).then(|| ai_input.clone());
                            ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                                st.force_open = false;
                                st.dismissed_input = dismiss_after;
                                st.last_query.clear();
                                st.selected = 0;
                            });
                        }

                        let placeholder = if sending {
                            format!(
                                "继续输入…（@ 引用文件，/ 调用技能，Enter 排队，{mod_key}Enter 立即打断，{mod_key}V 贴图）"
                            )
                        } else {
                            format!(
                                "问点什么…（@ 引用文件，/ 调用技能，Enter 发送，Shift+Enter 换行，{mod_key}V 贴图）"
                            )
                        };

                        let input_resp = ui.key("ai_composer_input", |ui| {
                            ui.text_input(ai_input)
                                .unframed()
                                .placeholder(placeholder.as_str())
                                .multiline(if is_main_tab { 3 } else { 4 })
                                .max_rows(if is_main_tab { 10 } else { 9 })
                                .w_fill()
                                .aria_label("AI 输入框")
                                .response()
                        });

                        if move_caret_to_end {
                            let end = ai_input.len();
                            ui.select_text(&input_resp, end..end);
                        }

                        if has_workspace
                            && input_resp.pasted()
                            && let Some(img) = clipboard.read_image(ui)
                        {
                            action = Some(AiSidebarAction::PasteImage(img));
                        }

                        if *ai_focus_input {
                            ui.focus(&input_resp);
                            *ai_focus_input = false;
                        }
                        let this_focused = input_resp.focused();
                        ui.local_mut(surface_focus_key, || false, |slot| *slot = this_focused);
                        // MainTab renders before Sidebar in `views/mod.rs`; OR across surfaces so
                        // dual open surfaces never clobber each other's focus state.
                        if !dual_ai_surfaces || is_main_tab {
                            *ai_input_focused = this_focused;
                        } else {
                            *ai_input_focused |= this_focused;
                        }

                        // Sleek composer bottom bar: dynamically measures real pill/icon widths so
                        // Send/Stop buttons are never clipped at any panel width (280px..1200px).
                        let bar_avail_w = ui.available_width();
                        let active_profile_display = custom_model_profiles
                            .iter()
                            .find(|p| p.id.trim().eq_ignore_ascii_case(model.trim()))
                            .map(|p| p.display_name())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(model);
                        let tier_text = reasoning_label(reasoning_effort);
                        let perm_label = permission_mode.label();
                        let stat_text = if let Some(limit) = ctx_usage.limit_tokens {
                            format!(
                                "{}/{}",
                                format_compact_tokens(ctx_usage.total_tokens),
                                format_token_count(limit)
                            )
                        } else {
                            format_compact_tokens(ctx_usage.total_tokens)
                        };
                        let multi_send_btns = sending && input_ready && has_workspace;
                        let action_btns_w = if multi_send_btns { 96.0 } else { 32.0 };
                        let stat_text_w = estimate_label_px(&stat_text, 11.5);
                        let token_text_min_row_w = if has_workspace {
                            154.0 + stat_text_w + action_btns_w
                        } else {
                            action_btns_w
                        };
                        let show_token_text = bar_avail_w >= token_text_min_row_w;
                        let right_controls_w = if has_workspace {
                            let ctx_w = if show_token_text {
                                28.0 + stat_text_w
                            } else {
                                26.0
                            };
                            ctx_w + 4.0 * 30.0 + action_btns_w + 28.0
                        } else {
                            action_btns_w + 8.0
                        };
                        let eff_btn_w = 34.0 + estimate_label_px(tier_text, 12.0);
                        let perm_btn_w = 46.0 + estimate_label_px(perm_label, 12.0);
                        let min_model_btn_w = 34.0 + 12.0 * 7.8;
                        let single_row_min_w = if has_workspace {
                            min_model_btn_w + eff_btn_w + perm_btn_w + right_controls_w + 16.0
                        } else {
                            right_controls_w
                        };
                        let split_toolbar_rows = has_workspace && bar_avail_w < single_row_min_w;
                        let model_max_chars = if !split_toolbar_rows {
                            let model_budget = (bar_avail_w
                                - eff_btn_w
                                - perm_btn_w
                                - right_controls_w
                                - 20.0)
                                .max(88.0);
                            ((model_budget - 34.0) / 7.8).floor().clamp(8.0, 42.0) as usize
                        } else if bar_avail_w >= 420.0 {
                            28
                        } else if bar_avail_w >= 320.0 {
                            16
                        } else {
                            10
                        };

                        let render_left_pickers = |ui: &mut Ui<'_>,
                                                       ai_model_filter: &mut String,
                                                       action: &mut Option<AiSidebarAction>,
                                                       model_popover_rendered: &mut bool,
                                                       any_popover_open: &mut bool| {
                            if !has_workspace {
                                return;
                            }
                            let display_name =
                                compact_model_label(active_profile_display, model_max_chars);
                            let model_trig = ui
                                .button(format_args!("{display_name} ▾"))
                                .small()
                                .ghost()
                                .aria_label("AI 模型选择")
                                .tooltip(format_args!(
                                    "切换模型 · 当前: {}",
                                    if model.is_empty() { "未设置" } else { model }
                                ))
                                .response();
                            with_compact_popover(ui, |ui| {
                                ui.popover(&model_trig)
                                    .side(Side::Top)
                                    .align(Align::Start)
                                    .children(|ui| {
                                        *model_popover_rendered = true;
                                        *any_popover_open = true;
                                        ui.with_theme(t, |ui| {
                                            show_model_picker_popover(
                                                ui,
                                                ai_model_filter,
                                                model,
                                                custom_model_profiles,
                                                models,
                                                models_loading,
                                                models_error,
                                                model_info,
                                                model_info_loading,
                                                model_info_error,
                                                model_info_not_found,
                                                action,
                                            );
                                        });
                                    });
                            });

                            let eff_active =
                                !reasoning_effort.is_empty() && reasoning_effort != "none";
                            let eff_trig = ui
                                .row()
                                .rounded(6)
                                .when(eff_active, |r| {
                                    r.bg(t.accent.alpha(if is_dark { 0.20 } else { 0.10 }))
                                })
                                .children(|ui| {
                                    if eff_active {
                                        let mut active_t = ui.theme();
                                        active_t.foreground = t.accent;
                                        ui.with_theme(active_t, |ui| {
                                            ui.button(format_args!("{tier_text} ▾"))
                                                .small()
                                                .ghost()
                                                .aria_label("AI 推理档位")
                                                .tooltip(format_args!(
                                                    "推理档位: {tier_text}（点击切换）"
                                                ))
                                                .response()
                                        })
                                    } else {
                                        ui.button(format_args!("{tier_text} ▾"))
                                            .small()
                                            .ghost()
                                            .aria_label("AI 推理档位")
                                            .tooltip(format_args!(
                                                "推理档位: {tier_text}（点击切换）"
                                            ))
                                            .response()
                                    }
                                });
                            with_compact_popover(ui, |ui| {
                                ui.popover(&eff_trig)
                                    .side(Side::Top)
                                    .align(Align::Start)
                                    .children(|ui| {
                                        *any_popover_open = true;
                                        let levels: Vec<(String, String)> = model_info
                                            .filter(|i| !i.reasoning_options.is_empty())
                                            .map(|i| {
                                                let mut opts =
                                                    vec![(String::new(), "默认".to_owned())];
                                                for lvl in &i.reasoning_options {
                                                    if !lvl.is_empty() {
                                                        opts.push((
                                                            lvl.clone(),
                                                            reasoning_label(lvl).to_owned(),
                                                        ));
                                                    }
                                                }
                                                opts
                                            })
                                            .unwrap_or_else(|| {
                                                vec![
                                                    (String::new(), "默认".to_owned()),
                                                    ("none".to_owned(), "关闭".to_owned()),
                                                    ("minimal".to_owned(), "极低".to_owned()),
                                                    ("low".to_owned(), "低".to_owned()),
                                                    ("medium".to_owned(), "中".to_owned()),
                                                    ("high".to_owned(), "高".to_owned()),
                                                    ("xhigh".to_owned(), "极高".to_owned()),
                                                    ("max".to_owned(), "最高".to_owned()),
                                                ]
                                            });
                                        ui.with_theme(t, |ui| {
                                            ui.column().w(96).gap(1).children(|ui| {
                                                ui.text("推理档位")
                                                    .text_size(10.5)
                                                    .muted()
                                                    .mx(7)
                                                    .my(2);
                                                for (val, label) in &levels {
                                                    let active = reasoning_effort == val.as_str();
                                                    let active_bg = t.accent.alpha(if is_dark {
                                                        0.20
                                                    } else {
                                                        0.10
                                                    });
                                                    let row_resp = ui
                                                        .row()
                                                        .w_fill()
                                                        .h(26)
                                                        .px(7)
                                                        .gap(5)
                                                        .items_center()
                                                        .rounded(6)
                                                        .when(active, |r| r.bg(active_bg))
                                                        .when(!active, |r| {
                                                            r.hover(|s| s.bg(t.muted))
                                                        })
                                                        .children_with_response(|ui| {
                                                            ui.row().w(12).items_center().children(
                                                                |ui| {
                                                                    if active {
                                                                        ui.text("✓")
                                                                            .text_size(11.0)
                                                                            .text_color(t.accent);
                                                                    }
                                                                },
                                                            );
                                                            ui.text(label.as_str())
                                                                .text_size(12.0)
                                                                .when(active, |txt| {
                                                                    txt.text_color(t.accent)
                                                                });
                                                        })
                                                        .1;
                                                    if row_resp.clicked() {
                                                        *action = Some(
                                                            AiSidebarAction::SetReasoning(
                                                                val.clone(),
                                                            ),
                                                        );
                                                        ui.close_popover();
                                                    }
                                                }
                                            });
                                        });
                                    });
                            });

                            // 3-tier AI permission mode selector (`仅可查看` / `工作区内修改` / `完全权限`)
                            let perm_is_full =
                                permission_mode == crate::ai_tools::AiPermissionMode::FullAccess;
                            let perm_is_ro =
                                permission_mode == crate::ai_tools::AiPermissionMode::ReadOnly;
                            let perm_trig = ui
                                .row()
                                .rounded(6)
                                .when(perm_is_full, |r| {
                                    r.bg(t.warning.alpha(if is_dark { 0.22 } else { 0.14 }))
                                })
                                .when(perm_is_ro, |r| {
                                    r.bg(t.accent.alpha(if is_dark { 0.18 } else { 0.10 }))
                                })
                                .children(|ui| {
                                    let show_perm_btn = |ui: &mut Ui<'_>| {
                                        ui.button(format_args!("{perm_label} ▾"))
                                            .icon(IconName::Shield)
                                            .small()
                                            .ghost()
                                            .aria_label("AI 权限模式")
                                            .tooltip(format_args!(
                                                "当前权限：{} — {}",
                                                perm_label,
                                                permission_mode.description()
                                            ))
                                            .response()
                                    };
                                    if perm_is_full {
                                        let mut warn_t = ui.theme();
                                        warn_t.foreground = t.warning;
                                        ui.with_theme(warn_t, show_perm_btn)
                                    } else if perm_is_ro {
                                        let mut acc_t = ui.theme();
                                        acc_t.foreground = t.accent;
                                        ui.with_theme(acc_t, show_perm_btn)
                                    } else {
                                        show_perm_btn(ui)
                                    }
                                });
                            with_compact_popover(ui, |ui| {
                                ui.popover(&perm_trig)
                                    .side(Side::Top)
                                    .align(Align::Start)
                                    .children(|ui| {
                                        *any_popover_open = true;
                                        ui.with_theme(t, |ui| {
                                            ui.column().w(166).gap(1).children(|ui| {
                                                for mode in crate::ai_tools::AiPermissionMode::ALL {
                                                    let active = permission_mode == mode;
                                                    let is_full_opt = mode
                                                        == crate::ai_tools::AiPermissionMode::FullAccess;
                                                    let active_bg = if is_full_opt {
                                                        t.warning.alpha(if is_dark { 0.22 } else { 0.12 })
                                                    } else {
                                                        t.accent.alpha(if is_dark { 0.20 } else { 0.10 })
                                                    };
                                                    let row_resp = ui
                                                        .row()
                                                        .w_fill()
                                                        .h(30)
                                                        .px(8)
                                                        .gap(7)
                                                        .items_center()
                                                        .rounded(6)
                                                        .when(active, |r| r.bg(active_bg))
                                                        .when(!active, |r| {
                                                            r.hover(|s| s.bg(t.muted))
                                                        })
                                                        .children_with_response(|ui| {
                                                            ui.icon(IconName::Shield)
                                                                .size(14)
                                                                .text_color(if is_full_opt {
                                                                    t.warning
                                                                } else if active {
                                                                    t.accent
                                                                } else {
                                                                    t.muted_foreground
                                                                });
                                                            ui.text(mode.label())
                                                                .text_size(12.5)
                                                                .when(is_full_opt && active, |txt| {
                                                                    txt.text_color(t.warning)
                                                                })
                                                                .when(!is_full_opt && active, |txt| {
                                                                    txt.text_color(t.accent)
                                                                });
                                                            ui.spacer();
                                                            if active {
                                                                ui.text("✓")
                                                                    .text_size(12.0)
                                                                    .text_color(if is_full_opt {
                                                                        t.warning
                                                                    } else {
                                                                        t.accent
                                                                    });
                                                            }
                                                        })
                                                        .1;
                                                    if row_resp.clicked() {
                                                        *action = Some(
                                                            AiSidebarAction::SetPermissionMode(mode),
                                                        );
                                                        ui.close_popover();
                                                    }
                                                }
                                            });
                                        });
                                    });
                            });
                        };

                        let mut trigger_at_mention = false;
                        let mut trigger_slash_picker = false;
                        let render_right_controls =
                            |ui: &mut Ui<'_>,
                             action: &mut Option<AiSidebarAction>,
                             confirm_clear: &mut bool,
                             trigger_at_mention: &mut bool,
                             trigger_slash_picker: &mut bool,
                             any_popover_open: &mut bool| {
                                if has_workspace {
                                    // Modern circular context usage ring + optional compact token badge
                                    let denom = ctx_usage.limit_tokens.unwrap_or(128_000).max(1);
                                    let ratio = (ctx_usage.total_tokens as f32 / denom as f32)
                                        .clamp(0.0, 1.0);
                                    let animated_ratio = ui.animate_with(
                                        ("ai_ctx_ring_ratio", is_main_tab),
                                        ratio,
                                        Motion::new(0.28).ease_out(),
                                    );
                                    let ring_color =
                                        if ctx_usage.limit_tokens.is_some() && ratio >= 0.90 {
                                            t.danger
                                        } else if ctx_usage.limit_tokens.is_some() && ratio >= 0.75
                                        {
                                            t.warning
                                        } else {
                                            t.accent
                                        };
                                    let track_color = t.border_strong;
                                    let ctx_trig = ui
                                        .row()
                                        .px(5)
                                        .py(3)
                                        .gap(4)
                                        .rounded(6)
                                        .items_center()
                                        .hover(|s| s.bg(t.muted))
                                        .children_with_response(|ui| {
                                            let canvas = ui.canvas(14, 14).pointer_events_none();
                                            let canvas = if let Some(limit) = ctx_usage.limit_tokens {
                                                let pct = (ctx_usage.total_tokens as f64
                                                    / limit.max(1) as f64)
                                                    * 100.0;
                                                canvas.aria_label(format_args!(
                                                    "上下文占用: {} / {} ({pct:.1}%)",
                                                    format_compact_tokens(ctx_usage.total_tokens),
                                                    format_token_count(limit)
                                                ))
                                            } else {
                                                canvas.aria_label(format_args!(
                                                    "当前上下文约 {} tokens（模型上限未知）",
                                                    format_compact_tokens(ctx_usage.total_tokens)
                                                ))
                                            };
                                            canvas.paint(|p| {
                                                p.circle((7.0, 7.0), 5.0, 1.6, track_color);
                                                if animated_ratio > 0.002 {
                                                    let sweep = (animated_ratio * TAU).max(0.22);
                                                    let mut arc = Path::new();
                                                    arc.arc(
                                                        (7.0, 7.0),
                                                        5.0,
                                                        -FRAC_PI_2,
                                                        -FRAC_PI_2 + sweep,
                                                    );
                                                    p.stroke_path(
                                                        &arc,
                                                        StrokeStyle::new(1.6)
                                                            .cap(LineCap::Round),
                                                        ring_color,
                                                    );
                                                }
                                            });
                                            if show_token_text {
                                                ui.text(format_args!("{stat_text}"))
                                                    .text_size(11.0)
                                                    .tabular_nums(true)
                                                    .muted();
                                            }
                                        })
                                        .1;
                                    with_compact_popover(ui, |ui| {
                                        ui.popover(&ctx_trig)
                                            .side(Side::Top)
                                            .align(Align::End)
                                            .children(|ui| {
                                                *any_popover_open = true;
                                                let ctx_tip =
                                                    if let Some(limit) = ctx_usage.limit_tokens {
                                                        let pct = (ctx_usage.total_tokens as f64
                                                            / limit.max(1) as f64)
                                                            * 100.0;
                                                        format!(
                                                            "上下文占用: {} / {} ({pct:.1}%)",
                                                            format_compact_tokens(
                                                                ctx_usage.total_tokens
                                                            ),
                                                            format_token_count(limit)
                                                        )
                                                    } else {
                                                        format!(
                                                            "当前上下文约 {} tokens（模型上限未知）",
                                                            format_compact_tokens(
                                                                ctx_usage.total_tokens
                                                            )
                                                        )
                                                    };
                                                ui.with_theme(t, |ui| {
                                                    show_context_usage_popover(
                                                        ui,
                                                        ctx_usage,
                                                        &ctx_tip,
                                                        visible_msg_count,
                                                        uncompacted_count,
                                                        sending,
                                                        compacting,
                                                        ratio,
                                                        ring_color,
                                                        confirm_clear,
                                                        action,
                                                    );
                                                });
                                            });
                                    });

                                    // Quick `/` trigger button to invoke skills or slash commands
                                    if ui
                                        .button("/")
                                        .small()
                                        .ghost()
                                        .aria_label("调用技能或命令")
                                        .tooltip("调用技能或斜杠命令（也可直接输入 /）")
                                        .clicked()
                                    {
                                        *trigger_slash_picker = true;
                                    }

                                    // Quick `@` trigger button to reference any workspace file
                                    if ui
                                        .button("@")
                                        .small()
                                        .ghost()
                                        .aria_label("引用工作区文件")
                                        .tooltip("引用任意工作区文件（也可直接输入 @）")
                                        .clicked()
                                    {
                                        *trigger_at_mention = true;
                                    }

                                    // Attach active HTTP flow / Repeater context toggle
                                    let ctx_active = attached_label.is_some();
                                    ui.row()
                                        .rounded(6)
                                        .when(ctx_active, |r| {
                                            r.bg(t.accent.alpha(if is_dark { 0.22 } else { 0.12 }))
                                        })
                                        .children(|ui| {
                                            let show_btn = |ui: &mut Ui<'_>| {
                                                if ui
                                                    .button("引用当前流量")
                                                    .icon(IconName::Link)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .aria_label("引用当前流量")
                                                    .tooltip("附带当前 History / Proxy / Request 请求上下文")
                                                    .clicked()
                                                {
                                                    *action = Some(AiSidebarAction::ToggleContext);
                                                }
                                            };
                                            if ctx_active {
                                                let mut active_t = ui.theme();
                                                active_t.foreground = t.accent;
                                                ui.with_theme(active_t, show_btn);
                                            } else {
                                                with_chrome_icons(ui, show_btn);
                                            }
                                        });

                                    // Pick local image file (also supports direct Cmd/Ctrl+V paste)
                                    let img_active = !pending_images.is_empty();
                                    ui.row()
                                        .rounded(6)
                                        .when(img_active, |r| {
                                            r.bg(t.accent.alpha(if is_dark { 0.22 } else { 0.12 }))
                                        })
                                        .children(|ui| {
                                            let img_disabled = !model_supports_image
                                                || pending_images.len() >= MAX_AI_MESSAGE_IMAGES;
                                            let show_btn = |ui: &mut Ui<'_>| {
                                                let btn = ui
                                                    .button("添加图片")
                                                    .icon(IconName::FileImage)
                                                    .icon_only()
                                                    .small()
                                                    .ghost()
                                                    .disabled(img_disabled)
                                                    .aria_label("添加图片");
                                                let clicked = if !model_supports_image {
                                                    btn.tooltip("当前模型未启用图片输入（可在 AI 设置 → 自定义模型能力配置 中开启）")
                                                        .clicked()
                                                } else {
                                                    btn.tooltip(format_args!(
                                                        "附带图片（最多 {MAX_AI_MESSAGE_IMAGES} 张，也可直接 {mod_key}V 粘贴截图）"
                                                    ))
                                                    .clicked()
                                                };
                                                if clicked {
                                                    *action = Some(AiSidebarAction::PickImage);
                                                }
                                            };
                                            if img_active {
                                                let mut active_t = ui.theme();
                                                active_t.foreground = t.accent;
                                                ui.with_theme(active_t, show_btn);
                                            } else {
                                                with_chrome_icons(ui, show_btn);
                                            }
                                        });
                                }

                                if split_toolbar_rows {
                                    ui.spacer();
                                }

                                if sending {
                                    if input_ready && has_workspace {
                                        if ui
                                            .button("打断发送")
                                            .icon(IconName::Zap)
                                            .icon_only()
                                            .small()
                                            .primary()
                                            .aria_label("立即打断并插入发送")
                                            .tooltip(format_args!(
                                                "打断当前输出并立即发送（{mod_key}Enter）"
                                            ))
                                            .clicked()
                                        {
                                            *action = Some(AiSidebarAction::Steer);
                                        }
                                        if ui
                                            .button("排队")
                                            .icon(IconName::Send)
                                            .icon_only()
                                            .small()
                                            .outline()
                                            .aria_label("加入待发送队列")
                                            .tooltip("加入待发送队列，等本轮回答结束后自动发送（Enter）")
                                            .clicked()
                                        {
                                            *action = Some(AiSidebarAction::Queue);
                                        }
                                    }
                                    if ui
                                        .button("停止")
                                        .icon(IconName::Pause)
                                        .icon_only()
                                        .small()
                                        .danger()
                                        .aria_label("停止 AI 生成")
                                        .tooltip("停止当前流式输出（Esc）")
                                        .clicked()
                                    {
                                        *action = Some(AiSidebarAction::Stop);
                                    }
                                } else if ui
                                    .button("发送")
                                    .icon(IconName::Send)
                                    .icon_only()
                                    .small()
                                    .primary()
                                    .disabled(!input_ready || !has_workspace || compacting)
                                    .aria_label("发送 AI 消息")
                                    .tooltip("发送 (Enter 发送，Shift+Enter 换行，输入 /compact 压缩上下文)")
                                    .clicked()
                                {
                                    *action = Some(AiSidebarAction::Send);
                                }
                            };

                        if split_toolbar_rows {
                            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                                if has_workspace {
                                    ui.flow()
                                        .w_fill()
                                        .min_w(0)
                                        .gap_x(4)
                                        .gap_y(4)
                                        .items_center()
                                        .children(|ui| {
                                            render_left_pickers(
                                                ui,
                                                ai_model_filter,
                                                &mut action,
                                                &mut model_popover_rendered,
                                                &mut any_popover_open,
                                            );
                                        });
                                }
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .gap(2)
                                    .items_center()
                                    .children(|ui| {
                                        render_right_controls(
                                            ui,
                                            &mut action,
                                            &mut confirm_clear,
                                            &mut trigger_at_mention,
                                            &mut trigger_slash_picker,
                                            &mut any_popover_open,
                                        );
                                    });
                            });
                        } else {
                            ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .min_w(0)
                                    .overflow_hidden()
                                    .gap(4)
                                    .items_center()
                                    .children(|ui| {
                                        render_left_pickers(
                                            ui,
                                            ai_model_filter,
                                            &mut action,
                                            &mut model_popover_rendered,
                                            &mut any_popover_open,
                                        );
                                    });
                                render_right_controls(
                                    ui,
                                    &mut action,
                                    &mut confirm_clear,
                                    &mut trigger_at_mention,
                                    &mut trigger_slash_picker,
                                    &mut any_popover_open,
                                );
                            });
                        }
                        if trigger_slash_picker {
                            if ai_input.trim().is_empty() {
                                *ai_input = "/".to_owned();
                                let end = ai_input.len();
                                ui.focus(&input_resp);
                                ui.select_text(&input_resp, end..end);
                                *ai_focus_input = false;
                                ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                                    st.force_open = false;
                                    st.dismissed_input = None;
                                    st.last_query.clear();
                                    st.selected = 0;
                                });
                            } else {
                                ui.focus(&input_resp);
                                *ai_focus_input = false;
                                ui.local_mut(slash_state_key, SlashPopupState::default, |st| {
                                    st.force_open = !st.force_open;
                                    st.dismissed_input = None;
                                    st.selected = 0;
                                });
                            }
                        }
                        if trigger_at_mention {
                            if !ai_input.ends_with('@') {
                                if !ai_input.is_empty()
                                    && !ai_input
                                        .chars()
                                        .next_back()
                                        .is_some_and(char::is_whitespace)
                                {
                                    ai_input.push(' ');
                                }
                                ai_input.push('@');
                            }
                            let end = ai_input.len();
                            ui.focus(&input_resp);
                            ui.select_text(&input_resp, end..end);
                            *ai_focus_input = false;
                            ui.local_mut(mention_state_key, MentionPopupState::default, |st| {
                                st.dismissed_input = None;
                                st.last_query.clear();
                                st.selected = 0;
                            });
                        }
                    });
                });
            });
        });

    if any_popover_open {
        app.preview_webview_obscured = true;
    }

    // Clear stale `model_filter` when model picker popover closes, and reset session delete confirm
    // when history popover closes.
    let model_popover_closed = ui.local_mut(
        ("ai_model_popover_open", is_main_tab),
        || false,
        |was_open| {
            let closed = *was_open && !model_popover_rendered;
            *was_open = model_popover_rendered;
            closed
        },
    );
    if model_popover_closed {
        app.ai.model_filter.clear();
    }
    if !hist_popover_rendered {
        ui.local_mut(
            ("ai_confirm_del_sess", 0u8),
            || Option::<i64>::None,
            |slot| *slot = None,
        );
    }
    ui.local_mut(confirm_clear_key, || false, |slot| *slot = confirm_clear);

    if let Some(href) = open_link {
        let base = app
            .workspace
            .as_ref()
            .map(|ws| ws.root.join("ai.md"))
            .unwrap_or_else(|| std::path::PathBuf::from("ai.md"));
        app.open_markdown_link(&base, &href);
    }

    action
}

#[allow(clippy::too_many_arguments)]
fn show_model_picker_popover(
    ui: &mut Ui<'_>,
    filter: &mut String,
    current_model: &str,
    custom_profiles: &[floatsuite_core::workspace::AiModelProfile],
    models: &[String],
    models_loading: bool,
    models_error: Option<&str>,
    model_info: Option<&crate::backend::AiModelInfo>,
    model_info_loading: bool,
    model_info_error: Option<&str>,
    model_info_not_found: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    ui.column().w(276).p(8).gap(6).children(|ui| {
        ui.row().w_fill().gap(4).items_center().children(|ui| {
            ui.text("选择模型").text_size(12.0);
            ui.spacer();
            with_chrome_icons(ui, |ui| {
                if ui
                    .button("刷新模型列表")
                    .icon(IconName::Refresh)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("刷新模型列表")
                    .tooltip("重新从 GET /models 获取模型列表")
                    .clicked()
                {
                    *action = Some(AiSidebarAction::RefreshModels);
                }
            });
            if ui
                .button("配置")
                .small()
                .ghost()
                .aria_label("在设置中配置模型")
                .clicked()
            {
                *action = Some(AiSidebarAction::OpenSettings(SettingsSection::Ai));
                ui.close_popover();
            }
        });

        if models.len() > 6 || !filter.is_empty() {
            ui.text_input(filter)
                .placeholder("筛选模型…")
                .small()
                .w_fill()
                .aria_label("筛选模型");
        }

        if models_loading {
            ui.text("正在获取模型列表…").text_size(11.5).muted().mx(4);
        } else if let Some(err) = models_error {
            ui.text(format_args!("{err}"))
                .text_size(11.0)
                .text_color(t.danger)
                .mx(4);
        }

        let needle = filter.trim();
        let models_ptr = models.as_ptr() as usize;
        let models_len = models.len();
        let models_sig = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            models_len.hash(&mut h);
            if let Some(f) = models.first() {
                f.hash(&mut h);
            }
            if let Some(l) = models.last() {
                l.hash(&mut h);
            }
            h.finish()
        };
        let custom_sig = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            custom_profiles.len().hash(&mut h);
            for prof in custom_profiles {
                prof.id.hash(&mut h);
                prof.name.hash(&mut h);
            }
            h.finish()
        };
        let items: Arc<Vec<(String, Option<String>)>> = ui.local_mut(
            "ai_model_picker_cache",
            ModelPickerCache::default,
            |cache| {
                if !cache.valid
                    || cache.models_ptr != models_ptr
                    || cache.models_len != models_len
                    || cache.models_sig != models_sig
                    || cache.custom_sig != custom_sig
                    || cache.current_model != current_model
                    || cache.filter != needle
                {
                    let mut seen: std::collections::HashSet<&str> =
                        std::collections::HashSet::with_capacity(
                            custom_profiles.len() + models.len() + 1,
                        );
                    let mut built: Vec<(String, Option<String>)> = Vec::new();
                    for prof in custom_profiles {
                        let id = prof.id.trim();
                        if id.is_empty() {
                            continue;
                        }
                        let display = prof.name.trim();
                        let matches_filter = needle.is_empty()
                            || contains_ignore_ascii_case(id, needle)
                            || contains_ignore_ascii_case(display, needle);
                        if matches_filter && seen.insert(id) {
                            built.push((
                                id.to_owned(),
                                (!display.is_empty()).then(|| display.to_owned()),
                            ));
                        }
                    }
                    for m in models {
                        if (needle.is_empty() || contains_ignore_ascii_case(m, needle))
                            && seen.insert(m.as_str())
                        {
                            built.push((m.clone(), None));
                        }
                    }
                    if !current_model.is_empty()
                        && !seen.contains(current_model)
                        && (needle.is_empty() || contains_ignore_ascii_case(current_model, needle))
                    {
                        built.insert(0, (current_model.to_owned(), None));
                    }
                    cache.models_ptr = models_ptr;
                    cache.models_len = models_len;
                    cache.models_sig = models_sig;
                    cache.custom_sig = custom_sig;
                    cache.current_model.clear();
                    cache.current_model.push_str(current_model);
                    cache.filter.clear();
                    cache.filter.push_str(needle);
                    cache.valid = true;
                    cache.items = Arc::new(built);
                }
                Arc::clone(&cache.items)
            },
        );

        if items.is_empty() {
            ui.text("暂无可选模型，请点击刷新或在设置中测试连接")
                .text_size(11.0)
                .muted()
                .mx(4)
                .my(6);
        } else {
            let is_dark = t.is_dark();
            let active_bg = t.accent.alpha(if is_dark { 0.20 } else { 0.10 });
            let list_h = (items.len() as f32 * 27.0).min(210.0);
            ui.list(items.len())
                .row_height(27.0)
                .w(Sizing::FILL)
                .h(list_h)
                .show(|ui, idx| {
                    let (id, custom_name) = &items[idx];
                    ui.key(("ai_model_opt", id.as_str()), |ui| {
                        let is_active = id == current_model;
                        ui.column().w_fill().h(27).pr(8).pb(1).children(|ui| {
                            let row_resp = ui
                                .row()
                                .w_fill()
                                .h(26)
                                .px(7)
                                .gap(5)
                                .items_center()
                                .rounded(6)
                                .when(is_active, |r| r.bg(active_bg))
                                .when(!is_active, |r| r.hover(|s| s.bg(t.muted)))
                                .children_with_response(|ui| {
                                    ui.row().w(12).items_center().children(|ui| {
                                        if is_active {
                                            ui.text("✓").text_size(11.0).text_color(t.accent);
                                        }
                                    });
                                    ui.row().w_fill().min_w(0).children(|ui| {
                                        let label =
                                            custom_name.as_deref().unwrap_or(id.as_str());
                                        ui.text(format_args!("{label}"))
                                            .text_size(12.0)
                                            .when(is_active, |txt| txt.text_color(t.accent))
                                            .truncate();
                                    });
                                })
                                .1;
                            if row_resp.clicked() {
                                *action = Some(AiSidebarAction::SelectModel(id.clone()));
                                filter.clear();
                                ui.close_popover();
                            }
                        });
                    });
                });
        }

        ui.separator();

        // Compact models.dev summary tucked cleanly inside the model popover
        if let Some(info) = model_info {
            ui.column().w_fill().min_w(0).px(4).gap(3).children(|ui| {
                ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .children(|ui| {
                            ui.text(format_args!("{} · {}", info.provider, info.name))
                                .text_size(11.0)
                                .muted()
                                .truncate();
                        });
                    with_chrome_icons(ui, |ui| {
                        if ui
                            .button("刷新模型参数")
                            .icon(IconName::Refresh)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("刷新模型参数")
                            .tooltip("重新从 models.dev 匹配模型参数")
                            .clicked()
                        {
                            *action = Some(AiSidebarAction::RefreshModelInfo);
                        }
                    });
                });
                let mut metrics = Vec::new();
                if let Some(ctx) = info.limit_context {
                    metrics.push(format!("上下文 {}", format_token_count(ctx)));
                }
                if let Some(out) = info.limit_output {
                    metrics.push(format!("输出 {}", format_token_count(out)));
                }
                if let (Some(c_in), Some(c_out)) = (info.cost_input, info.cost_output) {
                    metrics.push(format!("${c_in:.2}/${c_out:.2}/1M"));
                }
                if !metrics.is_empty() {
                    ui.text(format_args!("{}", metrics.join(" · ")))
                        .text_size(10.5)
                        .tabular_nums(true)
                        .muted();
                }
            });
        } else if model_info_loading {
            ui.text("正在匹配 models.dev 参数…")
                .text_size(10.5)
                .muted()
                .mx(4);
        } else if let Some(err) = model_info_error {
            ui.text(format_args!("models.dev: {err}"))
                .text_size(10.5)
                .text_color(t.danger)
                .mx(4);
        } else if model_info_not_found {
            ui.row().w_fill().px(4).items_center().children(|ui| {
                ui.text("目录未收录该模型，可在设置手动调整")
                    .text_size(10.5)
                    .muted();
                ui.spacer();
                if ui
                    .button("重试")
                    .small()
                    .ghost()
                    .aria_label("重试匹配参数")
                    .clicked()
                {
                    *action = Some(AiSidebarAction::RefreshModelInfo);
                }
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn show_context_usage_popover(
    ui: &mut Ui<'_>,
    usage: crate::state::AiContextUsage,
    summary_tip: &str,
    msg_count: usize,
    uncompacted_count: usize,
    sending: bool,
    compacting: bool,
    ratio: f32,
    bar_color: Color,
    confirm_clear: &mut bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let track_bg = t.muted;
    ui.column().w(236).p(10).gap(8).children(|ui| {
        ui.row().w_fill().items_center().justify_between().children(|ui| {
            ui.text("上下文占用").text_size(12.0);
            ui.text(if usage.from_api { "接口上报" } else { "实时估算" })
                .text_size(10.5)
                .muted();
        });

        ui.text(format_args!("{summary_tip}"))
            .text_size(11.0)
            .tabular_nums(true)
            .muted();

        // Thin modern progress bar
        ui.canvas(cpui::Sizing::FILL, 4)
            .pointer_events_none()
            .paint(|p| {
                let (w, h) = p.size();
                p.rounded(cpui::Rect::new(0.0, 0.0, w, h), 2.0, track_bg);
                let fill_w = (w * ratio).max(if usage.total_tokens > 0 { 4.0 } else { 0.0 });
                if fill_w > 0.0 {
                    p.rounded(cpui::Rect::new(0.0, 0.0, fill_w.min(w), h), 2.0, bar_color);
                }
            });

        ui.column().w_fill().gap(4).children(|ui| {
            let rows: [(&str, u64); 5] = [
                ("系统提示词", usage.system_tokens),
                ("历史对话", usage.history_tokens),
                ("工具与协议", usage.tools_overhead_tokens),
                ("附带流量", usage.attached_tokens),
                ("当前输入", usage.draft_tokens),
            ];
            for (label, tok) in rows {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text(label).text_size(11.0).muted();
                        ui.text(format_args!("~{}", format_compact_tokens(tok)))
                            .text_size(11.0)
                            .mono()
                            .tabular_nums(true)
                            .muted();
                    });
            }
        });

        if let Some(hit_pct) = usage.last_cache_hit_rate {
            let cached = usage.last_cached_tokens.unwrap_or(0);
            let hit_color = if hit_pct >= 50.0 {
                t.success
            } else if hit_pct >= 15.0 {
                t.accent
            } else {
                t.muted_foreground
            };
            ui.separator();
            ui.column().w_fill().gap(4).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("缓存命中率").text_size(11.0).muted();
                        ui.text(format_args!(
                            "{hit_pct:.1}% ({})",
                            format_compact_tokens(cached)
                        ))
                        .text_size(11.0)
                        .mono()
                        .tabular_nums(true)
                        .text_color(hit_color);
                    });
                if let Some(sess_pct) = usage.session_cache_hit_rate
                    && usage.session_prompt_tokens > usage.last_prompt_tokens.unwrap_or(0)
                {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text("本会话累计").text_size(10.5).muted();
                            ui.text(format_args!(
                                "{sess_pct:.1}% ({})",
                                format_compact_tokens(usage.session_cached_tokens)
                            ))
                            .text_size(10.5)
                            .mono()
                            .tabular_nums(true)
                            .muted();
                        });
                }
            });
        } else if usage.from_api {
            ui.separator();
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("缓存命中率").text_size(11.0).muted();
                    ui.text("接口未上报").text_size(10.5).muted();
                });
        }

        if msg_count > 0 {
            ui.separator();
            let compact_label = if compacting {
                "正在压缩上下文…"
            } else {
                "压缩上下文"
            };
            if ui
                .button(compact_label)
                .icon(IconName::History)
                .small()
                .ghost()
                .w_fill()
                .disabled(sending || compacting || uncompacted_count < 2)
                .aria_label("压缩上下文")
                .tooltip("摘要较早消息并释放上下文窗口（也可直接输入 /compact）")
                .clicked()
            {
                *action = Some(AiSidebarAction::CompactContext(None));
                ui.close_popover();
            }
            if ui
                .button(format_args!("清空上下文 ({msg_count} 条消息)"))
                .icon(IconName::Trash)
                .small()
                .ghost()
                .w_fill()
                .aria_label("从上下文弹窗清空对话")
                .clicked()
            {
                *confirm_clear = true;
                ui.close_popover();
            }
        }
    });
}

fn format_image_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} B")
    }
}

fn queued_prompt_preview(q: &AiQueuedPrompt) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !q.images.is_empty() {
        parts.push(format!("[图片 ×{}]", q.images.len()));
    }
    if q.attached_context.is_some() {
        parts.push("[流量]".to_owned());
    }
    let trimmed = q.prompt.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.lines().next().unwrap_or(trimmed).to_owned());
    }
    if parts.is_empty() {
        "(空消息)".to_owned()
    } else {
        parts.join(" ")
    }
}

fn show_queued_prompts_strip(
    ui: &mut Ui<'_>,
    queued: &[AiQueuedPrompt],
    sending: bool,
    is_dark: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let strip_bg = if is_dark {
        Color::hex(0x1b2029)
    } else {
        Color::hex(0xf4f6fb)
    };
    ui.column().w_fill().min_w(0).px(10).pb(4).children(|ui| {
        let strip_avail_w = ui.available_width();
        ui.column()
            .w_fill()
            .min_w(0)
            .px(9)
            .py(6)
            .gap(4)
            .rounded(9)
            .bg(strip_bg)
            .border(1, t.border)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .overflow_hidden()
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::History)
                            .size(11)
                            .text_color(t.accent);
                        ui.text(format_args!("待发送队列 ({})", queued.len()))
                            .text_size(11.0)
                            .text_color(t.accent)
                            .truncate();
                        ui.spacer();
                        if strip_avail_w >= 310.0 {
                            let hint = if sending {
                                "本轮结束后自动发送"
                            } else {
                                "点击闪电立即发送"
                            };
                            ui.text(hint).text_size(10.5).muted().truncate();
                        }
                    });

                for q in queued {
                    let preview = queued_prompt_preview(q);
                    let qid = q.id;
                    ui.key(("ai-queued", qid), |ui| {
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .overflow_hidden()
                            .px(6)
                            .py(3)
                            .gap(6)
                            .rounded(6)
                            .bg(t.background.alpha(if is_dark { 0.55 } else { 0.85 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(preview.as_str())
                                    .text_size(11.5)
                                    .w_fill()
                                    .truncate();
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("立即插队")
                                        .icon(IconName::Zap)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("立即打断发送排队消息")
                                        .tooltip(if sending {
                                            "打断当前输出并立即发送此条"
                                        } else {
                                            "立即发送此条"
                                        })
                                        .clicked()
                                    {
                                        *action = Some(AiSidebarAction::SteerQueued(qid));
                                    }
                                    if ui
                                        .button("移除排队")
                                        .icon(IconName::Close)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label("移除排队消息")
                                        .tooltip("移除此排队消息")
                                        .clicked()
                                    {
                                        *action = Some(AiSidebarAction::RemoveQueued(qid));
                                    }
                                });
                            });
                    });
                }
            });
    });
}

fn show_pending_image_chip(
    ui: &mut Ui<'_>,
    img: &AiImageAttachment,
    is_dark: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let chip_bg = if is_dark {
        Color::hex(0x252b36)
    } else {
        Color::hex(0xf4f6fa)
    };
    let meta = if img.width > 0 && img.height > 0 {
        format!("{}×{} · {}", img.width, img.height, format_image_bytes(img.size_bytes))
    } else {
        format_image_bytes(img.size_bytes)
    };
    ui.row()
        .p(4)
        .pr(6)
        .gap(6)
        .rounded(8)
        .bg(chip_bg)
        .border(1, t.border)
        .items_center()
        .children(|ui| {
            if let Some(bmp) = img.bitmap.as_ref() {
                ui.row()
                    .w(34)
                    .h(34)
                    .rounded(5)
                    .overflow_hidden()
                    .children(|ui| {
                        ui.image(bmp).w(34).h(34).alt("待发图片缩略图");
                    });
            } else {
                ui.row()
                    .w(34)
                    .h(34)
                    .rounded(5)
                    .bg(t.muted)
                    .center()
                    .children(|ui| {
                        ui.icon(IconName::FileImage)
                            .size(16)
                            .text_color(t.muted_foreground);
                    });
            }
            ui.column().gap(1).max_w(130).children(|ui| {
                ui.text(img.label.as_str()).text_size(11.0).truncate();
                ui.text(meta.as_str()).text_size(10.0).muted().truncate();
            });
            with_chrome_icons(ui, |ui| {
                if ui
                    .button("移除图片")
                    .icon(IconName::Close)
                    .icon_only()
                    .small()
                    .ghost()
                    .aria_label("移除附带图片")
                    .tooltip("移除此图片")
                    .clicked()
                {
                    *action = Some(AiSidebarAction::RemoveImage(img.id));
                }
            });
        });
}

fn show_sent_image_thumb(ui: &mut Ui<'_>, img: &AiImageAttachment, is_dark: bool) {
    let t = ui.theme();
    if let Some(bmp) = img.bitmap.as_ref() {
        let (w, h) = if img.width > 0 && img.height > 0 {
            let ratio = img.width as f32 / img.height as f32;
            let th = 56.0_f32;
            let tw = (th * ratio).clamp(42.0, 120.0);
            (tw.round(), th)
        } else {
            (72.0, 56.0)
        };
        ui.row()
            .w(w)
            .h(h)
            .rounded(7)
            .overflow_hidden()
            .border(1, t.border)
            .children(|ui| {
                ui.image(bmp).w(w).h(h).alt("消息图片缩略图");
            });
    } else {
        ui.row()
            .px(7)
            .py(4)
            .gap(5)
            .rounded(6)
            .bg(t.background.alpha(if is_dark { 0.4 } else { 0.7 }))
            .border(1, t.border)
            .items_center()
            .children(|ui| {
                ui.icon(IconName::FileImage)
                    .size(13)
                    .text_color(t.accent);
                ui.text(img.label.as_str()).text_size(11.0).truncate();
            });
    }
}

fn single_line_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                count += 1;
                prev_ws = true;
            }
        } else {
            out.push(ch);
            count += 1;
            prev_ws = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
    }
    out
}

fn tool_call_visual_parts(tc: &AiToolCallStep) -> (IconName, &'static str, &str) {
    let summary = tc.summary.trim();
    match tc.name.as_str() {
        "read_file" => (
            IconName::FileText,
            "读取",
            summary.strip_prefix("读取 ").unwrap_or(summary),
        ),
        "edit_file" => (
            IconName::Edit,
            "编辑",
            summary.strip_prefix("编辑 ").unwrap_or(summary),
        ),
        "write_file" => (
            IconName::Edit,
            "写入",
            summary.strip_prefix("写入 ").unwrap_or(summary),
        ),
        "list_files" => (
            IconName::Folder,
            "目录",
            summary.strip_prefix("列出目录 ").unwrap_or(summary),
        ),
        "search_files" => (
            IconName::Search,
            "搜索",
            summary.strip_prefix("搜索 ").unwrap_or(summary),
        ),
        "check_plugin" => (
            IconName::ShieldCheck,
            "校验插件",
            summary.strip_prefix("校验插件 ").unwrap_or(summary),
        ),
        "get_plugin_diagnostics" => (
            IconName::Plug,
            "插件诊断",
            summary
                .strip_prefix("读取插件诊断 ")
                .unwrap_or(summary),
        ),
        "get_active_context" => (IconName::Zap, "上下文", summary),
        "run_shell" => (
            IconName::Terminal,
            "命令",
            summary.strip_prefix("执行命令 ").unwrap_or(summary),
        ),
        "compact_context" => (IconName::History, "压缩上下文", summary),
        _ => (
            IconName::Terminal,
            "工具调用",
            summary.strip_prefix("调用 ").unwrap_or(summary),
        ),
    }
}

fn tool_call_past_phrase(name: &str) -> &'static str {
    match name {
        "read_file" => "已读取文件",
        "edit_file" | "write_file" => "已修改文件",
        "list_files" => "已浏览目录",
        "search_files" => "已搜索代码",
        "check_plugin" => "已校验插件",
        "get_plugin_diagnostics" => "已查看诊断",
        "get_active_context" => "已读取上下文",
        "run_shell" => "已执行命令",
        "compact_context" => "已压缩上下文",
        _ => "已调用工具",
    }
}

fn tool_call_live_phrase(name: &str) -> &'static str {
    match name {
        "read_file" => "正在读取文件…",
        "edit_file" | "write_file" => "正在修改文件…",
        "list_files" => "正在浏览目录…",
        "search_files" => "正在搜索代码…",
        "check_plugin" => "正在校验插件…",
        "get_plugin_diagnostics" => "正在查看插件诊断…",
        "get_active_context" => "正在读取上下文…",
        "run_shell" => "正在执行命令…",
        "compact_context" => "正在压缩上下文…",
        _ => "正在调用工具…",
    }
}

/// Zero-allocation formatter for the collapsed/expanded agent execution trace header.
enum AgentTraceHeaderDisplay {
    Live {
        phrase: &'static str,
        done_count: usize,
    },
    Summary {
        thinking_secs: Option<f32>,
        phrases: [&'static str; 3],
        phrase_len: usize,
        overflow: bool,
    },
}

impl std::fmt::Display for AgentTraceHeaderDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Live { phrase, done_count } => {
                if done_count > 0 {
                    write!(f, "{phrase}（已完成 {done_count} 步）")
                } else {
                    f.write_str(phrase)
                }
            }
            Self::Summary {
                thinking_secs,
                phrases,
                phrase_len,
                overflow,
            } => {
                if let Some(secs) = thinking_secs {
                    write!(f, "已思考 ({secs:.1}s)，")?;
                }
                for (i, p) in phrases[..phrase_len].iter().enumerate() {
                    if i > 0 {
                        f.write_str("，")?;
                    }
                    f.write_str(p)?;
                }
                if overflow {
                    f.write_str("等")?;
                }
                Ok(())
            }
        }
    }
}

fn summarize_agent_trace_header_display(
    has_reasoning: bool,
    thinking_secs: Option<f32>,
    tool_calls: &[AiToolCallStep],
    is_streaming: bool,
) -> AgentTraceHeaderDisplay {
    if is_streaming
        && let Some(running) = tool_calls.iter().rev().find(|tc| !tc.done)
    {
        let done_count = tool_calls.iter().filter(|tc| tc.done).count();
        return AgentTraceHeaderDisplay::Live {
            phrase: tool_call_live_phrase(&running.name),
            done_count,
        };
    }

    let mut phrases = [""; 3];
    let mut phrase_len = 0usize;
    let mut overflow = false;
    for tc in tool_calls {
        let p = tool_call_past_phrase(&tc.name);
        if phrases[..phrase_len].contains(&p) {
            continue;
        }
        if phrase_len < 3 {
            phrases[phrase_len] = p;
            phrase_len += 1;
        } else {
            overflow = true;
            break;
        }
    }

    AgentTraceHeaderDisplay::Summary {
        thinking_secs: has_reasoning.then_some(thinking_secs).flatten(),
        phrases,
        phrase_len,
        overflow,
    }
}

#[derive(Default)]
struct ReasoningPreviewCache {
    msg_id: u64,
    len: usize,
    ptr: usize,
    preview: Arc<str>,
}

/// Computes a smooth 0..1 open reveal factor whenever a disclosure transitions from closed to
/// open (zero idle repaints once settled, respects `t.motion <= 0.0`, and never leaves ghost
/// nodes in the tree when collapsed).
fn disclosure_open_progress(
    ui: &mut Ui<'_>,
    key: impl std::hash::Hash + Copy,
    expanded: bool,
    dur_secs: f32,
) -> f32 {
    let now = ui.elapsed();
    let (was_open, opened_at) = ui.local_mut(key, || (expanded, Duration::ZERO), |st| {
        if expanded && !st.0 {
            st.1 = now;
        }
        st.0 = expanded;
        *st
    });
    if !was_open || ui.theme().motion <= 0.0 || opened_at.is_zero() {
        return 1.0;
    }
    let elapsed = now.saturating_sub(opened_at).as_secs_f32();
    if elapsed >= dur_secs {
        return 1.0;
    }
    let raw = (elapsed / dur_secs).clamp(0.0, 1.0);
    ui.request_repaint_after(Duration::from_millis(16));
    1.0 - (1.0 - raw).powi(3)
}

/// Renders a quiet, borderless reasoning disclosure directly on the canvas with smooth height/fade
/// reveal motion and a gentle breathing accent rail while live-thinking (zero idle repaints).
fn show_quiet_reasoning_block(
    ui: &mut Ui<'_>,
    msg_id: u64,
    reasoning: &str,
    thinking_secs: Option<f32>,
    expanded: bool,
    is_thinking_live: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let chev = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    let mut header_theme = t;
    header_theme.foreground = t.muted_foreground;
    ui.with_theme(header_theme, |ui| {
        let clicked = if is_thinking_live {
            ui.button("正在思考…")
                .icon(chev)
                .small()
                .ghost()
                .aria_label("切换思考过程")
                .clicked()
        } else if let Some(secs) = thinking_secs {
            ui.button(format_args!("思考过程 ({secs:.1}s)"))
                .icon(chev)
                .small()
                .ghost()
                .aria_label("切换思考过程")
                .clicked()
        } else {
            ui.button("思考过程")
                .icon(chev)
                .small()
                .ghost()
                .aria_label("切换思考过程")
                .clicked()
        };
        if clicked {
            *action = Some(AiSidebarAction::ToggleReasoning(msg_id));
        }
    });
    let open_t = disclosure_open_progress(ui, ("ai_reason_reveal", msg_id), expanded, 0.18);
    if expanded {
        let box_h = estimate_reasoning_box_height(reasoning, is_thinking_live);
        let cur_h = (box_h * (0.38 + 0.62 * open_t)).max(24.0);
        let rail_color = if is_thinking_live && t.motion > 0.0 {
            ui.request_repaint_after(Duration::from_millis(33));
            let pulse = ((ui.elapsed().as_secs_f32() * 3.8).sin() + 1.0) * 0.5;
            t.accent.alpha(0.32 + 0.52 * pulse)
        } else if is_thinking_live {
            t.accent.alpha(0.65)
        } else {
            t.border_strong
        };
        ui.row()
            .w_fill()
            .min_w(0)
            .h(cur_h)
            .overflow_hidden()
            .pl(6)
            .gap(10)
            .opacity(0.35 + 0.65 * open_t)
            .translate(0.0, -(1.0 - open_t) * 4.0)
            .children(|ui| {
                ui.row().w(2).h(cur_h).rounded(1).bg(rail_color);
                let mut r_scroll = ui
                    .scroll()
                    .w_fill()
                    .min_w(0)
                    .h(cur_h)
                    .pr(6)
                    .scrollbar_gutter();
                if is_thinking_live {
                    r_scroll = r_scroll.stick_to_end();
                }
                r_scroll.children(|ui| {
                    ui.rich_text::<()>(|rt| {
                        rt.text(reasoning);
                    })
                    .w_fill()
                    .text_size(11.5)
                    .line_height(18.0)
                    .muted()
                    .selectable();
                });
            });
    }
}

/// Renders the unified Winc-style quiet collapsible execution trace combining reasoning and
/// tool calls along a sleek vertical timeline rail directly on `t.background` (with smooth
/// reveal motion and pulsing active step nodes). Returns `true` if a live tool step is running.
#[allow(clippy::too_many_arguments)]
fn show_agent_execution_trace(
    ui: &mut Ui<'_>,
    msg_id: u64,
    reasoning: &str,
    thinking_secs: Option<f32>,
    reasoning_expanded: bool,
    tool_calls: &[AiToolCallStep],
    is_streaming: bool,
    has_content: bool,
    is_dark: bool,
    action: &mut Option<AiSidebarAction>,
) -> bool {
    let t = ui.theme();
    let has_reasoning = !reasoning.trim().is_empty();
    let toggle_key = ("ai_trace_expanded", msg_id);
    let user_override = ui.local(toggle_key, || Option::<bool>::None);
    let default_expanded = is_streaming || !has_content;
    let expanded = user_override.unwrap_or(default_expanded);
    let has_live_tool = tool_calls.iter().any(|tc| !tc.done);
    let any_failed = tool_calls.iter().any(|tc| tc.done && !tc.ok);

    let header_text = summarize_agent_trace_header_display(
        has_reasoning,
        thinking_secs,
        tool_calls,
        is_streaming,
    );
    let chev = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };

    let mut trace_toggled = false;
    ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
        // Subtle status dot beside trace toggle header
        let pulse_phase = if is_streaming && t.motion > 0.0 {
            ui.request_repaint_after(Duration::from_millis(33));
            ((ui.elapsed().as_secs_f32() * 4.2).sin() + 1.0) * 0.5
        } else {
            0.5
        };
        let status_dot_col = if is_streaming {
            t.accent
        } else if any_failed {
            t.danger
        } else {
            t.success
        };
        ui.canvas(10, 14).pointer_events_none().paint(move |p| {
            let cx = 5.0;
            let cy = 7.0;
            if is_streaming {
                let hr = 3.2 + pulse_phase * 1.6;
                p.rounded(
                    Rect::new(cx - hr, cy - hr, hr * 2.0, hr * 2.0),
                    hr,
                    status_dot_col.alpha(0.24 * (1.0 - pulse_phase * 0.4)),
                );
            }
            let r = 2.6;
            p.rounded(
                Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                r,
                status_dot_col.alpha(if is_streaming {
                    0.72 + 0.28 * pulse_phase
                } else {
                    0.85
                }),
            );
        });

        let mut header_theme = t;
        header_theme.foreground = t.muted_foreground;
        ui.with_theme(header_theme, |ui| {
            if ui
                .button(format_args!("{header_text}"))
                .icon(chev)
                .small()
                .ghost()
                .aria_label("切换执行过程")
                .clicked()
            {
                trace_toggled = true;
            }
        });
    });
    if trace_toggled {
        ui.local_mut(toggle_key, || Option::<bool>::None, |v| {
            *v = Some(!expanded);
        });
    }

    let trace_open_t = disclosure_open_progress(ui, ("ai_trace_reveal", msg_id), expanded, 0.18);
    if !expanded {
        return false;
    }

    let total_rows = tool_calls.len() + usize::from(has_reasoning);
    let needs_scroll = total_rows > 8 || reasoning_expanded;

    let render_rows = |ui: &mut Ui<'_>, action: &mut Option<AiSidebarAction>| {
        ui.column()
            .w_fill()
            .min_w(0)
            .pl(2)
            .gap(2)
            .opacity(0.35 + 0.65 * trace_open_t)
            .translate(0.0, -(1.0 - trace_open_t) * 5.0)
            .children(|ui| {
                let mut row_cursor = 0usize;
                if has_reasoning {
                    let is_first = row_cursor == 0;
                    let is_last = row_cursor + 1 == total_rows;
                    row_cursor += 1;
                    let is_thinking_live = is_streaming && !has_content && !has_live_tool;
                    let r_len = reasoning.len();
                    let r_ptr = reasoning.as_ptr() as usize;
                    let preview: Arc<str> = ui.local_mut(
                        ("ai_trace_reason_preview", msg_id),
                        ReasoningPreviewCache::default,
                        |cache| {
                            if cache.msg_id != msg_id || cache.len != r_len || cache.ptr != r_ptr {
                                cache.msg_id = msg_id;
                                cache.len = r_len;
                                cache.ptr = r_ptr;
                                cache.preview = Arc::from(single_line_preview(reasoning, 96));
                            }
                            Arc::clone(&cache.preview)
                        },
                    );
                    let hover_bg = t.muted.alpha(if is_dark { 0.45 } else { 0.55 });
                    let line_col = t.border_strong.alpha(0.65);
                    let dot_col = if is_thinking_live {
                        t.accent
                    } else {
                        t.muted_foreground.alpha(0.75)
                    };
                    let (_, row_resp) = ui
                        .row()
                        .w_fill()
                        .min_w(0)
                        .px(4)
                        .py(2)
                        .gap(6)
                        .rounded(6)
                        .hover(|s| s.bg(hover_bg))
                        .items_center()
                        .children_with_response(|ui| {
                            ui.canvas(12, 20).pointer_events_none().paint(move |p| {
                                if !is_first {
                                    p.line((6.0, 0.0), (6.0, 7.0), 1.3, line_col);
                                }
                                if !is_last {
                                    p.line((6.0, 13.0), (6.0, 20.0), 1.3, line_col);
                                }
                                let r = 2.6;
                                p.rounded(
                                    Rect::new(6.0 - r, 10.0 - r, r * 2.0, r * 2.0),
                                    r,
                                    dot_col,
                                );
                            });
                            ui.icon(IconName::Sparkle)
                                .size(11.5)
                                .text_color(if is_thinking_live {
                                    t.accent
                                } else {
                                    t.muted_foreground
                                });
                            if let Some(secs) = thinking_secs {
                                ui.text(format_args!("思考 ({secs:.1}s)"))
                                    .text_size(12.0)
                                    .muted();
                            } else {
                                ui.text("思考").text_size(12.0).muted();
                            }
                            ui.text("·")
                                .text_size(12.0)
                                .text_color(t.muted_foreground.alpha(0.65));
                            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                                ui.text(preview.as_ref())
                                    .text_size(12.0)
                                    .muted()
                                    .truncate();
                            });
                        });
                    if row_resp.clicked() {
                        *action = Some(AiSidebarAction::ToggleReasoning(msg_id));
                    }
                    let reason_t = disclosure_open_progress(
                        ui,
                        ("ai_trace_reason_reveal", msg_id),
                        reasoning_expanded,
                        0.16,
                    );
                    if reasoning_expanded {
                        let box_h = estimate_reasoning_box_height(reasoning, is_thinking_live);
                        let cur_h = (box_h * (0.4 + 0.6 * reason_t)).max(24.0);
                        ui.row()
                            .w_fill()
                            .min_w(0)
                            .h(cur_h)
                            .overflow_hidden()
                            .pl(18)
                            .gap(8)
                            .opacity(0.35 + 0.65 * reason_t)
                            .children(|ui| {
                                ui.row().w(2).h(cur_h).rounded(1).bg(t.border_strong);
                                let mut r_scroll = ui
                                    .scroll()
                                    .w_fill()
                                    .min_w(0)
                                    .h(cur_h)
                                    .pr(6)
                                    .scrollbar_gutter();
                                if is_thinking_live {
                                    r_scroll = r_scroll.stick_to_end();
                                }
                                r_scroll.children(|ui| {
                                    ui.rich_text::<()>(|rt| {
                                        rt.text(reasoning);
                                    })
                                    .w_fill()
                                    .text_size(11.5)
                                    .line_height(17.5)
                                    .muted()
                                    .selectable();
                                });
                            });
                    }
                }

                for tc in tool_calls {
                    let is_first = row_cursor == 0;
                    let is_last = row_cursor + 1 == total_rows;
                    row_cursor += 1;
                    ui.key(("ai_tc", msg_id, tc.id.as_str()), |ui| {
                        show_trace_tool_row(ui, msg_id, tc, is_first, is_last, is_dark);
                    });
                }
            });
    };

    if needs_scroll {
        let mut trace_scroll = ui
            .scroll()
            .w_fill()
            .min_w(0)
            .max_h(260.0)
            .pr(4)
            .scrollbar_gutter();
        if is_streaming {
            trace_scroll = trace_scroll.stick_to_end();
        }
        trace_scroll.children(|ui| {
            render_rows(ui, action);
        });
    } else {
        render_rows(ui, action);
    }

    is_streaming && has_live_tool
}

fn show_trace_tool_row(
    ui: &mut Ui<'_>,
    msg_id: u64,
    tc: &AiToolCallStep,
    is_first: bool,
    is_last: bool,
    is_dark: bool,
) {
    let t = ui.theme();
    let (icon, verb, target) = tool_call_visual_parts(tc);
    let failed = tc.done && !tc.ok;
    let running = !tc.done;
    let detail_text = if !tc.output_detail.trim().is_empty() {
        tc.output_detail.as_str()
    } else if failed && !tc.output_preview.trim().is_empty() {
        tc.output_preview.as_str()
    } else {
        ""
    };
    let has_detail = tc.done && !detail_text.is_empty();
    let detail_key = ("ai_tc_detail", msg_id, tc.id.as_str());
    let detail_open = ui.local(detail_key, || false);
    let hover_bg = t.muted.alpha(if is_dark { 0.45 } else { 0.55 });
    let chip_bg = t.muted.alpha(if is_dark { 0.55 } else { 0.65 });
    let line_col = t.border_strong.alpha(0.65);
    let pulse = if running && t.motion > 0.0 {
        ui.request_repaint_after(Duration::from_millis(33));
        ((ui.elapsed().as_secs_f32() * 4.5).sin() + 1.0) * 0.5
    } else {
        0.5
    };
    let node_col = if running {
        t.accent
    } else if failed {
        t.danger
    } else {
        t.success
    };

    let (_, row_resp) = ui
        .row()
        .w_fill()
        .min_w(0)
        .px(4)
        .py(2)
        .gap(6)
        .rounded(6)
        .when(has_detail, |r| r.hover(|s| s.bg(hover_bg)))
        .items_center()
        .children_with_response(|ui| {
            // Vertical timeline node & connector rail
            ui.canvas(12, 20).pointer_events_none().paint(move |p| {
                if !is_first {
                    p.line((6.0, 0.0), (6.0, 7.0), 1.3, line_col);
                }
                if !is_last {
                    p.line((6.0, 13.0), (6.0, 20.0), 1.3, line_col);
                }
                if running {
                    let hr = 3.2 + pulse * 1.8;
                    p.rounded(
                        Rect::new(6.0 - hr, 10.0 - hr, hr * 2.0, hr * 2.0),
                        hr,
                        node_col.alpha(0.26 * (1.0 - pulse * 0.35)),
                    );
                }
                let r = if running { 2.7 } else { 2.5 };
                p.rounded(
                    Rect::new(6.0 - r, 10.0 - r, r * 2.0, r * 2.0),
                    r,
                    node_col.alpha(if running {
                        0.72 + 0.28 * pulse
                    } else {
                        0.88
                    }),
                );
            });

            ui.icon(icon).size(11.5).text_color(if failed {
                t.danger
            } else if running {
                t.accent
            } else {
                t.muted_foreground
            });
            ui.text(verb)
                .text_size(12.0)
                .when(!running, |tx| tx.muted());

            ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                if failed && !tc.output_preview.trim().is_empty() {
                    if target.is_empty() {
                        ui.text(tc.output_preview.as_str())
                            .text_size(11.5)
                            .text_color(t.danger)
                            .truncate();
                    } else {
                        ui.text(format_args!("{target} — {}", tc.output_preview))
                            .text_size(11.5)
                            .text_color(t.danger)
                            .truncate();
                    }
                } else if !target.is_empty() {
                    ui.row()
                        .max_w(360)
                        .min_w(0)
                        .overflow_hidden()
                        .px(5)
                        .py(1)
                        .rounded(4)
                        .bg(chip_bg)
                        .children(|ui| {
                            ui.text(target)
                                .font(cpui::FontKind::Mono)
                                .text_size(11.0)
                                .muted()
                                .truncate();
                        });
                }
            });
            if tc.done && tc.ok && !tc.output_preview.trim().is_empty() {
                ui.text(tc.output_preview.as_str())
                    .text_size(11.0)
                    .text_color(t.muted_foreground.alpha(0.75));
            }
            if has_detail {
                ui.icon(if detail_open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(11)
                .text_color(t.muted_foreground.alpha(0.65));
            }
        });

    if has_detail && row_resp.clicked() {
        ui.local_mut(detail_key, || false, |v| {
            *v = !detail_open;
        });
    }

    let detail_t = disclosure_open_progress(
        ui,
        ("ai_tc_detail_reveal", msg_id, tc.id.as_str()),
        detail_open && has_detail,
        0.16,
    );
    if detail_open && has_detail {
        ui.row()
            .w_fill()
            .min_w(0)
            .pl(22)
            .pr(4)
            .py(3)
            .opacity(0.35 + 0.65 * detail_t)
            .translate(0.0, -(1.0 - detail_t) * 4.0)
            .children(|ui| {
                ui.scroll()
                    .w_fill()
                    .max_h(220.0)
                    .px(9)
                    .py(7)
                    .rounded(7)
                    .bg(t.surface)
                    .border(1.0, t.border)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.rich_text::<()>(|rt| {
                            rt.text(detail_text);
                        })
                        .w_fill()
                        .text_size(11.0)
                        .line_height(16.0)
                        .when(failed, |tx| tx.text_color(t.danger))
                        .when(!failed, |tx| tx.muted())
                        .selectable();
                    });
            });
    }
}

fn show_agent_resources_popover(
    ui: &mut Ui<'_>,
    loaded_skills: &[floatsuite_core::agent_resources::AgentSkill],
    mcp_servers: &[crate::mcp_client::McpServerStatus],
    is_dark: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let sep_color = t.border;
    let ok_dot = Color::hex(0x22c55e);
    let err_dot = Color::hex(0xef4444);
    let muted_dot = if is_dark {
        Color::hex(0x64748b)
    } else {
        Color::hex(0x94a3b8)
    };

    ui.column().w(284).p(4).gap(7).children(|ui| {
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text("Agent 配置").text_size(12.0);
            ui.spacer();
            ui.text("~/.floatsuite/agents/")
                .text_size(10.5)
                .muted()
                .mono();
        });

        ui.scroll()
            .w_fill()
            .max_h(360)
            .scrollbar_gutter()
            .children(|ui| {
                ui.column().w_fill().min_w(0).gap(7).children(|ui| {
                    // 1) AGENTS.md
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .px(6)
                        .py(5)
                        .gap(8)
                        .rounded(6)
                        .items_center()
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            ui.icon(IconName::FileText).size(14).text_color(t.accent);
                            ui.column().w_fill().min_w(0).gap(1).children(|ui| {
                                ui.text("AGENTS.md").text_size(12.0);
                                ui.text("全局规则（自动叠加当前项目的 AGENTS.md）")
                                    .text_size(10.5)
                                    .muted()
                                    .truncate();
                            });
                            if ui
                                .button("编辑")
                                .small()
                                .ghost()
                                .aria_label("编辑全局 AGENTS.md")
                                .clicked()
                            {
                                *action = Some(AiSidebarAction::OpenAgentsMd);
                                ui.close_popover();
                            }
                        });

                    ui.row().w_fill().h(1).bg(sep_color);

                    // 2) Skills
                    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text(format_args!("Skills ({})", loaded_skills.len()))
                                .text_size(11.5);
                            ui.spacer();
                            if ui
                                .button("打开目录")
                                .icon(IconName::FolderOpen)
                                .small()
                                .ghost()
                                .aria_label("打开全局 Skills 目录")
                                .clicked()
                            {
                                *action = Some(AiSidebarAction::OpenSkillsDir);
                                ui.close_popover();
                            }
                        });
                        if loaded_skills.is_empty() {
                            ui.text("将技能放到 ~/.floatsuite/agents/skills/<name>/SKILL.md，对话可用 /skill:<name> 调用")
                                .text_size(10.5)
                                .muted();
                        } else {
                            ui.column().w_fill().min_w(0).gap(2).children(|ui| {
                                for skill in loaded_skills.iter().take(6) {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .overflow_hidden()
                                        .px(6)
                                        .py(3)
                                        .gap(6)
                                        .rounded(5)
                                        .items_center()
                                        .children(|ui| {
                                            ui.row()
                                                .max_w(136)
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(format_args!("/skill:{}", skill.name))
                                                        .text_size(11.0)
                                                        .mono()
                                                        .text_color(t.accent)
                                                        .truncate();
                                                });
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(&skill.description)
                                                        .text_size(10.5)
                                                        .muted()
                                                        .truncate();
                                                });
                                        });
                                }
                                if loaded_skills.len() > 6 {
                                    ui.text(format_args!(
                                        "… 及其他 {} 个技能",
                                        loaded_skills.len() - 6
                                    ))
                                    .text_size(10.5)
                                    .muted()
                                    .mx(6);
                                }
                            });
                        }
                    });

                    ui.row().w_fill().h(1).bg(sep_color);

                    // 3) MCP Servers
                    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            let connected_cnt = mcp_servers
                                .iter()
                                .filter(|s| s.enabled && s.connected)
                                .count();
                            ui.text(format_args!("MCP ({connected_cnt}/{})", mcp_servers.len()))
                                .text_size(11.5);
                            ui.spacer();
                            if ui
                                .button("刷新 MCP")
                                .icon(IconName::Refresh)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("重新连接所有 MCP 服务")
                                .tooltip("重新加载 mcp.json 并刷新 MCP 工具列表")
                                .clicked()
                            {
                                *action = Some(AiSidebarAction::RefreshMcp);
                            }
                            if ui
                                .button("mcp.json")
                                .icon(IconName::Settings)
                                .small()
                                .ghost()
                                .aria_label("编辑全局 mcp.json")
                                .clicked()
                            {
                                *action = Some(AiSidebarAction::OpenMcpJson);
                                ui.close_popover();
                            }
                        });
                        if mcp_servers.is_empty() {
                            ui.text("在 ~/.floatsuite/agents/mcp.json 配置 stdio 或 HTTP MCP 服务")
                                .text_size(10.5)
                                .muted();
                        } else {
                            ui.column().w_fill().min_w(0).gap(3).children(|ui| {
                                for srv in mcp_servers.iter().take(8) {
                                    let dot = if !srv.enabled {
                                        muted_dot
                                    } else if srv.connected {
                                        ok_dot
                                    } else {
                                        err_dot
                                    };
                                    let status_text = if !srv.enabled {
                                        "已禁用".to_owned()
                                    } else if srv.connected {
                                        format!("{} 工具", srv.tool_count)
                                    } else {
                                        srv.error
                                            .as_deref()
                                            .unwrap_or("未连接")
                                            .to_owned()
                                    };
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .overflow_hidden()
                                        .px(6)
                                        .py(3)
                                        .gap(6)
                                        .rounded(5)
                                        .items_center()
                                        .children(|ui| {
                                            ui.row().w(7).h(7).rounded(99).bg(dot);
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(&srv.name)
                                                        .text_size(11.0)
                                                        .mono()
                                                        .truncate();
                                                });
                                            ui.row()
                                                .max_w(136)
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(&status_text)
                                                        .text_size(10.5)
                                                        .muted()
                                                        .truncate();
                                                });
                                        });
                                }
                            });
                        }
                    });
                });
            });
    });
}

fn show_sessions_popover(
    ui: &mut Ui<'_>,
    sessions: &[floatsuite_core::chat_store::AiSessionSummary],
    active_session_id: Option<i64>,
    is_dark: bool,
    is_main_tab: bool,
    action: &mut Option<AiSidebarAction>,
) {
    let t = ui.theme();
    let confirm_key = ("ai_confirm_del_sess", 0u8);
    let mut confirm_delete_sid = ui.local(confirm_key, || Option::<i64>::None);
    ui.column().w(260).p(2).gap(5).children(|ui| {
        ui.row().w_fill().gap(4).items_center().children(|ui| {
            ui.text(format_args!("历史会话 ({})", sessions.len()))
                .text_size(12.0);
            ui.spacer();
            if ui
                .button("新会话")
                .icon(IconName::Plus)
                .small()
                .ghost()
                .aria_label("从历史弹窗新建会话")
                .clicked()
            {
                *action = Some(if is_main_tab {
                    AiSidebarAction::NewSessionTab
                } else {
                    AiSidebarAction::NewSession
                });
                confirm_delete_sid = None;
                ui.close_popover();
            }
        });

        if sessions.is_empty() {
            ui.text("暂无历史会话，发送消息后会自动保存")
                .text_size(11.0)
                .muted()
                .mx(4)
                .my(6);
        } else {
            let active_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.11 });
            let render_sess_row =
                |ui: &mut Ui<'_>,
                 sess: &floatsuite_core::chat_store::AiSessionSummary,
                 confirm_delete_sid: &mut Option<i64>,
                 action: &mut Option<AiSidebarAction>| {
                    let is_active = active_session_id == Some(sess.id);
                    let sid = sess.id;
                    let confirming_this = *confirm_delete_sid == Some(sid);
                    ui.key(("ai-sess-item", sid), |ui| {
                        ui.row()
                            .w_fill()
                            .h(30)
                            .px(6)
                            .gap(4)
                            .rounded(6)
                            .items_center()
                            .when(is_active, |r| r.bg(active_bg))
                            .when(!is_active, |r| r.hover(|s| s.bg(t.muted)))
                            .children(|ui| {
                                let pick = ui
                                    .row()
                                    .w_fill()
                                    .min_w(0)
                                    .h_fill()
                                    .gap(5)
                                    .items_center()
                                    .children_with_response(|ui| {
                                        ui.text(if is_active { "✓" } else { " " })
                                            .text_size(11.0)
                                            .text_color(t.accent);
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(sess.title.as_str())
                                                    .text_size(11.5)
                                                    .when(is_active, |tx| {
                                                        tx.text_color(t.accent)
                                                    })
                                                    .truncate();
                                            });
                                        if !confirming_this {
                                            ui.text(format_args!("{} 条", sess.message_count))
                                                .text_size(10.0)
                                                .tabular_nums(true)
                                                .muted();
                                        }
                                    })
                                    .1;
                                if pick.clicked() && !confirming_this {
                                    *action = Some(AiSidebarAction::SelectSession(sid));
                                    *confirm_delete_sid = None;
                                    ui.close_popover();
                                }
                                if confirming_this {
                                    if ui
                                        .button("确认删除")
                                        .small()
                                        .danger()
                                        .aria_label(format_args!(
                                            "确认删除历史会话 {}",
                                            sess.title
                                        ))
                                        .clicked()
                                    {
                                        *confirm_delete_sid = None;
                                        *action = Some(AiSidebarAction::DeleteSession(sid));
                                    }
                                    with_chrome_icons(ui, |ui| {
                                        if ui
                                            .button("取消删除")
                                            .icon(IconName::Close)
                                            .icon_only()
                                            .small()
                                            .ghost()
                                            .aria_label("取消删除历史会话")
                                            .tooltip("取消")
                                            .clicked()
                                        {
                                            *confirm_delete_sid = None;
                                        }
                                    });
                                } else {
                                    with_chrome_icons(ui, |ui| {
                                        if ui
                                            .button("删除会话")
                                            .icon(IconName::Close)
                                            .icon_only()
                                            .small()
                                            .ghost()
                                            .aria_label(format_args!(
                                                "删除历史会话 {}",
                                                sess.title
                                            ))
                                            .tooltip("删除此历史会话")
                                            .clicked()
                                        {
                                            *confirm_delete_sid = Some(sid);
                                        }
                                    });
                                }
                            });
                    });
                };

            if sessions.len() > 20 {
                let list_h = (sessions.len() as f32 * 32.0).min(260.0);
                ui.list(sessions.len())
                    .row_height(32.0)
                    .w(Sizing::FILL)
                    .h(list_h)
                    .scrollbar_gutter()
                    .show(|ui, idx| {
                        ui.column().w_fill().h(32).pb(2).children(|ui| {
                            render_sess_row(
                                ui,
                                &sessions[idx],
                                &mut confirm_delete_sid,
                                action,
                            );
                        });
                    });
            } else {
                ui.scroll()
                    .w_fill()
                    .max_h(260)
                    .scrollbar_gutter()
                    .children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            for sess in sessions {
                                render_sess_row(ui, sess, &mut confirm_delete_sid, action);
                            }
                        });
                    });
            }
        }
    });
    ui.local_mut(confirm_key, || Option::<i64>::None, |slot| {
        *slot = confirm_delete_sid;
    });
}

#[derive(Default)]
struct MentionPopupState {
    selected: usize,
    last_query: String,
    dismissed_input: Option<String>,
}

#[derive(Default, Clone)]
struct SlashPopupState {
    selected: usize,
    last_query: String,
    dismissed_input: Option<String>,
    force_open: bool,
}

struct SlashCandidate {
    insert_text: String,
    display_cmd: String,
    description: String,
    badge: &'static str,
    is_skill: bool,
}

/// Detects an active trailing `/<query>` token at the start of input or after any whitespace
/// (supporting multiple `/skill:<name>` tokens in one prompt while avoiding false triggers on
/// paths/URLs containing a second `/`).
fn active_slash_query(input: &str) -> Option<(usize, &str)> {
    if input.is_empty() || input.chars().next_back().is_some_and(char::is_whitespace) {
        return None;
    }
    let token_start = input
        .rfind(char::is_whitespace)
        .map_or(0, |idx| idx + input[idx..].chars().next().map_or(1, char::len_utf8));
    let tail = &input[token_start..];
    let after_slash = tail.strip_prefix('/')?;
    if after_slash.contains('/') {
        return None;
    }
    Some((token_start, after_slash))
}

/// Detects ALL `/skill:<name>` tokens in the composer (deduplicated by lowercase skill name),
/// returning `(start_byte, token_end_byte, skill_name, has_trailing_whitespace)` in source order.
fn detect_skill_tokens(input: &str) -> Vec<(usize, usize, &str, bool)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (start, end, raw_name) in floatsuite_core::agent_resources::find_skill_command_tokens(input)
    {
        if !seen.insert(raw_name.to_ascii_lowercase()) {
            continue;
        }
        let has_trailing = input[end..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        out.push((start, end, raw_name, has_trailing));
    }
    out
}

/// Removes a specific `/skill:<name>` token byte range cleanly while preserving surrounding text.
fn strip_skill_token_range(input: &mut String, start: usize, mut end: usize) {
    if start >= end
        || end > input.len()
        || !input.is_char_boundary(start)
        || !input.is_char_boundary(end)
    {
        return;
    }
    if input[end..].starts_with("\r\n") {
        end += 2;
    } else if input[end..].starts_with('\n') || input[end..].starts_with(' ') {
        end += 1;
    }
    input.replace_range(start..end, "");
}

/// Inserts a `/skill:<name>` token cleanly after any existing leading `/skill:...` tokens without
/// overwriting previously selected skills (skips if the same skill is already present).
fn append_skill_token_dedup(input: &mut String, insert_text: &str) {
    let wanted_name = insert_text
        .strip_prefix("/skill:")
        .unwrap_or(insert_text)
        .trim();
    if detect_skill_tokens(input)
        .iter()
        .any(|(_, _, n, _)| n.eq_ignore_ascii_case(wanted_name))
    {
        return;
    }
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        *input = format!("{insert_text} ");
        return;
    }
    // Find the end of the contiguous leading `/skill:...` prefix so new skills group together.
    let mut insert_pos = input.len() - trimmed.len();
    for (start, end, _, _) in detect_skill_tokens(input) {
        if input[insert_pos..start].trim().is_empty() {
            insert_pos = end;
        } else {
            break;
        }
    }
    if insert_pos == input.len() - trimmed.len() {
        input.insert_str(insert_pos, &format!("{insert_text}\n"));
    } else {
        input.insert_str(insert_pos, &format!(" {insert_text}"));
        let after = insert_pos + 1 + insert_text.len();
        if after == input.len()
            || !input[after..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            input.insert(after, ' ');
        }
    }
}

/// Collects and fuzzy-ranks available Agent Skills (`/skill:<name>`) and built-in slash commands
/// (`/compact`) for the AI composer `/` popup.
fn collect_slash_candidates(
    skills: &[floatsuite_core::agent_resources::AgentSkill],
    query: &str,
    max_items: usize,
) -> Vec<SlashCandidate> {
    let q_low = query.trim().to_ascii_lowercase();
    let skill_only_sub = q_low.strip_prefix("skill:");
    let mut scored: Vec<(i32, SlashCandidate)> = Vec::new();

    for skill in skills {
        let badge = match skill.source {
            floatsuite_core::agent_resources::SkillSource::Project => "工作区",
            floatsuite_core::agent_resources::SkillSource::User => "全局",
        };
        let insert_text = format!("/skill:{}", skill.name);
        let cmd_no_slash = format!("skill:{}", skill.name);
        let score = if q_low.is_empty() {
            if matches!(
                skill.source,
                floatsuite_core::agent_resources::SkillSource::Project
            ) {
                20
            } else {
                10
            }
        } else if let Some(sub) = skill_only_sub {
            if sub.is_empty() {
                40
            } else if let Some((s, _)) = fuzzy_match_path(sub, &skill.name) {
                let exact_bonus = if skill.name.to_ascii_lowercase().contains(sub) {
                    50
                } else {
                    0
                };
                s + 40 + exact_bonus
            } else if skill.description.to_ascii_lowercase().contains(sub) {
                15
            } else {
                continue;
            }
        } else if let Some((s, _)) = fuzzy_match_path(&q_low, &skill.name) {
            let exact_bonus = if skill.name.to_ascii_lowercase().contains(&q_low) {
                50
            } else {
                0
            };
            s + 35 + exact_bonus
        } else if let Some((s, _)) = fuzzy_match_path(&q_low, &cmd_no_slash) {
            s + 20
        } else if skill.description.to_ascii_lowercase().contains(&q_low) {
            10
        } else {
            continue;
        };
        scored.push((
            score,
            SlashCandidate {
                display_cmd: insert_text.clone(),
                insert_text,
                description: skill.description.clone(),
                badge,
                is_skill: true,
            },
        ));
    }

    // Built-in `/btw` & `/compact` slash commands (excluded once user specifically typed `/skill:...`)
    if skill_only_sub.is_none() {
        let btw_score = if q_low.is_empty() {
            Some(6)
        } else if let Some((s, _)) = fuzzy_match_path(&q_low, "btw") {
            Some(s + 26)
        } else if "临时提问弹窗旁路".contains(q_low.as_str()) {
            Some(12)
        } else {
            None
        };
        if let Some(score) = btw_score {
            scored.push((
                score,
                SlashCandidate {
                    insert_text: "/btw ".to_owned(),
                    display_cmd: "/btw".to_owned(),
                    description: "弹窗临时提问（复用当前上下文，不写入对话历史）".to_owned(),
                    badge: "命令",
                    is_skill: false,
                },
            ));
        }

        let compact_score = if q_low.is_empty() {
            Some(5)
        } else if let Some((s, _)) = fuzzy_match_path(&q_low, "compact") {
            Some(s + 25)
        } else if "压缩当前对话上下文".contains(q_low.as_str()) {
            Some(10)
        } else {
            None
        };
        if let Some(score) = compact_score {
            scored.push((
                score,
                SlashCandidate {
                    insert_text: "/compact".to_owned(),
                    display_cmd: "/compact".to_owned(),
                    description: "压缩当前对话上下文，释放 Token 空间".to_owned(),
                    badge: "命令",
                    is_skill: false,
                },
            ));
        }
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.display_cmd.cmp(&b.1.display_cmd))
    });
    scored.truncate(max_items);
    scored.into_iter().map(|(_, c)| c).collect()
}

struct MentionCandidate {
    full_path: PathBuf,
    insert_path: String,
    file_name: String,
    dir_label: String,
    is_global: bool,
    is_dir: bool,
}

fn mention_folder_icon(insert_path: &str) -> IconName {
    let trimmed = insert_path.trim_end_matches('/');
    if trimmed == ".floatsuite/site" || trimmed.starts_with(".floatsuite/site/") {
        IconName::Globe
    } else if trimmed == ".floatsuite/data" || trimmed.starts_with(".floatsuite/data/") {
        IconName::Database
    } else if trimmed == ".floatsuite/chat" {
        IconName::MessageSquare
    } else if trimmed == ".floatsuite/plugins"
        || trimmed == "~/.floatsuite/plugins"
        || trimmed.ends_with(".plugin")
    {
        IconName::Plug
    } else {
        IconName::Folder
    }
}

/// Detects an active trailing `@<query>` token at the end of the AI composer input.
fn active_mention_query(input: &str) -> Option<(usize, &str)> {
    if input.is_empty() || input.chars().next_back().is_some_and(char::is_whitespace) {
        return None;
    }
    let token_start = input
        .rfind(char::is_whitespace)
        .map_or(0, |idx| idx + input[idx..].chars().next().map_or(1, char::len_utf8));
    let tail = &input[token_start..];
    let rel_at = tail.rfind('@')?;
    let at_idx = token_start + rel_at;
    let prev_ok = if at_idx == 0 {
        true
    } else {
        input[..at_idx]
            .chars()
            .next_back()
            .is_some_and(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '(' | '[' | '{' | '"' | '\'' | '，' | '、' | '：' | '；' | '（' | '【'
                    )
            })
    };
    if !prev_ok {
        return None;
    }
    Some((at_idx, &input[at_idx + 1..]))
}

fn remove_file_mention_from_input(input: &mut String, target_path: &str) {
    let quoted = format!("@\"{target_path}\"");
    let bare = format!("@{target_path}");
    for pat in [&quoted, &bare] {
        if let Some(pos) = input.find(pat.as_str()) {
            let mut end = pos + pat.len();
            if input[end..].starts_with(' ') {
                end += 1;
            }
            input.replace_range(pos..end, "");
            return;
        }
    }
}

fn is_binary_mention_path(path: &FsPath) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "db" | "sqlite"
                    | "sqlite3"
                    | "flow"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "ico"
                    | "bmp"
                    | "pdf"
                    | "zip"
                    | "tar"
                    | "gz"
                    | "bz2"
                    | "xz"
                    | "7z"
                    | "rar"
                    | "woff"
                    | "woff2"
                    | "ttf"
                    | "eot"
                    | "mp4"
                    | "mp3"
                    | "wasm"
                    | "exe"
                    | "dll"
                    | "so"
                    | "dylib"
            )
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SkillsFingerprint {
    ptr: usize,
    len: usize,
    first_hash: u64,
    last_hash: u64,
}

fn compute_skills_fingerprint(
    skills: &[floatsuite_core::agent_resources::AgentSkill],
) -> SkillsFingerprint {
    let hash_skill = |s: &floatsuite_core::agent_resources::AgentSkill| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.name.hash(&mut h);
        s.description.hash(&mut h);
        (matches!(
            s.source,
            floatsuite_core::agent_resources::SkillSource::Project
        ))
        .hash(&mut h);
        h.finish()
    };
    SkillsFingerprint {
        ptr: skills.as_ptr() as usize,
        len: skills.len(),
        first_hash: skills.first().map(hash_skill).unwrap_or(0),
        last_hash: skills.last().map(hash_skill).unwrap_or(0),
    }
}

#[derive(Default)]
struct SlashCandidatesCache {
    valid: bool,
    skills_fp: SkillsFingerprint,
    query: String,
    max_items: usize,
    results: Arc<Vec<SlashCandidate>>,
}

fn get_or_collect_slash_candidates_cached(
    ui: &mut Ui<'_>,
    is_main_tab: bool,
    skills: &[floatsuite_core::agent_resources::AgentSkill],
    query: &str,
    max_items: usize,
) -> Arc<Vec<SlashCandidate>> {
    let fp = compute_skills_fingerprint(skills);
    ui.local_mut(
        ("ai_slash_candidates_cache", is_main_tab),
        SlashCandidatesCache::default,
        |cache| {
            if !cache.valid
                || cache.skills_fp != fp
                || cache.max_items != max_items
                || cache.query != query
            {
                cache.skills_fp = fp;
                cache.query.clear();
                cache.query.push_str(query);
                cache.max_items = max_items;
                cache.results = Arc::new(collect_slash_candidates(skills, query, max_items));
                cache.valid = true;
            }
            Arc::clone(&cache.results)
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TreeSliceFingerprint {
    ptr: usize,
    len: usize,
    first_hash: u64,
    last_hash: u64,
}

fn hash_tree_node_shallow(node: &FileTreeNode) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    node.path.hash(&mut h);
    node.is_dir.hash(&mut h);
    (node.children.as_ptr() as usize).hash(&mut h);
    node.children.len().hash(&mut h);
    if let Some(first) = node.children.first() {
        first.path.hash(&mut h);
        first.is_dir.hash(&mut h);
        first.children.len().hash(&mut h);
    }
    if let Some(last) = node.children.last() {
        last.path.hash(&mut h);
        last.is_dir.hash(&mut h);
        last.children.len().hash(&mut h);
    }
    h.finish()
}

fn compute_tree_slice_fp(nodes: &[FileTreeNode]) -> TreeSliceFingerprint {
    TreeSliceFingerprint {
        ptr: nodes.as_ptr() as usize,
        len: nodes.len(),
        first_hash: nodes.first().map(hash_tree_node_shallow).unwrap_or(0),
        last_hash: nodes.last().map(hash_tree_node_shallow).unwrap_or(0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct MentionCorpusFingerprint {
    ws_root_hash: u64,
    global_root_hash: u64,
    file_tree: TreeSliceFingerprint,
    floatsuite_tree: TreeSliceFingerprint,
    global_tree: TreeSliceFingerprint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct OpenFilesFingerprint {
    open_tabs_len: usize,
    open_files_len: usize,
    paths_xor_hash: u64,
}

fn compute_mention_fingerprints(
    app: &FloatSuiteApp,
) -> (MentionCorpusFingerprint, OpenFilesFingerprint) {
    let hash_path = |p: &FsPath| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.hash(&mut h);
        h.finish()
    };
    let corpus_fp = MentionCorpusFingerprint {
        ws_root_hash: app
            .workspace
            .as_ref()
            .map(|ws| hash_path(ws.root.as_path()))
            .unwrap_or(0),
        global_root_hash: hash_path(app.global_dir.root.as_path()),
        file_tree: compute_tree_slice_fp(&app.file_tree),
        floatsuite_tree: compute_tree_slice_fp(&app.floatsuite_tree),
        global_tree: compute_tree_slice_fp(&app.global_tree),
    };
    let mut paths_xor_hash: u64 = 0;
    let mut open_files_len = 0usize;
    for f in app.files.values() {
        if !f.is_scratch {
            open_files_len += 1;
            paths_xor_hash ^= hash_path(f.path.as_path());
        }
    }
    let open_fp = OpenFilesFingerprint {
        open_tabs_len: app.tabs.len(),
        open_files_len,
        paths_xor_hash,
    };
    (corpus_fp, open_fp)
}

struct MentionCorpusEntry {
    full_path: PathBuf,
    insert_path: String,
    is_global: bool,
    is_dir: bool,
}

#[derive(Default)]
struct MentionCandidatesCache {
    corpus_valid: bool,
    corpus_fp: MentionCorpusFingerprint,
    corpus: Vec<MentionCorpusEntry>,
    ranked_valid: bool,
    open_fp: OpenFilesFingerprint,
    query: String,
    max_items: usize,
    ranked: Arc<Vec<MentionCandidate>>,
}

fn build_mention_corpus(app: &FloatSuiteApp) -> Vec<MentionCorpusEntry> {
    let Some(ws) = app.workspace.as_ref() else {
        return Vec::new();
    };
    let ws_root = ws.root.as_path();
    let history_db = ws.history_db_path();
    let stream_proxy = ws.stream_proxy_path();
    let global_root = app.global_dir.root.as_path();

    let mut raw: Vec<MentionCorpusEntry> = Vec::new();

    fn walk_workspace(
        nodes: &[FileTreeNode],
        ws_root: &FsPath,
        history_db: &FsPath,
        stream_proxy: &FsPath,
        out: &mut Vec<MentionCorpusEntry>,
    ) {
        for node in nodes {
            if node.is_dir {
                let name = node
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if matches!(name, ".git" | "node_modules" | "target" | ".venv" | "__pycache__") {
                    continue;
                }
                if let Ok(rel_path) = node.path.strip_prefix(ws_root) {
                    let rel = rel_path.to_string_lossy().replace('\\', "/");
                    if !rel.is_empty() {
                        out.push(MentionCorpusEntry {
                            full_path: node.path.clone(),
                            insert_path: format!("{rel}/"),
                            is_global: false,
                            is_dir: true,
                        });
                    }
                }
                walk_workspace(&node.children, ws_root, history_db, stream_proxy, out);
            } else if node.path != history_db
                && node.path != stream_proxy
                && !is_binary_mention_path(&node.path)
            {
                let rel = node
                    .path
                    .strip_prefix(ws_root)
                    .unwrap_or(&node.path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(MentionCorpusEntry {
                    full_path: node.path.clone(),
                    insert_path: rel,
                    is_global: false,
                    is_dir: false,
                });
            }
        }
    }

    fn walk_global_allowed(
        nodes: &[FileTreeNode],
        global_root: &FsPath,
        out: &mut Vec<MentionCorpusEntry>,
    ) {
        for node in nodes {
            if node.is_dir {
                if let Ok(rel_path) = node.path.strip_prefix(global_root) {
                    let rel = rel_path.to_string_lossy().replace('\\', "/");
                    let allowed_dir = rel == "docs"
                        || rel.starts_with("docs/")
                        || rel == "plugins"
                        || rel.starts_with("plugins/")
                        || rel == "agents/skills"
                        || rel.starts_with("agents/skills/");
                    if allowed_dir {
                        out.push(MentionCorpusEntry {
                            full_path: node.path.clone(),
                            insert_path: format!("~/.floatsuite/{rel}/"),
                            is_global: true,
                            is_dir: true,
                        });
                    }
                }
                walk_global_allowed(&node.children, global_root, out);
            } else if let Ok(rel_path) = node.path.strip_prefix(global_root) {
                let rel = rel_path.to_string_lossy().replace('\\', "/");
                let allowed = rel == "agents/AGENTS.md"
                    || rel.starts_with("agents/skills/")
                    || rel.starts_with("docs/")
                    || rel.starts_with("plugins/");
                if allowed {
                    out.push(MentionCorpusEntry {
                        full_path: node.path.clone(),
                        insert_path: format!("~/.floatsuite/{rel}"),
                        is_global: true,
                        is_dir: false,
                    });
                }
            }
        }
    }

    walk_workspace(
        &app.file_tree,
        ws_root,
        &history_db,
        &stream_proxy,
        &mut raw,
    );
    walk_workspace(
        &app.floatsuite_tree,
        ws_root,
        &history_db,
        &stream_proxy,
        &mut raw,
    );
    walk_global_allowed(&app.global_tree, global_root, &mut raw);
    raw
}

fn rank_mention_candidates_from_corpus(
    corpus: &[MentionCorpusEntry],
    app: &FloatSuiteApp,
    query: &str,
    max_items: usize,
) -> Vec<MentionCandidate> {
    let open_paths: std::collections::HashSet<&FsPath> = app
        .files
        .values()
        .filter(|f| !f.is_scratch)
        .map(|f| f.path.as_path())
        .collect();

    let mut scored: Vec<(i32, usize)> = Vec::new();
    for (idx, entry) in corpus.iter().enumerate() {
        let base_score = if query.is_empty() {
            0
        } else if let Some((s, _)) = fuzzy_match_path(query, &entry.insert_path) {
            s
        } else {
            continue;
        };
        let mut score = base_score;
        if open_paths.contains(entry.full_path.as_path()) {
            score += 25;
        }
        if !entry.is_global {
            score += 10;
        }
        scored.push((score, idx));
    }

    scored.sort_by(|a, b| {
        let ea = &corpus[a.1];
        let eb = &corpus[b.1];
        b.0.cmp(&a.0)
            .then_with(|| ea.insert_path.len().cmp(&eb.insert_path.len()))
            .then_with(|| ea.insert_path.cmp(&eb.insert_path))
    });
    scored.dedup_by(|a, b| corpus[a.1].insert_path == corpus[b.1].insert_path);
    scored.truncate(max_items);

    scored
        .into_iter()
        .map(|(_, idx)| {
            let entry = &corpus[idx];
            let trimmed = entry.insert_path.trim_end_matches('/');
            let (dir_label, base_name) = match trimmed.rsplit_once('/') {
                Some((dir, name)) => (dir.to_owned(), name.to_owned()),
                None => (String::new(), trimmed.to_owned()),
            };
            let file_name = if entry.is_dir {
                format!("{base_name}/")
            } else {
                base_name
            };
            MentionCandidate {
                full_path: entry.full_path.clone(),
                insert_path: entry.insert_path.clone(),
                file_name,
                dir_label,
                is_global: entry.is_global,
                is_dir: entry.is_dir,
            }
        })
        .collect()
}

/// Memoizes both the flattened workspace `@mention` corpus and the ranked top-N results inside
/// `ui.local_mut` keyed by an O(1) tree + open-tabs + query fingerprint so idle, hover, and ↑/↓
/// keyboard navigation frames do zero recursive tree walks and zero re-sorting.
fn get_or_collect_mention_candidates_cached(
    ui: &mut Ui<'_>,
    is_main_tab: bool,
    app: &FloatSuiteApp,
    query: &str,
    max_items: usize,
) -> Arc<Vec<MentionCandidate>> {
    let (corpus_fp, open_fp) = compute_mention_fingerprints(app);
    ui.local_mut(
        ("ai_mention_candidates_cache", is_main_tab),
        MentionCandidatesCache::default,
        |cache| {
            let corpus_changed = !cache.corpus_valid || cache.corpus_fp != corpus_fp;
            if corpus_changed {
                cache.corpus = build_mention_corpus(app);
                cache.corpus_fp = corpus_fp;
                cache.corpus_valid = true;
                cache.ranked_valid = false;
            }
            if !cache.ranked_valid
                || cache.open_fp != open_fp
                || cache.max_items != max_items
                || cache.query != query
            {
                cache.open_fp = open_fp;
                cache.query.clear();
                cache.query.push_str(query);
                cache.max_items = max_items;
                cache.ranked = Arc::new(rank_mention_candidates_from_corpus(
                    &cache.corpus,
                    app,
                    query,
                    max_items,
                ));
                cache.ranked_valid = true;
            }
            Arc::clone(&cache.ranked)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::App;
    use cpui_test::{Harness, Role, Setup};

    struct WaveTestApp {
        tps: Option<u32>,
    }

    impl App for WaveTestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let is_dark = ui.theme().is_dark();
            let surface_bg = sidebar_bg(is_dark);
            ui.column().fill().bg(surface_bg).children(|ui| {
                show_live_streaming_wave(
                    ui,
                    1,
                    self.tps,
                    true,
                    Some("正在分析请求头结构"),
                    surface_bg,
                    is_dark,
                );
            });
        }
    }

    #[test]
    fn live_streaming_wave_omits_middot_without_tps_and_shows_with_tps() {
        let mut h = Harness::with(Setup::new().size(420, 80), WaveTestApp { tps: None });
        h.frame();
        assert!(
            h.find(Role::Label, "·").is_none(),
            "thinking ticker should not render an orphaned middot when tokens_per_sec is None"
        );
        h.app.tps = Some(48);
        h.frame();
        assert!(
            h.find(Role::Label, "·").is_some(),
            "thinking ticker should render middot separator when tokens_per_sec is Some"
        );
    }
}



