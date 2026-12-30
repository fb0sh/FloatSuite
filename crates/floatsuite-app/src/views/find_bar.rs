//! Winc-style floating in-file Find & Replace bar anchored top-right inside any code/HTTP editor.

use cpui::{Color, IconName, Key, Rect, Ui};
use floatsuite_core::search::{CompiledMatcher, SearchQuery, find_all_matches, is_word_char};

use crate::state::{EditorSnapshot, FileTabState};
use crate::views::{card_border, chrome_icon};

/// Preferred Winc width of the floating Find & Replace bar (clamped to available editor width).
pub const FIND_BAR_WIDTH: f32 = 512.0;
/// Approximate height of single-row (Find only) bar for occlusion-aware scroll centering.
pub const FIND_BAR_HEIGHT_SINGLE: f32 = 42.0;
/// Approximate height of double-row (Find + Replace) bar for occlusion-aware scroll centering.
pub const FIND_BAR_HEIGHT_DOUBLE: f32 = 78.0;

const MAX_UNDO_HISTORY: usize = 200;

/// Result returned by [`show_find_bar`] so the host editor can update dirty state and viewport.
#[derive(Debug, Default)]
pub struct FindBarOutcome {
    pub edited: bool,
    pub navigated: bool,
    pub closed: bool,
    pub focused_any: bool,
}

/// Smartly seeds `file.find.query` from a single-line selection (<200 bytes) or the identifier
/// under the cursor; preserves the existing query when neither applies.
pub fn seed_find_query(file: &mut FileTabState) {
    let content = &file.content;
    let (s, e) = if file.anchor <= file.cursor {
        (file.anchor, file.cursor)
    } else {
        (file.cursor, file.anchor)
    };
    if e > s && e - s < 200 {
        let sel = &content[s..e];
        if !sel.contains('\n') && !sel.contains('\r') {
            file.find.query = sel.to_owned();
            file.find.cache_valid = false;
            return;
        }
    }
    // Fall back to word under cursor
    let pos = file.cursor.min(content.len());
    if let Some((ws, we)) = word_at_byte(content, pos)
        && we > ws
        && we - ws < 200
    {
        file.find.query = content[ws..we].to_owned();
        file.find.cache_valid = false;
    }
}

fn word_at_byte(content: &str, pos: usize) -> Option<(usize, usize)> {
    if content.is_empty() {
        return None;
    }
    let mut cur = pos.min(content.len());
    let at_word = cur < content.len()
        && content[cur..].chars().next().is_some_and(is_word_char);
    if !at_word {
        if cur == 0 {
            return None;
        }
        let mut prev = cur - 1;
        while prev > 0 && !content.is_char_boundary(prev) {
            prev -= 1;
        }
        if !content[prev..cur].chars().next().is_some_and(is_word_char) {
            return None;
        }
        cur = prev;
    }
    let mut start = cur;
    while start > 0 {
        let mut p = start - 1;
        while p > 0 && !content.is_char_boundary(p) {
            p -= 1;
        }
        if content[p..start].chars().next().is_some_and(is_word_char) {
            start = p;
        } else {
            break;
        }
    }
    let mut end = cur;
    while end < content.len() {
        let Some(ch) = content[end..].chars().next() else {
            break;
        };
        if is_word_char(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    (end > start).then_some((start, end))
}

/// Ensures `file.find.matches` & `file.find.error` are synchronized with the current buffer and
/// query flags, skipping work in O(1) when unchanged.
pub fn sync_find_matches(file: &mut FileTabState, content_fp: (usize, u64)) {
    let flags = (
        file.find.case_sensitive,
        file.find.whole_word,
        file.find.regex,
    );
    if file.find.cache_valid
        && file.find.cache_fp == content_fp
        && file.find.cache_query == file.find.query
        && file.find.cache_flags == flags
    {
        return;
    }
    file.find.cache_fp = content_fp;
    file.find.cache_query = file.find.query.clone();
    file.find.cache_flags = flags;
    file.find.cache_valid = true;

    if file.find.query.is_empty() {
        file.find.matches.clear();
        file.find.current = None;
        file.find.error = None;
        return;
    }

    let query = SearchQuery {
        pattern: file.find.query.clone(),
        case_sensitive: file.find.case_sensitive,
        whole_word: file.find.whole_word,
        is_regex: file.find.regex,
        ..SearchQuery::default()
    };
    match CompiledMatcher::compile(&query) {
        Ok(matcher) => {
            file.find.error = None;
            file.find.matches = find_all_matches(&file.content, &matcher);
            if file.find.matches.is_empty() {
                file.find.current = None;
            } else {
                // Pick the match overlapping or immediately following the current selection start.
                let origin = file.anchor.min(file.cursor);
                let idx = file
                    .find
                    .matches
                    .iter()
                    .position(|r| r.start >= origin || (r.start <= origin && r.end >= origin))
                    .unwrap_or(0);
                file.find.current = Some(idx);
            }
        }
        Err(err) => {
            file.find.matches.clear();
            file.find.current = None;
            file.find.error = Some(err);
        }
    }
}

/// Moves to the next (`delta > 0`) or previous (`delta < 0`) match, selecting it in `file`.
pub fn step_find_match(file: &mut FileTabState, delta: i8) -> bool {
    let total = file.find.matches.len();
    if total == 0 {
        return false;
    }
    let next_idx = match file.find.current {
        Some(cur) => {
            let cur = cur.min(total - 1);
            if delta >= 0 {
                (cur + 1) % total
            } else {
                (cur + total - 1) % total
            }
        }
        None => {
            let origin = file.anchor.min(file.cursor);
            if delta >= 0 {
                file.find
                    .matches
                    .iter()
                    .position(|r| r.start >= origin)
                    .unwrap_or(0)
            } else {
                file.find
                    .matches
                    .iter()
                    .rposition(|r| r.start < origin)
                    .unwrap_or(total - 1)
            }
        }
    };
    file.find.current = Some(next_idx);
    select_current_match(file);
    file.find.pending_reveal_current = true;
    true
}

/// Selects the active match in `file.anchor..file.cursor` without changing `find.current`.
pub fn select_current_match(file: &mut FileTabState) {
    if let Some(idx) = file.find.current
        && let Some(range) = file.find.matches.get(idx).cloned()
    {
        file.anchor = range.start;
        file.cursor = range.end;
        file.preferred_col = None;
    }
}

fn push_undo_snapshot(file: &mut FileTabState) {
    if file.undo_stack.len() >= MAX_UNDO_HISTORY {
        file.undo_stack.remove(0);
    }
    file.undo_stack.push(EditorSnapshot {
        content: file.content.clone(),
        cursor: file.cursor,
        anchor: file.anchor,
    });
    file.redo_stack.clear();
}

/// Replaces the current match (atomic undo) and advances to the next remaining match.
pub fn replace_current_match(file: &mut FileTabState, content_fp_fn: impl Fn(&str) -> (usize, u64)) -> bool {
    if file.find.matches.is_empty() || file.find.query.is_empty() {
        return false;
    }
    let query = SearchQuery {
        pattern: file.find.query.clone(),
        case_sensitive: file.find.case_sensitive,
        whole_word: file.find.whole_word,
        is_regex: file.find.regex,
        ..SearchQuery::default()
    };
    let Ok(matcher) = CompiledMatcher::compile(&query) else {
        return false;
    };
    let idx = file.find.current.unwrap_or(0).min(file.find.matches.len() - 1);
    let range = file.find.matches[idx].clone();
    if range.end > file.content.len() || !file.content.is_char_boundary(range.start) || !file.content.is_char_boundary(range.end) {
        return false;
    }
    let expanded = matcher.expand_replacement(&file.content, range.clone(), &file.find.replacement);
    push_undo_snapshot(file);
    file.content.replace_range(range.clone(), &expanded);
    let after_pos = range.start + expanded.len();
    file.anchor = after_pos;
    file.cursor = after_pos;
    file.preferred_col = None;
    file.find.cache_valid = false;
    let fp = content_fp_fn(&file.content);
    sync_find_matches(file, fp);
    if !file.find.matches.is_empty() {
        let next_idx = file
            .find
            .matches
            .iter()
            .position(|r| r.start >= after_pos)
            .unwrap_or(0);
        file.find.current = Some(next_idx);
        select_current_match(file);
        file.find.pending_reveal_current = true;
    }
    true
}

/// Replaces all matches in `file.content` as a single atomic Undo entry.
pub fn replace_all_matches(file: &mut FileTabState, content_fp_fn: impl Fn(&str) -> (usize, u64)) -> usize {
    if file.find.matches.is_empty() || file.find.query.is_empty() {
        return 0;
    }
    let query = SearchQuery {
        pattern: file.find.query.clone(),
        case_sensitive: file.find.case_sensitive,
        whole_word: file.find.whole_word,
        is_regex: file.find.regex,
        ..SearchQuery::default()
    };
    let Ok(matcher) = CompiledMatcher::compile(&query) else {
        return 0;
    };
    let (updated, count) = matcher.replace_all(&file.content, &file.find.replacement);
    if count == 0 {
        return 0;
    }
    push_undo_snapshot(file);
    file.content = updated;
    file.clamp_offsets();
    file.anchor = file.cursor;
    file.preferred_col = None;
    file.find.cache_valid = false;
    let fp = content_fp_fn(&file.content);
    sync_find_matches(file, fp);
    count
}

/// Renders a compact Winc option toggle pill (`Aa`, `ab`, `.*`) with accent tint when active.
pub(crate) fn show_search_toggle_pill(
    ui: &mut Ui<'_>,
    active: &mut bool,
    label: &str,
    aria: &str,
    tooltip: &str,
) -> bool {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let on = *active;
    let mut btn_theme = t;
    btn_theme.control_height_sm = 22.0;
    btn_theme.font_size_sm = 11.5;
    btn_theme.radius = 5.0;
    btn_theme.foreground = if on {
        t.accent
    } else {
        chrome_icon(is_dark)
    };
    let bg = if on {
        t.accent.alpha(if is_dark { 0.22 } else { 0.14 })
    } else {
        t.background.alpha(0.0)
    };
    let mut toggled = false;
    ui.row().rounded(5).bg(bg).children(|ui| {
        let clicked = ui.with_theme(btn_theme, |ui| {
            ui.button(label)
                .small()
                .ghost()
                .aria_label(aria)
                .tooltip(tooltip)
                .clicked()
        });
        if clicked {
            *active = !*active;
            toggled = true;
        }
    });
    toggled
}

/// Renders the floating Winc Find & Replace card anchored top-right inside an editor's `ui.stack()`.
pub fn show_find_bar(
    file: &mut FileTabState,
    read_only: bool,
    avail_w: f32,
    content_fp_fn: impl Fn(&str) -> (usize, u64),
    ui: &mut Ui<'_>,
) -> FindBarOutcome {
    if !file.find.open {
        return FindBarOutcome::default();
    }
    if read_only {
        file.find.replace_open = false;
    }

    let t = ui.theme();
    let is_dark = t.is_dark();
    let popup_bg = if is_dark {
        Color::hex(0x23272e)
    } else {
        Color::hex(0xffffff)
    };
    let border_col = card_border(is_dark);
    let divider_col = if is_dark {
        Color::hex(0x363d4d)
    } else {
        Color::hex(0xe2e6ee)
    };
    let bar_w = FIND_BAR_WIDTH
        .min((avail_w - 28.0).max(200.0))
        .min((avail_w - 16.0).max(160.0));
    let narrow = bar_w < 430.0;

    let mut out = FindBarOutcome::default();
    let esc_pressed = ui.take_key(Key::Escape);
    let mut want_next = false;
    let mut want_prev = false;
    let mut want_close = esc_pressed;
    let mut want_replace_one = false;
    let mut want_replace_all = false;
    let mut query_changed = false;
    let mut flags_changed = false;

    let match_total = file.find.matches.len();
    let match_current = file.find.current;
    let regex_err = file.find.error.clone();
    let has_error = regex_err.is_some();
    let query_empty = file.find.query.is_empty();
    let replace_open = file.find.replace_open && !read_only;

    ui.column()
        .absolute()
        .top(8)
        .right(14)
        .w(bar_w)
        .min_w(0)
        .max_h(160)
        .px(8)
        .py(6)
        .gap(6)
        .rounded(8)
        .bg(popup_bg)
        .border(1.0, border_col)
        .shadow_md()
        .overflow_hidden()
        .children(|ui| {
            // Row 1: [▸/▾] [Find Input ...] (plus inline controls when wide, or close button when narrow)
            ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
                if !read_only {
                    let expand_icon = if replace_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    let mut chev_t = t;
                    chev_t.control_height_sm = 22.0;
                    chev_t.foreground = chrome_icon(is_dark);
                    if ui.with_theme(chev_t, |ui| {
                        ui.button("切换替换")
                            .icon(expand_icon)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("切换替换")
                            .tooltip("展开或收起替换栏")
                            .clicked()
                    }) {
                        file.find.replace_open = !file.find.replace_open;
                    }
                }

                let find_resp = ui.row().w_fill().min_w(0).children(|ui| {
                    ui.text_input(&mut file.find.query)
                        .placeholder("查找")
                        .small()
                        .w_fill()
                        .aria_label("文件内查找")
                        .response()
                });

                if file.find.pending_focus_find {
                    file.find.pending_focus_find = false;
                    ui.focus(&find_resp);
                    if !file.find.query.is_empty() {
                        ui.select_text(&find_resp, 0..file.find.query.len());
                    }
                }
                if find_resp.focused() {
                    out.focused_any = true;
                }
                if find_resp.changed() {
                    query_changed = true;
                }
                if find_resp.submitted() {
                    if ui.input().shift {
                        want_prev = true;
                    } else {
                        want_next = true;
                    }
                }

                if !narrow {
                    // Inline right-aligned match count ("1/12" / "无结果" / "无效正则")
                    if let Some(err) = regex_err.as_deref() {
                        let mut err_t = t;
                        err_t.control_height_sm = 20.0;
                        err_t.font_size_sm = 11.0;
                        err_t.foreground = t.danger;
                        ui.with_theme(err_t, |ui| {
                            let _ = ui.button("无效正则").small().ghost().tooltip(err);
                        });
                    } else if !query_empty && match_total == 0 {
                        ui.text("无结果")
                            .text_size(11.0)
                            .text_color(t.danger);
                    } else if match_total > 0 {
                        let cur_1 = match_current.map_or(1, |i| i + 1);
                        ui.text(format_args!("{cur_1}/{match_total}"))
                            .text_size(11.0)
                            .muted()
                            .tabular_nums(true);
                    }

                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.case_sensitive,
                        "Aa",
                        "区分大小写",
                        "区分大小写",
                    ) {
                        flags_changed = true;
                    }
                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.whole_word,
                        "ab",
                        "全字匹配",
                        "全字匹配",
                    ) {
                        flags_changed = true;
                    }
                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.regex,
                        ".*",
                        "正则表达式",
                        "使用正则表达式",
                    ) {
                        flags_changed = true;
                    }

                    // Subtle 1px vertical hairline divider
                    ui.canvas(1, 16).pointer_events_none().paint(|p| {
                        p.rect(Rect::new(0.0, 0.0, 1.0, 16.0), divider_col);
                    });

                    let can_step = match_total > 0;
                    let mut nav_t = t;
                    nav_t.control_height_sm = 22.0;
                    nav_t.foreground = chrome_icon(is_dark);
                    ui.with_theme(nav_t, |ui| {
                        if ui
                            .button("上一个匹配")
                            .icon(IconName::ArrowUp)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_step)
                            .aria_label("上一个匹配")
                            .tooltip("上一个匹配 (Shift+Enter / Shift+F3)")
                            .clicked()
                        {
                            want_prev = true;
                        }
                        if ui
                            .button("下一个匹配")
                            .icon(IconName::ArrowDown)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_step)
                            .aria_label("下一个匹配")
                            .tooltip("下一个匹配 (Enter / F3)")
                            .clicked()
                        {
                            want_next = true;
                        }
                        if ui
                            .button("关闭查找")
                            .icon(IconName::Close)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("关闭查找")
                            .tooltip("关闭查找 (Esc)")
                            .clicked()
                        {
                            want_close = true;
                        }
                    });
                } else {
                    let mut close_t = t;
                    close_t.control_height_sm = 22.0;
                    close_t.foreground = chrome_icon(is_dark);
                    ui.with_theme(close_t, |ui| {
                        if ui
                            .button("关闭查找")
                            .icon(IconName::Close)
                            .icon_only()
                            .small()
                            .ghost()
                            .aria_label("关闭查找")
                            .tooltip("关闭查找 (Esc)")
                            .clicked()
                        {
                            want_close = true;
                        }
                    });
                }
            });

            // Narrow split row 2: wrapped option pills + match count + prev/next navigation
            if narrow {
                ui.row().w_fill().min_w(0).gap(4).items_center().children(|ui| {
                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.case_sensitive,
                        "Aa",
                        "区分大小写",
                        "区分大小写",
                    ) {
                        flags_changed = true;
                    }
                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.whole_word,
                        "ab",
                        "全字匹配",
                        "全字匹配",
                    ) {
                        flags_changed = true;
                    }
                    if show_search_toggle_pill(
                        ui,
                        &mut file.find.regex,
                        ".*",
                        "正则表达式",
                        "使用正则表达式",
                    ) {
                        flags_changed = true;
                    }

                    ui.spacer();

                    if let Some(err) = regex_err.as_deref() {
                        let mut err_t = t;
                        err_t.control_height_sm = 20.0;
                        err_t.font_size_sm = 11.0;
                        err_t.foreground = t.danger;
                        ui.with_theme(err_t, |ui| {
                            let _ = ui.button("无效正则").small().ghost().tooltip(err);
                        });
                    } else if !query_empty && match_total == 0 {
                        ui.text("无结果")
                            .text_size(11.0)
                            .text_color(t.danger);
                    } else if match_total > 0 {
                        let cur_1 = match_current.map_or(1, |i| i + 1);
                        ui.text(format_args!("{cur_1}/{match_total}"))
                            .text_size(11.0)
                            .muted()
                            .tabular_nums(true);
                    }

                    let can_step = match_total > 0;
                    let mut nav_t = t;
                    nav_t.control_height_sm = 22.0;
                    nav_t.foreground = chrome_icon(is_dark);
                    ui.with_theme(nav_t, |ui| {
                        if ui
                            .button("上一个匹配")
                            .icon(IconName::ArrowUp)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_step)
                            .aria_label("上一个匹配")
                            .tooltip("上一个匹配 (Shift+Enter / Shift+F3)")
                            .clicked()
                        {
                            want_prev = true;
                        }
                        if ui
                            .button("下一个匹配")
                            .icon(IconName::ArrowDown)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(!can_step)
                            .aria_label("下一个匹配")
                            .tooltip("下一个匹配 (Enter / F3)")
                            .clicked()
                        {
                            want_next = true;
                        }
                    });
                });
            }

            // Replace row (collapsible, editable panes only): [Replace Input] [替换] [全部替换]
            if replace_open {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .pl(if narrow { 0 } else { 26 })
                    .gap(4)
                    .items_center()
                    .children(|ui| {
                    let rep_resp = ui.row().w_fill().min_w(0).children(|ui| {
                        ui.text_input(&mut file.find.replacement)
                            .placeholder("替换为")
                            .small()
                            .w_fill()
                            .aria_label("文件内替换")
                            .response()
                    });
                    if file.find.pending_focus_replace {
                        file.find.pending_focus_replace = false;
                        ui.focus(&rep_resp);
                    }
                    if rep_resp.focused() {
                        out.focused_any = true;
                    }
                    if rep_resp.submitted() {
                        want_replace_one = true;
                    }

                    let can_replace = match_total > 0 && !has_error;
                    if ui
                        .button("替换")
                        .small()
                        .outline()
                        .disabled(!can_replace)
                        .aria_label("替换当前匹配")
                        .tooltip("替换当前匹配 (Enter)")
                        .clicked()
                    {
                        want_replace_one = true;
                    }
                    if ui
                        .button("全部替换")
                        .small()
                        .outline()
                        .disabled(!can_replace)
                        .aria_label("全部替换")
                        .tooltip("替换文件内所有匹配")
                        .clicked()
                    {
                        want_replace_all = true;
                    }
                });
            }
        });

    if query_changed || flags_changed {
        file.find.cache_valid = false;
        let fp = content_fp_fn(&file.content);
        sync_find_matches(file, fp);
        if !file.find.matches.is_empty() {
            select_current_match(file);
            file.find.pending_reveal_current = true;
            out.navigated = true;
        }
    }

    if (want_next && step_find_match(file, 1)) || (want_prev && step_find_match(file, -1)) {
        out.navigated = true;
    }

    if !read_only {
        if want_replace_one && replace_current_match(file, &content_fp_fn) {
            out.edited = true;
            out.navigated = true;
        } else if want_replace_all && replace_all_matches(file, &content_fp_fn) > 0 {
            out.edited = true;
        }
    }

    if want_close {
        file.find.open = false;
        file.find.pending_focus_find = false;
        file.find.pending_focus_replace = false;
        file.pending_focus_editor = true;
        out.closed = true;
    }

    out
}
