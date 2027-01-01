//! Reusable Winc-style Server-Sent Events (SSE) live stream & historical inspector view.
//!
//! Used in both `requests/*.http` Repeater (live incremental streaming + history replay)
//! and `history.flow` (historical inspection of captured `text/event-stream` responses).

use cpui::{Align, IconName, TableColumn, Tone, Ui};
use floatsuite_core::sse::{SseAggregatedText, SseEvent, aggregate_sse_text};

use crate::views::{show_quiet_empty, with_toolbar_controls};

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
    /// Cached aggregated text keyed by `(event_count, last_seq, last_data_len)`.
    agg_cache_key: Option<(usize, usize, usize)>,
    agg_cache: SseAggregatedText,
    /// Cached formatted detail string keyed by `(selected_seq, data_len)`.
    detail_cache_key: Option<(usize, usize)>,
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
        self.agg_cache_key = None;
        self.detail_cache_key = None;
    }

    fn ensure_aggregated(&mut self, events: &[SseEvent]) -> &SseAggregatedText {
        let key = (
            events.len(),
            events.last().map(|e| e.seq).unwrap_or(0),
            events.last().map(|e| e.data.len()).unwrap_or(0),
        );
        if self.agg_cache_key != Some(key) {
            self.agg_cache = aggregate_sse_text(events);
            self.agg_cache_key = Some(key);
        }
        &self.agg_cache
    }

    fn ensure_detail(&mut self, ev: &SseEvent) -> (&str, bool) {
        let key = (ev.seq, ev.data.len());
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
        (&self.detail_cache_pretty, self.detail_cache_is_json)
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

    // Filter events without mutating the source slice.
    let needle = state.filter.trim().to_ascii_lowercase();
    let filtered_indices: Vec<usize> = if needle.is_empty() {
        (0..events.len()).collect()
    } else {
        events
            .iter()
            .enumerate()
            .filter(|(_, ev)| {
                ev.event_type.to_ascii_lowercase().contains(&needle)
                    || ev.data.to_ascii_lowercase().contains(&needle)
                    || ev
                        .id
                        .as_deref()
                        .is_some_and(|id| id.to_ascii_lowercase().contains(&needle))
            })
            .map(|(idx, _)| idx)
            .collect()
    };

    // Keep selection pointing to a valid event (defaulting to the first or latest event).
    if let Some(sel_seq) = state.selected_seq {
        if !events.iter().any(|e| e.seq == sel_seq) {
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
            let avail_w = ui.available_width();
            ui.row()
                .w_fill()
                .min_w(0)
                .h(34)
                .px(10)
                .gap(8)
                .items_center()
                .overflow_hidden()
                .bg(t.background)
                .children(|ui| {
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

                        if needle.is_empty() {
                            ui.text(format_args!("{} 条事件", events.len()))
                                .text_size(11.5)
                                .muted()
                                .tabular_nums(true);
                        } else {
                            ui.text(format_args!(
                                "{}/{} 条",
                                filtered_indices.len(),
                                events.len()
                            ))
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

                        if avail_w >= 430.0 && state.sub_mode == SseSubMode::Events {
                            ui.text_input(&mut state.filter)
                                .placeholder("过滤 event / data…")
                                .small()
                                .w(150)
                                .aria_label("过滤 SSE 事件");
                        }

                        ui.spacer();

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
                });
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

            match state.sub_mode {
                SseSubMode::Events => {
                    let selected_table_row = state.selected_seq.and_then(|seq| {
                        filtered_indices
                            .iter()
                            .position(|&idx| events.get(idx).is_some_and(|e| e.seq == seq))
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
                                    if filtered_indices.is_empty() {
                                        ui.column().fill().center().children(|ui| {
                                            show_quiet_empty(
                                                ui,
                                                IconName::Search,
                                                "没有匹配的 SSE 事件",
                                            );
                                        });
                                        return;
                                    }

                                    let mut cols = Vec::with_capacity(5);
                                    cols.push(TableColumn::new("#").w(46).align(Align::End));
                                    if show_timing {
                                        cols.push(TableColumn::new("耗时").w(68).align(Align::End));
                                    }
                                    cols.push(TableColumn::new("Event").w(96));
                                    cols.push(TableColumn::new("ID").w(72));
                                    cols.push(TableColumn::new("Data 预览").w_fill());

                                    let row_count = filtered_indices.len();
                                    ui.key(id_salt, |ui| {
                                        let mut sel_row = selected_table_row;
                                        let tbl_resp = ui
                                            .table(&cols, row_count)
                                            .row_height(26.0)
                                            .selected(&mut sel_row)
                                            .h_fill()
                                            .show(|row, i| {
                                                let Some(&ev_idx) = filtered_indices.get(i) else {
                                                    return;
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
                                                let preview = ev.single_line_preview(180);
                                                row.text(preview.as_str()).mono().truncate();
                                            });
                                        if tbl_resp.changed()
                                            && let Some(row) = sel_row
                                            && let Some(&ev_idx) = filtered_indices.get(row)
                                            && let Some(ev) = events.get(ev_idx)
                                        {
                                            clicked_seq = Some(ev.seq);
                                        }
                                    });
                                });
                        })
                        .second(|ui| {
                            if let Some(seq) = clicked_seq {
                                state.selected_seq = Some(seq);
                            }
                            let selected_ev = state
                                .selected_seq
                                .and_then(|seq| events.iter().find(|e| e.seq == seq))
                                .or_else(|| events.last());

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
                                                "点击上方任意 SSE 事件查看详情",
                                            );
                                        });
                                        return;
                                    };

                                    let (detail_text, is_json) = state.ensure_detail(ev);
                                    let detail_owned = detail_text.to_owned();

                                    ui.row()
                                        .w_fill()
                                        .min_w(0)
                                        .h(30)
                                        .px(10)
                                        .gap(8)
                                        .items_center()
                                        .bg(t.background)
                                        .children(|ui| {
                                            ui.text(format_args!(
                                                "#{} · event: {}",
                                                ev.seq, ev.event_type
                                            ))
                                            .mono()
                                            .text_size(11.5);
                                            if let Some(id) = &ev.id {
                                                ui.text(format_args!("id: {id}"))
                                                    .mono()
                                                    .text_size(11.0)
                                                    .muted();
                                            }
                                            if is_json {
                                                ui.badge("JSON").tone(Tone::Accent);
                                            }
                                            ui.spacer();
                                            if ui
                                                .button("复制 Data")
                                                .icon(IconName::Copy)
                                                .small()
                                                .ghost()
                                                .clicked()
                                            {
                                                action = Some(SseViewAction::CopyText(
                                                    detail_owned.clone(),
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
                                            ui.text(detail_owned.as_str())
                                                .mono()
                                                .text_size(12.0);
                                        });
                                    });
                                });
                        });
                    state.detail_height = detail_h;
                }
                SseSubMode::Aggregated => {
                    let agg = state.ensure_aggregated(events).clone();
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
                                .bg(t.background)
                                .children(|ui| {
                                    if agg.delta_events > 0 {
                                        ui.text(format_args!(
                                            "已自动提取 {} 条流式增量",
                                            agg.delta_events
                                        ))
                                        .text_size(11.5)
                                        .muted();
                                    } else {
                                        ui.text("按顺序拼接所有 SSE data:")
                                            .text_size(11.5)
                                            .muted();
                                    }
                                    ui.spacer();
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
