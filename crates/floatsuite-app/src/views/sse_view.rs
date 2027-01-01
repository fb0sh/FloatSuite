//! Reusable Winc-style Server-Sent Events (SSE) live stream & historical inspector view.
//!
//! Used in both `requests/*.http` Repeater (live incremental streaming + history replay)
//! and `history.flow` (historical inspection of captured `text/event-stream` responses).

use std::cell::RefCell;
use std::collections::HashMap;

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use floatsuite_core::sse::{SseAggregatedText, SseEvent, aggregate_sse_text};

use crate::state::contains_ignore_ascii_case;
use crate::views::{show_quiet_empty, with_toolbar_controls};

const MAX_PREVIEW_CACHE_ENTRIES: usize = 512;

/// Sub-view inside the SSE inspector panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SseSubMode {
    #[default]
    Events,
    Aggregated,
}

/// Interactive UI state owned by each Repeater / History SSE inspector.
#[derive(Debug, Clone)]
pub struct SseViewState {
    pub sub_mode: SseSubMode,
    pub filter: String,
    pub selected_seq: Option<usize>,
    pub detail_height: f32,
    /// Cached filtered indices keyed by `(id_salt, event_count, last_seq, trimmed_filter)`.
    filter_cache_key: Option<(u64, usize, usize, String)>,
    filtered_indices: Vec<usize>,
    /// Cached single-line previews keyed by `(id_salt, seq)` (bounded to visible/recent rows).
    preview_cache: RefCell<(u64, HashMap<usize, String>)>,
    /// Cached aggregated text keyed by `(id_salt, event_count, last_seq, last_data_len)`.
    agg_cache_key: Option<(u64, usize, usize, usize)>,
    agg_cache: SseAggregatedText,
    /// Cached formatted detail string keyed by `(id_salt, selected_seq, data_len)`.
    detail_cache_key: Option<(u64, usize, usize)>,
    detail_cache_pretty: String,
    detail_cache_is_json: bool,
}

impl Default for SseViewState {
    fn default() -> Self {
        Self {
            sub_mode: SseSubMode::Events,
            filter: String::new(),
            selected_seq: None,
            detail_height: 180.0,
            filter_cache_key: None,
            filtered_indices: Vec::new(),
            preview_cache: RefCell::new((0, HashMap::new())),
            agg_cache_key: None,
            agg_cache: SseAggregatedText::default(),
            detail_cache_key: None,
            detail_cache_pretty: String::new(),
            detail_cache_is_json: false,
        }
    }
}

impl SseViewState {
    pub fn reset_selection(&mut self) {
        self.selected_seq = None;
        self.filter_cache_key = None;
        self.filtered_indices.clear();
        self.preview_cache.borrow_mut().1.clear();
        self.agg_cache_key = None;
        self.detail_cache_key = None;
    }

    fn ensure_filtered(&mut self, id_salt: u64, events: &[SseEvent]) -> bool {
        let trimmed = self.filter.trim();
        if trimmed.is_empty() {
            // Fast path: empty filter needs zero Vec allocation; callers index `events[i]` directly.
            self.filter_cache_key = None;
            self.filtered_indices.clear();
            return false;
        }
        let last_seq = events.last().map(|e| e.seq).unwrap_or(0);
        let needs_rebuild = match &self.filter_cache_key {
            Some((salt, len, lseq, q)) => {
                *salt != id_salt || *len != events.len() || *lseq != last_seq || q.as_str() != trimmed
            }
            None => true,
        };
        if needs_rebuild {
            self.filtered_indices.clear();
            for (idx, ev) in events.iter().enumerate() {
                if contains_ignore_ascii_case(&ev.event_type, trimmed)
                    || contains_ignore_ascii_case(&ev.data, trimmed)
                    || ev
                        .id
                        .as_deref()
                        .is_some_and(|id| contains_ignore_ascii_case(id, trimmed))
                {
                    self.filtered_indices.push(idx);
                }
            }
            self.filter_cache_key = Some((id_salt, events.len(), last_seq, trimmed.to_owned()));
        }
        true
    }

    fn ensure_aggregated(&mut self, id_salt: u64, events: &[SseEvent]) {
        let key = (
            id_salt,
            events.len(),
            events.last().map(|e| e.seq).unwrap_or(0),
            events.last().map(|e| e.data.len()).unwrap_or(0),
        );
        if self.agg_cache_key != Some(key) {
            self.agg_cache = aggregate_sse_text(events);
            self.agg_cache_key = Some(key);
        }
    }

    fn ensure_detail(&mut self, id_salt: u64, ev: &SseEvent) {
        let key = (id_salt, ev.seq, ev.data.len());
        if self.detail_cache_key != Some(key) {
            let trimmed = ev.data.trim();
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
                && let Ok(pretty) = serde_json::to_string_pretty(&val)
            {
                self.detail_cache_pretty = pretty;
                self.detail_cache_is_json = true;
            } else {
                self.detail_cache_pretty = ev.data.clone();
                self.detail_cache_is_json = false;
            }
            self.detail_cache_key = Some(key);
        }
    }
}

/// Lifecycle state of the SSE stream being inspected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseStreamStatus {
    /// Actively receiving events over a live HTTP connection.
    Streaming,
    /// Gracefully disconnected by the user while keeping all received events.
    StoppedByUser,
    /// Completed normally (or loaded statically from History).
    Completed,
}

/// Actions emitted by [`show_sse_inspector`].
#[derive(Debug, Clone)]
pub enum SseViewAction {
    StopStream,
    CopyText(String, String),
}

#[inline]
fn find_event_index_by_seq(events: &[SseEvent], seq: usize) -> Option<usize> {
    events.binary_search_by_key(&seq, |e| e.seq).ok()
}

/// Renders the reusable Winc-style SSE event timeline and aggregated text inspector.
pub fn show_sse_inspector(
    id_salt: u64,
    events: &[SseEvent],
    status: SseStreamStatus,
    show_timing: bool,
    state: &mut SseViewState,
    ui: &mut Ui<'_>,
) -> Option<SseViewAction> {
    let t = ui.theme();
    let mut action: Option<SseViewAction> = None;

    // Ensure cached filtered indices are up to date (zero-alloc fast path when filter is empty).
    let filter_active = state.ensure_filtered(id_salt, events);
    let visible_len = if filter_active {
        state.filtered_indices.len()
    } else {
        events.len()
    };

    // Keep selection pointing to a valid event within the currently visible set.
    if filter_active {
        let sel_visible = state.selected_seq.is_some_and(|sel_seq| {
            state
                .filtered_indices
                .binary_search_by_key(&sel_seq, |&idx| events[idx].seq)
                .is_ok()
        });
        if !sel_visible {
            state.selected_seq = state
                .filtered_indices
                .last()
                .and_then(|&idx| events.get(idx))
                .map(|e| e.seq);
        }
    } else if let Some(sel_seq) = state.selected_seq {
        if find_event_index_by_seq(events, sel_seq).is_none() {
            state.selected_seq = events.last().map(|e| e.seq);
        }
    } else if !events.is_empty() {
        state.selected_seq = events.first().map(|e| e.seq);
    }

    ui.column()
        .fill()
        .min_w(0)
        .min_h(0)
        .bg(t.background)
        .children(|ui| {
            // Compact Winc toolbar directly on card background (no gray bar).
            // Switches cleanly to `ui.flow()` on narrow panes so filter input and controls never clip.
            let avail_w = ui.available_width();
            let mut render_toolbar = |ui: &mut Ui<'_>, use_spacer: bool| {
                with_toolbar_controls(ui, |ui| {
                    match status {
                        SseStreamStatus::Streaming => {
                            ui.badge("流式接收中").tone(Tone::Accent);
                        }
                        SseStreamStatus::StoppedByUser => {
                            ui.badge("已断开").tone(Tone::Warning);
                        }
                        SseStreamStatus::Completed => {
                            ui.badge("已完成").tone(Tone::Success);
                        }
                    }

                    if !filter_active {
                        ui.text(format_args!("{} 条事件", events.len()))
                            .text_size(11.5)
                            .muted()
                            .tabular_nums(true);
                    } else {
                        ui.text(format_args!("{visible_len}/{} 条", events.len()))
                            .text_size(11.5)
                            .muted()
                            .tabular_nums(true);
                    }

                    ui.segmented(&mut state.sub_mode)
                        .small()
                        .aria_label("SSE 视图切换")
                        .children(|g| {
                            g.item(SseSubMode::Events, "事件流");
                            g.item(SseSubMode::Aggregated, "拼接正文");
                        });

                    if state.sub_mode == SseSubMode::Events {
                        let input_w = if avail_w >= 460.0 { 150.0 } else { 120.0 };
                        ui.text_input(&mut state.filter)
                            .placeholder("过滤 event / data…")
                            .small()
                            .w(input_w)
                            .aria_label("过滤 SSE 事件");
                    }

                    if use_spacer {
                        ui.spacer();
                    }

                    if status == SseStreamStatus::Streaming
                        && ui
                            .button("断开流")
                            .icon(IconName::Close)
                            .small()
                            .danger()
                            .clicked()
                    {
                        action = Some(SseViewAction::StopStream);
                    }
                });
            };
            if avail_w >= 460.0 {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .h(34)
                    .px(10)
                    .gap(8)
                    .items_center()
                    .overflow_hidden()
                    .bg(t.background)
                    .children(|ui| render_toolbar(ui, true));
            } else {
                ui.flow()
                    .w_fill()
                    .min_w(0)
                    .min_h(34)
                    .px(10)
                    .py(4)
                    .gap_x(6)
                    .gap_y(4)
                    .items_center()
                    .bg(t.background)
                    .children(|ui| render_toolbar(ui, false));
            }
            ui.separator();

            if events.is_empty() {
                ui.column().fill().center().gap(8).children(|ui| {
                    if status == SseStreamStatus::Streaming {
                        ui.spinner();
                        ui.text("已建立 SSE 连接，等待服务端推送事件…")
                            .text_sm()
                            .muted();
                    } else {
                        show_quiet_empty(
                            ui,
                            IconName::FileText,
                            "当前响应未解析到任何 SSE 事件（data:）",
                        );
                    }
                });
                return;
            }

            // Re-sync filter cache in case the user typed into `state.filter` this frame.
            let filter_active = state.ensure_filtered(id_salt, events);
            let visible_len = if filter_active {
                state.filtered_indices.len()
            } else {
                events.len()
            };

            match state.sub_mode {
                SseSubMode::Events => {
                    let selected_table_row = state.selected_seq.and_then(|seq| {
                        if filter_active {
                            state
                                .filtered_indices
                                .binary_search_by_key(&seq, |&idx| events[idx].seq)
                                .ok()
                        } else {
                            find_event_index_by_seq(events, seq)
                        }
                    });
                    let mut clicked_seq: Option<usize> = None;

                    let mut detail_h = state.detail_height;
                    ui.resizable(&mut detail_h)
                        .vertical()
                        .size_second()
                        .min(100)
                        .max(460)
                        .min_rest(110)
                        .first(|ui| {
                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    if visible_len == 0 {
                                        ui.column().fill().center().children(|ui| {
                                            show_quiet_empty(
                                                ui,
                                                IconName::Search,
                                                "没有匹配的 SSE 事件",
                                            );
                                        });
                                        return;
                                    }

                                    let cols_with_timing = [
                                        TableColumn::new("#").w(46).align(Align::End),
                                        TableColumn::new("耗时").w(68).align(Align::End),
                                        TableColumn::new("Event").w(96),
                                        TableColumn::new("ID").w(72),
                                        TableColumn::new("Data 预览").w_fill(),
                                    ];
                                    let cols_no_timing = [
                                        TableColumn::new("#").w(46).align(Align::End),
                                        TableColumn::new("Event").w(96),
                                        TableColumn::new("ID").w(72),
                                        TableColumn::new("Data 预览").w_fill(),
                                    ];
                                    let cols: &[TableColumn] = if show_timing {
                                        &cols_with_timing
                                    } else {
                                        &cols_no_timing
                                    };

                                    let filtered_ref = &state.filtered_indices;
                                    let preview_cache = &state.preview_cache;
                                    ui.key(id_salt, |ui| {
                                        let mut sel_row = selected_table_row;
                                        let tbl_resp = ui
                                            .table(cols, visible_len)
                                            .row_height(26.0)
                                            .selected(&mut sel_row)
                                            .h_fill()
                                            .show(|row, i| {
                                                let ev_idx = if filter_active {
                                                    let Some(&idx) = filtered_ref.get(i) else {
                                                        return;
                                                    };
                                                    idx
                                                } else {
                                                    i
                                                };
                                                let Some(ev) = events.get(ev_idx) else {
                                                    return;
                                                };
                                                row.text(format_args!("{}", ev.seq))
                                                    .mono()
                                                    .muted()
                                                    .tabular_nums(true);
                                                if show_timing {
                                                    row.text(format_args!("+{}ms", ev.elapsed_ms))
                                                        .mono()
                                                        .muted()
                                                        .tabular_nums(true);
                                                }
                                                let tone_color = if ev.is_done_sentinel() {
                                                    t.success
                                                } else if ev.event_type == "error" {
                                                    t.danger
                                                } else if ev.event_type == "message" {
                                                    t.muted_foreground
                                                } else {
                                                    t.accent
                                                };
                                                row.cell(|ui| {
                                                    ui.text(ev.event_type.as_str())
                                                        .mono()
                                                        .text_size(11.5)
                                                        .text_color(tone_color);
                                                });
                                                row.text(ev.id.as_deref().unwrap_or("—"))
                                                    .mono()
                                                    .muted();
                                                {
                                                    let mut cache = preview_cache.borrow_mut();
                                                    if cache.0 != id_salt
                                                        || cache.1.len() > MAX_PREVIEW_CACHE_ENTRIES
                                                    {
                                                        cache.0 = id_salt;
                                                        cache.1.clear();
                                                    }
                                                    let preview = cache
                                                        .1
                                                        .entry(ev.seq)
                                                        .or_insert_with(|| {
                                                            ev.single_line_preview(180)
                                                        });
                                                    row.text(preview.as_str()).mono().truncate();
                                                }
                                            });
                                        if tbl_resp.changed()
                                            && let Some(row) = sel_row
                                        {
                                            let ev_idx = if filter_active {
                                                filtered_ref.get(row).copied()
                                            } else {
                                                Some(row)
                                            };
                                            if let Some(ev) = ev_idx.and_then(|idx| events.get(idx))
                                            {
                                                clicked_seq = Some(ev.seq);
                                            }
                                        }
                                    });
                                });
                        })
                        .second(|ui| {
                            if let Some(seq) = clicked_seq {
                                state.selected_seq = Some(seq);
                            }
                            let selected_ev = if filter_active {
                                state
                                    .selected_seq
                                    .and_then(|seq| {
                                        state
                                            .filtered_indices
                                            .binary_search_by_key(&seq, |&idx| events[idx].seq)
                                            .ok()
                                            .and_then(|pos| {
                                                events.get(state.filtered_indices[pos])
                                            })
                                    })
                                    .or_else(|| {
                                        state
                                            .filtered_indices
                                            .last()
                                            .and_then(|&idx| events.get(idx))
                                    })
                            } else {
                                state
                                    .selected_seq
                                    .and_then(|seq| {
                                        find_event_index_by_seq(events, seq)
                                            .and_then(|idx| events.get(idx))
                                    })
                                    .or_else(|| events.last())
                            };

                            ui.column()
                                .fill()
                                .min_w(0)
                                .min_h(0)
                                .bg(t.background)
                                .children(|ui| {
                                    let Some(ev) = selected_ev else {
                                        ui.column().fill().center().children(|ui| {
                                            show_quiet_empty(
                                                ui,
                                                IconName::Eye,
                                                if filter_active {
                                                    "当前筛选条件无匹配 SSE 事件"
                                                } else {
                                                    "点击上方任意 SSE 事件查看详情"
                                                },
                                            );
                                        });
                                        return;
                                    };

                                    state.ensure_detail(id_salt, ev);
                                    let detail_text = state.detail_cache_pretty.as_str();
                                    let is_json = state.detail_cache_is_json;

                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .h(30)
                                        .px(10)
                                        .gap(8)
                                        .items_center()
                                        .overflow_hidden()
                                        .bg(t.background)
                                        .children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(6)
                                                .items_center()
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(format_args!(
                                                        "#{} · event: {}",
                                                        ev.seq, ev.event_type
                                                    ))
                                                    .mono()
                                                    .text_size(11.5)
                                                    .truncate();
                                                    if let Some(id) = &ev.id {
                                                        ui.text(format_args!("id: {id}"))
                                                            .mono()
                                                            .text_size(11.0)
                                                            .muted()
                                                            .truncate();
                                                    }
                                                    if is_json {
                                                        ui.badge("JSON").tone(Tone::Accent);
                                                    }
                                                });
                                            if ui
                                                .button("复制 Data")
                                                .icon(IconName::Copy)
                                                .small()
                                                .ghost()
                                                .clicked()
                                            {
                                                action = Some(SseViewAction::CopyText(
                                                    detail_text.to_owned(),
                                                    format!("已复制 SSE 事件 #{} 的 Data", ev.seq),
                                                ));
                                            }
                                            if ui
                                                .button("原始帧")
                                                .small()
                                                .ghost()
                                                .clicked()
                                            {
                                                action = Some(SseViewAction::CopyText(
                                                    ev.raw_frame.clone(),
                                                    format!("已复制 SSE 事件 #{} 原始帧", ev.seq),
                                                ));
                                            }
                                        });
                                    ui.separator();
                                    ui.scroll().fill().children(|ui| {
                                        ui.column().w_fill().p(10).children(|ui| {
                                            ui.text(detail_text).mono().text_size(12.0);
                                        });
                                    });
                                });
                        });
                    state.detail_height = detail_h;
                }
                SseSubMode::Aggregated => {
                    state.ensure_aggregated(id_salt, events);
                    let agg = &state.agg_cache;
                    ui.column()
                        .fill()
                        .min_w(0)
                        .min_h(0)
                        .bg(t.background)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .h(30)
                                .px(10)
                                .gap(8)
                                .items_center()
                                .overflow_hidden()
                                .bg(t.background)
                                .children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .items_center()
                                        .overflow_hidden()
                                        .children(|ui| {
                                            if agg.delta_events > 0 {
                                                ui.text(format_args!(
                                                    "已自动提取 {} 条流式增量",
                                                    agg.delta_events
                                                ))
                                                .text_size(11.5)
                                                .muted()
                                                .truncate();
                                            } else {
                                                ui.text("按顺序拼接所有 SSE data:")
                                                    .text_size(11.5)
                                                    .muted()
                                                    .truncate();
                                            }
                                        });
                                    if !agg.content.is_empty()
                                        && ui
                                            .button("复制正文")
                                            .icon(IconName::Copy)
                                            .small()
                                            .ghost()
                                            .clicked()
                                    {
                                        action = Some(SseViewAction::CopyText(
                                            agg.content.clone(),
                                            "已复制 SSE 拼接正文".to_owned(),
                                        ));
                                    }
                                });
                            ui.separator();
                            ui.scroll().fill().children(|ui| {
                                ui.column().w_fill().p(12).gap(12).children(|ui| {
                                    if !agg.reasoning.is_empty() {
                                        ui.column()
                                            .w_fill()
                                            .p(10)
                                            .gap(4)
                                            .rounded(6)
                                            .border(1.0, t.border)
                                            .children(|ui| {
                                                ui.text("思考过程 (Reasoning / Thinking)")
                                                    .text_size(11.0)
                                                    .muted();
                                                ui.text(agg.reasoning.as_str())
                                                    .text_size(12.0)
                                                    .muted();
                                            });
                                    }
                                    if !agg.content.is_empty() {
                                        ui.text(agg.content.as_str()).text_size(12.5);
                                    } else if agg.reasoning.is_empty() {
                                        show_quiet_empty(
                                            ui,
                                            IconName::FileText,
                                            "当前事件流暂无可拼接的文本增量，请切回「事件流」查看原始 JSON",
                                        );
                                    }
                                });
                            });
                        });
                }
            }
        });

    action
}
